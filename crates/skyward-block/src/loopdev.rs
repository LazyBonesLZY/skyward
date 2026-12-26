//! Making a block device out of part of a file, which is how the bundles a
//! phone keeps its shared libraries in are opened.

#[cfg(any(target_os = "android", target_os = "linux"))]
pub use linux::*;

#[cfg(any(target_os = "android", target_os = "linux"))]
mod linux {
    use anyhow::{Context, Result};
    use std::fs::File;
    use std::os::fd::AsRawFd;
    use std::path::{Path, PathBuf};

    const CONTROL: &str = "/dev/loop-control";

    const GET_FREE: u32 = 0x4C82;
    const CONFIGURE: u32 = 0x4C0A;
    const CLEAR_FD: u32 = 0x4C01;

    /// The device only ever reads, and detaches itself once the last holder
    /// (both the [`Attached`] handle and any mount on top of it) closes.
    const READ_ONLY: u32 = 1;
    const AUTOCLEAR: u32 = 4;

    /// Every field is a plain number or a run of bytes, so the request is
    /// made by zeroing it and filling in what matters.
    #[repr(C)]
    struct Info {
        device: u64,
        inode: u64,
        rdevice: u64,
        offset: u64,
        size_limit: u64,
        number: u32,
        encrypt_type: u32,
        encrypt_key_size: u32,
        flags: u32,
        file_name: [u8; 64],
        crypt_name: [u8; 64],
        encrypt_key: [u8; 32],
        init: [u64; 2],
    }

    #[repr(C)]
    struct Config {
        fd: u32,
        block_size: u32,
        info: Info,
        reserved: [u64; 8],
    }

    const _: () = {
        assert!(std::mem::size_of::<Info>() == 232);
        assert!(std::mem::size_of::<Config>() == 304);
    };

    /// Build a `LOOP_CONFIGURE` request for a read-only loop device.
    ///
    /// `autoclear` must only be enabled when the caller keeps the loop device
    /// file descriptor open (via [`Attached`]) across `mount()`: closing the
    /// last fd on a `LO_FLAGS_AUTOCLEAR` loop device before `mount()` causes
    /// Linux `lo_release()` to immediately detach the backing file.
    fn configure_request(backing_fd: u32, offset: u64, length: u64, autoclear: bool) -> Config {
        let mut config: Config = unsafe { std::mem::zeroed() };
        config.fd = backing_fd;
        config.info.offset = offset;
        config.info.size_limit = length;
        config.info.flags = if autoclear { READ_ONLY | AUTOCLEAR } else { READ_ONLY };
        config
    }

    /// An attached read-only loop device whose device fd is kept open across
    /// `mount()` (the canonical Linux `mount -o loop` pattern).
    ///
    /// Hold this handle until `mount()` returns, then drop it:
    /// - After a successful `mount()`, the mounted filesystem holds its own
    ///   block-device reference, so dropping `Attached` keeps the mount active
    ///   while arming `LO_FLAGS_AUTOCLEAR` to detach the loop device on unmount.
    /// - If `mount()` fails (or never runs), dropping `Attached` closes the
    ///   last fd and the kernel immediately detaches the loop device.
    pub struct Attached {
        path: PathBuf,
        _device: File,
    }

    impl Attached {
        pub fn path(&self) -> &Path {
            &self.path
        }

        /// Explicitly release the loop device synchronously while still
        /// holding the device fd (for example, on a failed mount).
        pub fn detach(self) -> Result<()> {
            if unsafe { libc::ioctl(self._device.as_raw_fd(), CLEAR_FD as libc::Ioctl, 0) } < 0 {
                return Err(std::io::Error::last_os_error())
                    .with_context(|| format!("release {}", self.path.display()));
            }
            Ok(())
        }
    }

    impl AsRef<Path> for Attached {
        fn as_ref(&self) -> &Path {
            &self.path
        }
    }

