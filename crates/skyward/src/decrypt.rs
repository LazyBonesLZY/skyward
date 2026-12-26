//! Opening the data partition and its users' own files on a thread of its
//! own, so the screen keeps up: the keys come from the secure world, and
//! what a user enters at their screen lock is checked slowly on purpose.

use crate::runtime_logic::{held_off_in, hold_off_in, zeroize, HELD_OFF_DIR};
use anyhow::Result;
use skyward_binder::driver::Binder;
use skyward_crypto::data::{self, Closed, Opening};
use skyward_crypto::keymint::KeyMint;
use skyward_crypto::refused::Refused;
use skyward_sys::worker::Worker;
use std::os::fd::RawFd;
use std::path::Path;

pub enum Job {
    /// Open the partition as far as it opens with nothing a user knows.
    Open,
    /// Open the own files of `user` with what they entered at their screen
    /// lock; `closed` are the users whose own files are still closed.
    Unlock { closed: Vec<Closed>, user: u32, credential: Vec<u8> },
}

/// How a job ended: what it opened, or why it did not.
pub enum Ended {
    Opened(Result<Opening, String>),
    /// The users whose own files are still closed once those of `user`
    /// opened, or why theirs did not.
    Unlocked { user: u32, still: Result<Vec<Closed>, NotOpened> },
}

/// Why what a user entered at their screen lock did not open their own
/// files.
pub enum NotOpened {
    /// The phone's secure hardware turned it down, answering at `at` on
    /// [`boottime_ms`]'s clock.
    Refused { how: Refused, at: u64 },
    /// Anything else, in words for the page.
    Failed(String),
}

/// A job done on a thread of its own, which the screen lets go once the
/// job has ended.
pub struct Decryptor {
    /// Tells how the job ended, once.
    worker: Worker<Ended>,
}

struct Secret(Vec<u8>);

impl Drop for Secret {
    fn drop(&mut self) {
        zeroize(&mut self.0);
    }
}

impl Decryptor {
    pub fn start(job: Job) -> Result<Decryptor> {
        let worker = Worker::start("decrypt", move |tell| {
            tell.tell(match job {
                Job::Open => Ended::Opened(with_data_keys(data::open_without_credential)),
                Job::Unlock { closed, user, credential } => {
                    let credential = Secret(credential);
                    let still = unlock(&closed, user, &credential.0);
                    drop(credential);
                    Ended::Unlocked { user, still }
                }
            });
        })?;
        Ok(Decryptor { worker })
    }

    /// Readable once the job has ended.
    pub fn fd(&self) -> RawFd {
        self.worker.fd()
    }

    /// How the job ended, once it has.
    pub fn ended(&self) -> Option<Ended> {
        self.worker.events().pop()
    }

    /// Whether the worker thread has terminated (including on panic).
    pub fn worker_ended(&self) -> bool {
        self.worker.ended()
    }
}

/// Open the own files of `user` with `credential`, what they entered at
/// their screen lock, with the phone's key service reached afresh for it;
/// give the users of `closed` whose own files are still closed, or why
/// those of `user` did not open.
fn unlock(closed: &[Closed], user: u32, credential: &[u8]) -> Result<Vec<Closed>, NotOpened> {
    let done = (|| {
        let binder = Binder::open()?;
        let service = KeyMint::open(&binder)?;
        data::unlock(&service, closed, user, credential)
    })();
    done.map_err(|e| match Refused::told_by(&e) {
        Some(how) => NotOpened::Refused { how, at: boottime_ms() },
        None => NotOpened::Failed(format!("{e:#}")),
    })
}

/// Milliseconds on the clock that goes on while the phone sleeps, as the
/// clocks of its secure hardware do.
pub fn boottime_ms() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut ts) };
    assert_eq!(rc, 0, "read the clock that goes on while the phone sleeps");
    ts.tv_sec as u64 * 1000 + ts.tv_nsec as u64 / 1_000_000
}

/// Keep that the secure hardware takes no try at the screen lock of
/// `user` until `until` on [`boottime_ms`]'s clock.
pub fn hold_off(user: u32, until: u64) -> Result<()> {
    hold_off_in(Path::new(HELD_OFF_DIR), user, until)
}

/// How many milliseconds the secure hardware still holds off tries at the
/// screen lock of `user`, as far as it told; none once it takes them.
pub fn held_off(user: u32) -> Result<Option<u64>> {
    held_off_in(Path::new(HELD_OFF_DIR), user, boottime_ms())
}

/// Do `work` with what reaching the data partition takes: the phone's key
/// service, reached afresh for it, where the phone's own table has the
/// partition encrypted, and nothing where it has not, so that a partition
/// kept as the plain filesystem it is opens on a phone whose key service
/// does not start. Says why it failed in words for the page.
pub fn with_data_keys<T>(work: impl FnOnce(Option<&KeyMint>) -> Result<T>) -> Result<T, String> {
    let done = (|| {
        if !data::keyed()? {
            return work(None);
        }
        let binder = Binder::open()?;
        let service = KeyMint::open(&binder)?;
        work(Some(&service))
    })();
    done.map_err(|e| format!("{e:#}"))
}
