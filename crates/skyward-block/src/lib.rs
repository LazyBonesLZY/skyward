use anyhow::{Context, Result};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

pub mod area;
pub mod dm;
pub mod erase;
pub mod fsck;
pub mod fstab;
pub mod loopdev;
pub mod mount;
pub mod probe;
pub mod tools;
pub mod usb;

pub const BY_NAME: &str = "/dev/block/by-name";

/// Page alignment and standard 4 MiB chunk size for high-throughput block I/O.
pub const IO_ALIGN: usize = 4096;
pub const IO_BUF_LEN: usize = 4 << 20;

/// A heap buffer aligned to [`IO_ALIGN`] (4096-byte page boundary) so block
/// and UFS scatter-gather transfers avoid unaligned bounce copies.
pub struct AlignedBuf {
    ptr: std::ptr::NonNull<u8>,
    len: usize,
    layout: std::alloc::Layout,
}

unsafe impl Send for AlignedBuf {}
unsafe impl Sync for AlignedBuf {}

impl AlignedBuf {
    pub fn new(len: usize) -> Self {
        let alloc_len = len.max(1);
        let layout = std::alloc::Layout::from_size_align(alloc_len, IO_ALIGN)
            .expect("valid page-aligned buffer layout");
        let raw = unsafe { std::alloc::alloc_zeroed(layout) };
        let Some(ptr) = std::ptr::NonNull::new(raw) else {
            std::alloc::handle_alloc_error(layout);
        };
        Self { ptr, len, layout }
    }
}

impl Default for AlignedBuf {
    fn default() -> Self {
        Self::new(IO_BUF_LEN)
    }
}

impl std::ops::Deref for AlignedBuf {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        if self.len == 0 {
            return &[];
        }
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}

impl std::ops::DerefMut for AlignedBuf {
    fn deref_mut(&mut self) -> &mut [u8] {
        if self.len == 0 {
            return &mut [];
        }
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        unsafe { std::alloc::dealloc(self.ptr.as_ptr(), self.layout) };
    }
}

/// Apply recovery block-queue tuning (`read_ahead_kb = 2048`, `nr_requests = 256`)
/// to `<sys_block>/<dev_name>/queue` on a best-effort basis.
pub fn tune_queue_in(sys_block: &Path, dev_name: &str) {
    let queue = sys_block.join(dev_name).join("queue");
    let _ = fs::write(queue.join("read_ahead_kb"), "2048");
    let _ = fs::write(queue.join("nr_requests"), "256");
}

