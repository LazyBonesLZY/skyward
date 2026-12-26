//! Making a block device out of part of a file, which is how the bundles a
//! phone keeps its shared libraries in are opened.

#[cfg(target_os = "android")]
pub use android::*;

#[cfg(target_os = "android")]
mod android {
    use anyhow::{Context, Result};
    use std::fs::File;
    use std::os::fd::AsRawFd;
    use std::path::{Path, PathBuf};

    const CONTROL: &str = "/dev/loop-control";

    const GET_FREE: u32 = 0x4C82;
    const CONFIGURE: u32 = 0x4C0A;
    const CLEAR_FD: u32 = 0x4C01;

    /// The device only ever reads, and detaches itself once whatever is
    /// mounted from it is unmounted.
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

    /// Open `file` from `offset` for `length` bytes as a block device, and
    /// give its path. The device goes away once whatever is mounted from it
    /// is unmounted.
    pub fn attach(file: &Path, offset: u64, length: u64) -> Result<PathBuf> {
        let backing = File::open(file).with_context(|| format!("open {}", file.display()))?;
        attach_file(&backing, offset, length)
            .with_context(|| format!("attach {}", file.display()))
    }

    /// Attach an open file. The loop device keeps its own reference to it.
    pub fn attach_file(backing: &File, offset: u64, length: u64) -> Result<PathBuf> {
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
            let mut config: Config = unsafe { std::mem::zeroed() };
            config.fd = backing.as_raw_fd() as u32;
            config.info.offset = offset;
            config.info.size_limit = length;
            config.info.flags = READ_ONLY | AUTOCLEAR;
            if unsafe { libc::ioctl(device.as_raw_fd(), CONFIGURE as libc::Ioctl, &mut config) } == 0 {
                return Ok(path);
            }
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EBUSY) && attempt + 1 < MAX_ATTEMPTS {
                continue;
            }
            return Err(err).with_context(|| format!("configure loop device {}", path.display()));
        }
        unreachable!("loop terminates via return")
    }

    /// Release a loop device after a failed mount.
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
}
