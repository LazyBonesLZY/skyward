// The numbering serves the phone's own driver and the host tests.
#![cfg_attr(not(target_os = "android"), allow(dead_code))]

#[cfg(target_os = "android")]
use crate::parcel::Parcel;
use crate::{parcel::{BINDER_TYPE_BINDER, BINDER_TYPE_HANDLE, Reader}, status};
use anyhow::{Context, Result, bail, ensure};

/// The directory every program registers with and looks things up in.
const DIRECTORY: &str = "android.os.IServiceManager";

/// The AOSP service manager has shipped three transaction tables, including
/// across releases with the same SDK. Identify the running implementation by
/// its responses to lookups before using any of the differing operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Protocol {
    Legacy,
    WrappedCheck,
    SplitCheck,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Methods {
    check_service: u32,
    add_service: u32,
    list_services: u32,
    is_declared: u32,
}

impl Protocol {
    fn methods(self) -> Methods {
        match self {
            Self::Legacy => Methods { check_service: 2, add_service: 3, list_services: 4, is_declared: 7 },
            Self::WrappedCheck => Methods { check_service: 3, add_service: 4, list_services: 5, is_declared: 8 },
            Self::SplitCheck => Methods { check_service: 3, add_service: 5, list_services: 6, is_declared: 9 },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LookupReply {
    Binder(Option<u32>),
    Service(Option<u32>),
    Accessor,
}

fn flat_binder(word: i32) -> bool {
    matches!(word as u32, BINDER_TYPE_BINDER | BINDER_TYPE_HANDLE)
}

fn read_binder(read: &mut Reader<'_>) -> Result<Option<u32>> {
    let offset = read.here();
    ensure!(flat_binder(read.i32()?), "expected a flat Binder object");
    read.go(offset)?;
    read.object()
}

fn read_lookup(bytes: &[u8]) -> Result<LookupReply> {
    let mut read = Reader::new(bytes);
    status::ok(&mut read)?;
    let offset = read.here();
    let first = read.i32()?;
    let answer = if flat_binder(first) {
        read.go(offset)?;
        LookupReply::Binder(read_binder(&mut read)?)
    } else if first == 0 {
        LookupReply::Service(None)
    } else {
        ensure!(first == 1, "unrecognized service lookup reply");
        match read.i32()? {
            // AIDL union Service: the original binder arm, or the later
            // ServiceWithMetadata parcelable at the same tag.
            0 => {
                let offset = read.here();
                let first = read.i32()?;
                read.go(offset)?;
                if flat_binder(first) {
                    LookupReply::Service(read_binder(&mut read)?)
                } else if first == 0 {
                    read.i32()?;
                    LookupReply::Service(None)
                } else {
                    ensure!(first == 1, "missing ServiceWithMetadata parcelable");
                    let end = read.structure()?;
                    let handle = read_binder(&mut read)?;
                    ensure!(read.here() <= end, "truncated ServiceWithMetadata");
                    read.go(end)?;
                    LookupReply::Service(handle)
                }
            }
            // An accessor is not itself the requested service interface.
            1 => {
                read_binder(&mut read)?;
                LookupReply::Accessor
            }
            tag => bail!("unrecognized Service union tag {tag}"),
        }
    };
    ensure!(read.here() == bytes.len(), "unexpected data after service lookup reply");
    Ok(answer)
}

fn detect(mut probe: impl FnMut(u32) -> Result<LookupReply>) -> Result<Protocol> {
    // Transaction 2 is checkService or getService2. Only after a wrapped
    // reply proves this isn't legacy is it safe to use transaction 3, which
    // is addService on legacy and a lookup on the two wrapped tables.
    match probe(2).context("probe service-manager transaction 2")? {
        LookupReply::Binder(_) => Ok(Protocol::Legacy),
        LookupReply::Service(_) | LookupReply::Accessor => {
            match probe(3).context("probe service-manager transaction 3")? {
                LookupReply::Binder(_) => Ok(Protocol::SplitCheck),
                LookupReply::Service(_) | LookupReply::Accessor => Ok(Protocol::WrappedCheck),
            }
        }
    }
}

#[cfg(target_os = "android")]
fn protocol(binder: &crate::driver::Binder, directory: &crate::driver::Handle<'_>) -> Result<Protocol> {
    if let Some(&cached) = binder.protocol.get() {
        return Ok(cached);
    }
    // AOSP's manager registers itself under this name before accepting
    // requests. A null reply still identifies the wire format.
    let mut call = Parcel::call(DIRECTORY);
    call.string("manager");
    let detected = detect(|code| read_lookup(directory.transact(code, &call)?.bytes()))?;
    let _ = binder.protocol.set(detected);
    Ok(detected)
}

/// Every dump priority a service can register at, and the one a service
/// registers at that asks for none.
const DUMP_PRIORITY_ALL: i32 = 0b1111;
const DUMP_PRIORITY_DEFAULT: i32 = 0b1000;

/// Ask any object which process serves it. libbinder answers this itself,
/// for every object, before any interface sees the call.
const DEBUG_PID: u32 = u32::from_be_bytes(*b"_PID");

/// Ask any object which interface it serves, which libbinder answers the
/// same way.
const INTERFACE: u32 = u32::from_be_bytes(*b"_NTF");

/// Ask a service which version of its interface it serves. Every service
/// of the newer kind answers this, numbered from the top of the range its
/// own methods are numbered from the bottom of.
const INTERFACE_VERSION: u32 = 0x00ff_ffff;

/// Which version of `interface` a service serves. It answers this only
/// once it has taken the call as one for that interface, so a service that
/// will not answer it is one that turns the call away before reading
/// anything of what it carries.
#[cfg(target_os = "android")]
pub fn version(service: &crate::driver::Handle, interface: &str) -> Result<i32> {
    let what = format!("ask which version of {interface} is served");
    let reply = service.transact(INTERFACE_VERSION, &Parcel::call(interface)).with_context(|| what.clone())?;
    let mut read = reply.read();
    status::ok(&mut read).with_context(|| what.clone())?;
    read.i32().with_context(|| what)
}

/// The service registered under `name`, or `None` while nothing has
/// registered it.
#[cfg(target_os = "android")]
pub fn find<'a>(binder: &'a crate::driver::Binder, name: &str) -> Result<Option<crate::driver::Handle<'a>>> {
    let directory = binder.directory()?;
    let mut call = Parcel::call(DIRECTORY);
    call.string(name);
    let protocol = protocol(binder, &directory)?;
    let reply = directory.transact(protocol.methods().check_service, &call).with_context(|| format!("look up {name}"))?;
    let answer = read_lookup(reply.bytes()).with_context(|| format!("read what the directory answered for {name}"))?;
    match (protocol, answer) {
        (Protocol::WrappedCheck, LookupReply::Service(handle))
        | (Protocol::Legacy | Protocol::SplitCheck, LookupReply::Binder(handle)) => {
            handle.map(|handle| crate::driver::Handle::hold(binder, handle)).transpose()
        }
        (_, LookupReply::Accessor) => bail!("{name} requires an RPC service accessor"),
        _ => bail!("service-manager protocol changed while looking up {name}"),
    }
}

/// Register the object this program serves under `number`, through
/// `binder`, as the service `name`: for every program to find, none of
/// them in a sandbox, at no dump priority of its own. The directory takes
/// a hardware service only where the phone's description names it.
#[cfg(target_os = "android")]
pub fn add(binder: &crate::driver::Binder, name: &str, number: u64) -> Result<()> {
    let directory = binder.directory()?;
    let mut call = Parcel::call(DIRECTORY);
    call.string(name);
    call.object(number);
    call.bool(false);
    call.i32(DUMP_PRIORITY_DEFAULT);
    let reply = directory.transact(protocol(binder, &directory)?.methods().add_service, &call).with_context(|| format!("register {name}"))?;
    status::ok(&mut reply.read()).with_context(|| format!("register {name}"))
}

/// Every name registered with the directory, the directory's own among
/// them.
#[cfg(target_os = "android")]
pub fn names(binder: &crate::driver::Binder) -> Result<Vec<String>> {
    let directory = binder.directory()?;
    let mut call = Parcel::call(DIRECTORY);
    call.i32(DUMP_PRIORITY_ALL);
    let reply = directory.transact(protocol(binder, &directory)?.methods().list_services, &call).context("list what has registered")?;
    let mut read = reply.read();
    status::ok(&mut read).context("list what has registered")?;
    let count = read.i32().context("read how many have registered")?;
    anyhow::ensure!(count >= 0, "the directory says {count} have registered");
    (0..count).map(|_| read.string().context("read a registered name")).collect()
}

/// The process that serves an object.
#[cfg(target_os = "android")]
pub fn pid(service: &crate::driver::Handle) -> Result<u32> {
    let reply = service.transact(DEBUG_PID, &Parcel::default()).context("ask which process serves an object")?;
    let pid = reply.read().i32().context("read which process serves an object")?;
    u32::try_from(pid).with_context(|| format!("an object says process {pid} serves it"))
}

/// The interface an object serves, by its full name.
#[cfg(target_os = "android")]
pub fn interface(service: &crate::driver::Handle) -> Result<String> {
    let reply = service.transact(INTERFACE, &Parcel::default()).context("ask which interface an object serves")?;
    reply.read().string().context("read which interface an object serves")
}

/// Whether the phone's own description says it has this service. The
/// directory turns away a hardware service the description does not name,
/// so a service that will not register is often one the directory cannot
/// see described.
#[cfg(target_os = "android")]
pub fn declared(binder: &crate::driver::Binder, name: &str) -> Result<bool> {
    let directory = binder.directory()?;
    let mut call = Parcel::call(DIRECTORY);
    call.string(name);
    let reply = directory.transact(protocol(binder, &directory)?.methods().is_declared, &call).with_context(|| format!("ask whether {name} is described"))?;
    let mut read = reply.read();
    status::ok(&mut read).with_context(|| format!("ask whether {name} is described"))?;
    read.bool().with_context(|| format!("read whether {name} is described"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parcel::Parcel;

    fn object(reply: &mut Parcel, handle: Option<u32>) {
        reply.i32(handle.map_or(BINDER_TYPE_BINDER, |_| BINDER_TYPE_HANDLE) as i32);
        reply.i32(0);
        reply.i64(handle.unwrap_or(0).into());
        reply.i64(0);
        reply.i32(0);
    }

    fn direct(handle: Option<u32>) -> Parcel {
        let mut reply = status::went_through();
        object(&mut reply, handle);
        reply
    }

    fn wrapped(handle: Option<u32>, metadata: bool) -> Parcel {
        let mut reply = status::went_through();
        reply.i32(1); // Service parcelable is present.
        reply.i32(0); // binder or serviceWithMetadata union tag.
        if metadata {
            reply.i32(1); // ServiceWithMetadata parcelable is present.
            reply.i32(36); // size word, flat binder with stability, and bool.
        }
        object(&mut reply, handle);
        if metadata {
            reply.bool(false);
        }
        reply
    }

    #[test]
    fn legacy_stops_before_the_transaction_that_would_add_a_service() {
        let protocol = detect(|code| {
            assert_eq!(code, 2);
            read_lookup(direct(Some(42)).bytes())
        }).unwrap();
        assert_eq!(protocol.methods(), Methods { check_service: 2, add_service: 3, list_services: 4, is_declared: 7 });
    }

    #[test]
    fn wrapped_check_selects_the_intermediate_table() {
        let mut asked = Vec::new();
        let protocol = detect(|code| {
            asked.push(code);
            read_lookup(wrapped(Some(42), false).bytes())
        }).unwrap();
        assert_eq!(asked, [2, 3]);
        assert_eq!(protocol.methods(), Methods { check_service: 3, add_service: 4, list_services: 5, is_declared: 8 });
    }

    #[test]
    fn split_check_works_even_if_the_lookup_returns_null() {
        let protocol = detect(|code| {
            let reply = if code == 2 { wrapped(None, true) } else { direct(None) };
            read_lookup(reply.bytes())
        }).unwrap();
        assert_eq!(protocol.methods(), Methods { check_service: 3, add_service: 5, list_services: 6, is_declared: 9 });
    }

    #[test]
    fn wrapped_handle_and_absence_are_distinct() {
        for metadata in [false, true] {
            assert_eq!(read_lookup(wrapped(Some(42), metadata).bytes()).unwrap(), LookupReply::Service(Some(42)));
            assert_eq!(read_lookup(wrapped(None, metadata).bytes()).unwrap(), LookupReply::Service(None));
        }
    }

    #[test]
    fn an_accessor_is_not_a_service_handle() {
        let mut reply = status::went_through();
        reply.i32(1);
        reply.i32(1);
        object(&mut reply, Some(42));
        assert_eq!(read_lookup(reply.bytes()).unwrap(), LookupReply::Accessor);
    }

    #[test]
    fn malformed_transport_does_not_select_a_fallback_table() {
        let mut asked = Vec::new();
        let result = detect(|code| {
            asked.push(code);
            read_lookup(&[0; 12])
        });
        assert!(result.is_err());
        assert_eq!(asked, [2]);
        let reply = wrapped(Some(42), true);
        assert!(read_lookup(&reply.bytes()[..reply.bytes().len() - 1]).is_err());
    }

    #[test]
    fn nullable_service_and_metadata_parcelables_read_as_none() {
        let mut null_service = status::went_through();
        null_service.i32(0);
        assert_eq!(read_lookup(null_service.bytes()).unwrap(), LookupReply::Service(None));

        let mut null_metadata = status::went_through();
        null_metadata.i32(1);
        null_metadata.i32(0);
        null_metadata.i32(0);
        assert_eq!(read_lookup(null_metadata.bytes()).unwrap(), LookupReply::Service(None));
    }
}