/// A bootloader parameter such as `androidboot.slot_suffix`, from bootconfig
/// or, on kernels without it, the command line. Root tools can rewrite the
/// matching `ro.boot.*` properties; these files come from the kernel.
pub fn boot_param(key: &str) -> Result<Option<String>> {
    for src in ["/proc/bootconfig", "/proc/cmdline"] {
        match fs::read_to_string(src) {
            Ok(s) => {
                if let Some(v) = find_kv(&s, key) {
                    return Ok(Some(v));
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("read {src}")),
        }
    }
    Ok(None)
}

/// Active slot suffix (`_a` / `_b`), or `None` on devices that are not A/B.
pub fn slot_suffix() -> Result<Option<String>> {
    boot_param("androidboot.slot_suffix")
}

fn find_kv(haystack: &str, key: &str) -> Option<String> {
    // bootconfig form: one `key = "value"` (or `key = value`) per line.
    for line in haystack.lines() {
        if let Some((k, v)) = line.split_once('=')
            && k.trim() == key
        {
            let trimmed = v.trim().trim_end_matches([',', ';']).trim();
            let quoted = trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2;
            let val = if quoted { &trimmed[1..trimmed.len() - 1] } else { trimmed };
            if !val.is_empty() && (quoted || !val.contains(char::is_whitespace)) {
                return Some(val.to_string());
            }
        }
    }
    // Kernel cmdline form: whitespace-separated `key=value` tokens.
    for tok in haystack.split_whitespace() {
        if let Some(val) = tok.strip_prefix(key).and_then(|r| r.strip_prefix('=')) {
            let val = val.trim_end_matches([',', ';']).trim_matches('"');
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

#[derive(Debug, Clone)]
pub struct Partition {
    pub name: String,
    pub path: PathBuf,
}

/// Enumerate the `by-name` partition links, resolving each to its block device.
pub fn list_by_name(dir: impl AsRef<Path>) -> Result<Vec<Partition>> {
    let dir = dir.as_ref();
    let mut out = Vec::new();
    for ent in fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
        let ent = ent?;
        let name = ent.file_name().to_string_lossy().into_owned();
        let path = fs::canonicalize(ent.path()).unwrap_or_else(|_| ent.path());
        out.push(Partition { name, path });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

#[cfg(target_os = "android")]
pub fn size_bytes(path: impl AsRef<Path>) -> Result<u64> {
    use std::os::unix::io::AsRawFd;
    // _IOR(0x12, 114, size_t) on aarch64 Linux. bionic's ioctl request arg is
    // a c_int, so the request is reinterpreted into it rather than widened.
    const BLKGETSIZE64: u32 = 0x8008_1272;
    let f = fs::File::open(path.as_ref())
        .with_context(|| format!("open {}", path.as_ref().display()))?;
    let mut size: u64 = 0;
    let rc = unsafe {
        libc::ioctl(f.as_raw_fd(), BLKGETSIZE64 as libc::c_int, &mut size as *mut u64)
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error()).context("BLKGETSIZE64");
    }
    Ok(size)
}

#[cfg(not(target_os = "android"))]
pub fn size_bytes(_path: impl AsRef<Path>) -> Result<u64> {
    anyhow::bail!("size_bytes is only implemented on android")
}

/// A block device's (major, minor).
#[cfg(target_os = "android")]
pub fn devnum(path: impl AsRef<Path>) -> Result<(u32, u32)> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let p = path.as_ref();
    let meta = fs::metadata(p).with_context(|| format!("stat {}", p.display()))?;
    anyhow::ensure!(meta.file_type().is_block_device(), "{} is not a block device", p.display());
    let rdev = meta.rdev() as libc::dev_t;
    Ok((libc::major(rdev) as u32, libc::minor(rdev) as u32))
}

#[cfg(not(target_os = "android"))]
pub fn devnum(path: impl AsRef<Path>) -> Result<(u32, u32)> {
    anyhow::bail!("this host has no block device {}", path.as_ref().display())
}

/// Whether a block device is marked read-only, as Android marks one when
/// it mounts it read-only; writing to one so marked is refused whether or
/// not it is still mounted.
#[cfg(target_os = "android")]
pub fn read_only(path: impl AsRef<Path>) -> Result<bool> {
    use std::os::unix::io::AsRawFd;
    // _IO(0x12, 94)
    const BLKROGET: u32 = 0x125e;
    let p = path.as_ref();
    let f = fs::File::open(p).with_context(|| format!("open {}", p.display()))?;
    let mut marked: libc::c_int = 0;
    if unsafe { libc::ioctl(f.as_raw_fd(), BLKROGET as libc::c_int, &mut marked as *mut libc::c_int) } != 0 {
        return Err(std::io::Error::last_os_error()).with_context(|| format!("ask whether {} is read-only", p.display()));
    }
    Ok(marked != 0)
}

#[cfg(not(target_os = "android"))]
pub fn read_only(path: impl AsRef<Path>) -> Result<bool> {
    anyhow::bail!("this host has no block device {}", path.as_ref().display())
}

/// Mark a block device read-only, or take the mark off it.
#[cfg(target_os = "android")]
pub fn set_read_only(path: impl AsRef<Path>, read_only: bool) -> Result<()> {
    use std::os::unix::io::AsRawFd;
    // _IO(0x12, 93)
    const BLKROSET: u32 = 0x125d;
    let p = path.as_ref();
    let f = fs::File::open(p).with_context(|| format!("open {}", p.display()))?;
    let mark = libc::c_int::from(read_only);
    if unsafe { libc::ioctl(f.as_raw_fd(), BLKROSET as libc::c_int, &mark as *const libc::c_int) } != 0 {
        let what = if read_only { "mark" } else { "no longer mark" };
        return Err(std::io::Error::last_os_error()).with_context(|| format!("{what} {} read-only", p.display()));
    }
    Ok(())
}

#[cfg(not(target_os = "android"))]
pub fn set_read_only(path: impl AsRef<Path>, _read_only: bool) -> Result<()> {
    anyhow::bail!("this host has no block device {}", path.as_ref().display())
}

/// Drop the device's cached pages, so reading it back reads the flash.
#[cfg(target_os = "android")]
pub fn drop_cache(f: &fs::File) -> Result<()> {
    use std::os::fd::AsRawFd;
    let rc = unsafe { libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
    if rc != 0 {
        return Err(std::io::Error::from_raw_os_error(rc).into());
    }
    Ok(())
}

/// Hosts run the tests on plain files, whose reads come from the same
/// cache either way.
#[cfg(not(target_os = "android"))]
pub fn drop_cache(_: &fs::File) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aligned_buf_is_4k_page_aligned_and_4mb_by_default() {
        let mut buf = AlignedBuf::default();
        assert_eq!(buf.len(), 4 << 20);
        assert_eq!((buf.as_ptr() as usize) % IO_ALIGN, 0);
        buf[0] = 0x5a;
        buf[(4 << 20) - 1] = 0xa5;
        assert_eq!(buf[0], 0x5a);
        assert_eq!(buf[(4 << 20) - 1], 0xa5);
    }

    #[test]
    fn tune_queue_writes_read_ahead_and_nr_requests() {
        let dir = std::env::temp_dir().join(format!("skyward-block-queue-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("dm-7/queue")).unwrap();
        tune_queue_in(&dir, "dm-7");
        assert_eq!(fs::read_to_string(dir.join("dm-7/queue/read_ahead_kb")).unwrap(), "2048");
        assert_eq!(fs::read_to_string(dir.join("dm-7/queue/nr_requests")).unwrap(), "256");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn parses_slot_from_cmdline() {
        let line = "console=ttyMSM0 androidboot.slot_suffix=_b androidboot.hardware=qcom";
        assert_eq!(find_kv(line, "androidboot.slot_suffix").as_deref(), Some("_b"));
    }

    #[test]
    fn parses_slot_from_bootconfig() {
        let line = "androidboot.slot_suffix = \"_a\"\nandroidboot.force_normal_boot = \"1\"";
        assert_eq!(find_kv(line, "androidboot.slot_suffix").as_deref(), Some("_a"));
    }

    #[cfg(target_os = "android")]
    #[test]
    fn on_the_phone_a_device_marked_read_only_takes_no_writing_until_the_mark_is_off() {
        use std::io::Write;
        let losetup = |args: &[&str]| {
            let out = std::process::Command::new("/system/bin/losetup").args(args).output().unwrap();
            assert!(out.status.success(), "losetup {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        let image = std::env::temp_dir().join(format!("skyward-read-only-{}.img", std::process::id()));
        fs::File::create(&image).unwrap().set_len(1 << 20).unwrap();
        let device = PathBuf::from(losetup(&["-f", "--show", image.to_str().unwrap()]));
        let write = || fs::OpenOptions::new().write(true).open(&device).and_then(|mut f| f.write_all(&[0x5a; 4096]));
        assert!(!read_only(&device).unwrap());
        write().unwrap();
        set_read_only(&device, true).unwrap();
        assert!(read_only(&device).unwrap());
        assert_eq!(write().unwrap_err().raw_os_error(), Some(libc::EPERM), "it opens, and is not written");
        set_read_only(&device, false).unwrap();
        assert!(!read_only(&device).unwrap());
        write().unwrap();
        losetup(&["-d", device.to_str().unwrap()]);
        fs::remove_file(&image).unwrap();
    }
}