    /// Open `file` from `offset` for `length` bytes as a read-only block device
    /// and return an [`Attached`] handle keeping the loop device fd open until
    /// dropped.
    pub fn attach(file: &Path, offset: u64, length: u64) -> Result<Attached> {
        let backing = File::open(file).with_context(|| format!("open {}", file.display()))?;
        attach_file(&backing, offset, length)
            .with_context(|| format!("attach {}", file.display()))
    }

    /// Attach an open file as a read-only loop device with `LO_FLAGS_AUTOCLEAR`
    /// and return an [`Attached`] handle keeping the device fd open across
    /// `mount()`. The loop device keeps its own kernel reference to `backing`.
    pub fn attach_file(backing: &File, offset: u64, length: u64) -> Result<Attached> {
        const MAX_ATTEMPTS: usize = 8;
        let control = File::open(CONTROL).with_context(|| format!("open {CONTROL}"))?;
        for attempt in 0..MAX_ATTEMPTS {
            let number = unsafe { libc::ioctl(control.as_raw_fd(), GET_FREE as libc::Ioctl) };
            if number < 0 {
                return Err(std::io::Error::last_os_error()).context("ask for a free loop device");
            }
            let path = free_device(number as u32)?;
            let device = File::options()
                .read(true)
                .write(true)
                .open(&path)
                .with_context(|| format!("open {}", path.display()))?;
            let mut config = configure_request(backing.as_raw_fd() as u32, offset, length, true);
            if unsafe { libc::ioctl(device.as_raw_fd(), CONFIGURE as libc::Ioctl, &mut config) } == 0 {
                return Ok(Attached { path, _device: device });
            }
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EBUSY) && attempt + 1 < MAX_ATTEMPTS {
                continue;
            }
            return Err(err).with_context(|| format!("configure loop device {}", path.display()));
        }
        unreachable!("loop terminates via return")
    }

    /// Release a loop device by path.
    pub fn detach(path: &Path) -> Result<()> {
        let device = File::options().read(true).write(true).open(path)
            .with_context(|| format!("open {}", path.display()))?;
        if unsafe { libc::ioctl(device.as_raw_fd(), CLEAR_FD as libc::Ioctl, 0) } < 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("release {}", path.display()));
        }
        Ok(())
    }

    /// Where the kernel put the loop device it just handed out: Android
    /// keeps its block devices in their own directory.
    fn free_device(number: u32) -> Result<PathBuf> {
        for dir in ["/dev/block", "/dev"] {
            let path = Path::new(dir).join(format!("loop{number}"));
            if path.exists() {
                return Ok(path);
            }
        }
        anyhow::bail!("the kernel handed out loop device {number}, which is in neither /dev/block nor /dev")
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn configure_request_sets_readonly_and_autoclear_contract() {
            let held = configure_request(7, 4096, 8192, true);
            assert_eq!(held.fd, 7);
            assert_eq!(held.info.offset, 4096);
            assert_eq!(held.info.size_limit, 8192);
            assert_eq!(held.info.flags, READ_ONLY | AUTOCLEAR);

            let persistent = configure_request(9, 0, 1024, false);
            assert_eq!(persistent.fd, 9);
            assert_eq!(persistent.info.flags, READ_ONLY);
            assert_eq!(persistent.info.flags & AUTOCLEAR, 0);
        }

        #[test]
        fn attached_handle_keeps_device_fd_open_until_dropped() {
            let file = File::open("/dev/null").unwrap();
            let fd = file.as_raw_fd();
            let attached = Attached {
                path: PathBuf::from("/dev/block/loop0"),
                _device: file,
            };
            assert_eq!(attached.path(), Path::new("/dev/block/loop0"));
            assert_eq!(attached.as_ref(), Path::new("/dev/block/loop0"));
            // Device fd stays open across the handle's lifetime (so mount() sees refcnt >= 1).
            assert!(unsafe { libc::fcntl(fd, libc::F_GETFD) } >= 0);
            drop(attached);
            // Dropping the handle closes the device fd so LO_FLAGS_AUTOCLEAR takes effect.
            assert_eq!(unsafe { libc::fcntl(fd, libc::F_GETFD) }, -1);
            assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EBADF));
        }
    }
}
