use anyhow::{bail, ensure, Context, Result};
use cpio::{NewcBuilder, NewcReader};
use std::collections::HashMap;
use std::ffi::{CString, OsStr};
use std::fs;
use std::io::{Cursor, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

/// One cpio entry with the metadata the kernel restores when it unpacks the
/// archive into rootfs.
#[derive(Clone)]
pub struct Entry {
    pub name: String,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub mtime: u32,
    pub nlink: u32,
    pub dev: (u32, u32),
    pub rdev: (u32, u32),
    pub data: Vec<u8>,
    pub(crate) ino: Option<u32>,
}

const S_IFMT: u32 = 0o170000;
const S_IFDIR: u32 = 0o040000;
const S_IFREG: u32 = 0o100000;
const S_IFLNK: u32 = 0o120000;
const S_IFCHR: u32 = 0o020000;
const S_IFBLK: u32 = 0o060000;
const S_IFIFO: u32 = 0o010000;
const S_IFSOCK: u32 = 0o140000;

/// The permissions a stock ramdisk gives its links, such as the commands
/// in system/bin that stand for toybox.
const LINK_MODE: u32 = 0o755;

impl Entry {
    pub fn is_dir(&self) -> bool {
        self.mode & S_IFMT == S_IFDIR
    }
}

/// An initramfs held in memory, so entries keep their owners, modes and
/// device numbers exactly as the archive had them.
pub struct Ramdisk {
    pub entries: Vec<Entry>,
}

/// Maximum uncompressed ramdisk size accepted during decoding (512 MiB).
const MAX_DECOMPRESSED_RAMDISK: usize = 512 << 20;
/// Maximum initial per-entry preallocation before reading from an archive.
const MAX_ENTRY_PREALLOC: usize = 1 << 20;

impl Ramdisk {
    /// Unpack an LZ4 (legacy or standard framing) compressed newc archive, as
    /// Android boot images carry.
    pub fn decode(compressed: &[u8]) -> Result<Self> {
        let cpio = if compressed.starts_with(&LZ4_LEGACY_MAGIC.to_le_bytes()) {
            unlz4_legacy(compressed).context("lz4 legacy decode")?
        } else {
            let mut cpio = Vec::new();
            let limit = MAX_DECOMPRESSED_RAMDISK as u64;
            lz4_flex::frame::FrameDecoder::new(compressed)
                .take(limit + 1)
                .read_to_end(&mut cpio)
                .context("lz4 decode")?;
            ensure!(
                cpio.len() <= MAX_DECOMPRESSED_RAMDISK,
                "decompressed ramdisk exceeds {MAX_DECOMPRESSED_RAMDISK} bytes"
            );
            cpio
        };
        Self::decode_cpio(&cpio)
    }

    /// Unpack one or more concatenated uncompressed SVR4 `newc` cpio archives.
    pub fn decode_cpio(cpio: &[u8]) -> Result<Self> {
        let mut entries = Vec::new();
        let mut pos = 0usize;
        while pos < cpio.len() {
            while pos < cpio.len() && cpio[pos] == 0 {
                pos += 1;
            }
            if pos == cpio.len() {
                break;
            }
            let mut rest = Cursor::new(&cpio[pos..]);
            loop {
                let mut r = NewcReader::new(rest).context("cpio entry")?;
                if r.entry().is_trailer() {
                    rest = r.finish().context("cpio trailer end")?;
                    pos += rest.position() as usize;
                    break;
                }
                let e = r.entry();
                let prealloc = (e.file_size() as usize).min(MAX_ENTRY_PREALLOC);
                let mut entry = Entry {
                    name: e.name().to_string(),
                    mode: e.mode(),
                    uid: e.uid(),
                    gid: e.gid(),
                    mtime: e.mtime(),
                    nlink: e.nlink(),
                    dev: (e.dev_major(), e.dev_minor()),
                    rdev: (e.rdev_major(), e.rdev_minor()),
                    data: Vec::with_capacity(prealloc),
                    ino: Some(e.ino()),
                };
                r.read_to_end(&mut entry.data)
                    .with_context(|| format!("cpio data of {}", entry.name))?;
                entries.push(entry);
                rest = r.finish().context("cpio entry end")?;
            }
        }
        Ok(Ramdisk { entries })
    }

    /// Pack as a newc archive compressed the way AOSP packs boot ramdisks,
    /// with the reference `lz4` tool in legacy framing (the kernel's initramfs
    /// unpacker reads no other LZ4 framing) at its highest compression.
    pub fn encode(&self) -> Result<Vec<u8>> {
        lz4_tool(&self.archive()?)
    }

    /// Pack as a newc archive, uncompressed.
    pub fn archive(&self) -> Result<Vec<u8>> {
        let mut cpio = Vec::new();
        let mut next_ino = 300_000u32;
        let mut hardlinks: HashMap<((u32, u32), u32), u32> = HashMap::new();
        for e in &self.entries {
            let size = u32::try_from(e.data.len()).with_context(|| format!("{} is too large", e.name))?;
            let ino = if e.nlink > 1
                && let Some(orig) = e.ino
            {
                if let Some(&mapped) = hardlinks.get(&(e.dev, orig)) {
                    mapped
                } else {
                    let assigned = next_ino;
                    next_ino = next_ino.checked_add(1).context("too many cpio entries")?;
                    hardlinks.insert((e.dev, orig), assigned);
                    assigned
                }
            } else {
                let assigned = next_ino;
                next_ino = next_ino.checked_add(1).context("too many cpio entries")?;
                assigned
            };
            let mut w = NewcBuilder::new(&e.name)
                .ino(ino)
                .mode(e.mode)
                .uid(e.uid)
                .gid(e.gid)
                .mtime(e.mtime)
                .nlink(e.nlink)
                .dev_major(e.dev.0)
                .dev_minor(e.dev.1)
                .rdev_major(e.rdev.0)
                .rdev_minor(e.rdev.1)
                .write(&mut cpio, size);
            w.write_all(&e.data)?;
            w.finish()?;
        }
        cpio::newc::trailer(&mut cpio)?;
        Ok(cpio)
    }

    pub fn find(&self, name: &str) -> Option<&Entry> {
        self.entries.iter().find(|e| e.name == name)
    }

    /// Unpack the archive over `root`, as the kernel unpacks each archive of
    /// an initramfs over those before it: an entry takes the place of what
    /// is there of another kind, a folder already there stays, and each
    /// entry gets the archive's owner, mode and time, a folder's time once
    /// everything in it is in. Where a file is already there, the entry is
    /// made anew, where the kernel writes over it, so that a program
    /// running from that file is left alone.
    pub fn unpack(&self, root: &Path) -> Result<()> {
        let mut dirs = Vec::new();
        for e in &self.entries {
            let rel = safe_rel_path(&e.name)?;
            let path = checked_target(root, &rel)?;
            unpack(e, &path).with_context(|| format!("unpack {}", path.display()))?;
            if e.is_dir() {
                dirs.push((path, e.mtime));
            }
        }
        for (path, mtime) in dirs {
            set_time(&path, mtime).with_context(|| format!("unpack {}", path.display()))?;
        }
        Ok(())
    }

    /// Replace a regular file's contents, keeping its owner and mode.
    pub fn replace(&mut self, name: &str, data: Vec<u8>) -> Result<()> {
        match self.entries.iter_mut().find(|e| e.name == name) {
            Some(e) if e.mode & S_IFMT == S_IFREG => {
                e.data = data;
                Ok(())
            }
            Some(_) => bail!("{name} is not a regular file"),
            None => bail!("{name} is not in the ramdisk"),
        }
    }

    /// Ensure a root-owned directory exists in the ramdisk.
    pub fn mkdir(&mut self, name: &str) -> Result<()> {
        match self.find(name) {
            Some(entry) if entry.is_dir() => Ok(()),
            Some(_) => bail!("{name} is in the ramdisk and is not a directory"),
            None => self.insert(name, S_IFDIR | 0o755, Vec::new()),
        }
    }

    /// Add a root-owned regular file, creating missing parent directories.
    pub fn add(&mut self, name: &str, mode: u32, data: Vec<u8>) -> Result<()> {
        self.insert(name, S_IFREG | mode, data)
    }

    /// Point `name` to `target`: a link already there is pointed anew, and
    /// otherwise a root-owned link is added, creating missing parent
    /// directories.
    pub fn link(&mut self, name: &str, target: &str) -> Result<()> {
        match self.entries.iter_mut().find(|e| e.name == name) {
            Some(e) if e.mode & S_IFMT == S_IFLNK => {
                e.data = target.as_bytes().to_vec();
                Ok(())
            }
            Some(_) => bail!("{name} is in the ramdisk and is not a link"),
            None => self.insert(name, S_IFLNK | LINK_MODE, target.as_bytes().to_vec()),
        }
    }

    fn insert(&mut self, name: &str, mode: u32, data: Vec<u8>) -> Result<()> {
        ensure!(
            !name.is_empty() && !name.starts_with('/') && !name.ends_with('/'),
            "invalid ramdisk entry path {name:?}"
        );
        let parts: Vec<&str> = name.split('/').collect();
        ensure!(
            parts.iter().all(|part| !part.is_empty() && *part != "." && *part != ".."),
            "invalid ramdisk entry path {name:?}"
        );
        if self.find(name).is_some() {
            bail!("{name} is already in the ramdisk");
        }
        let mut parent = String::new();
        for part in &parts[..parts.len() - 1] {
            if !parent.is_empty() {
                parent.push('/');
            }
            parent.push_str(part);
            match self.find(&parent) {
                Some(e) if e.is_dir() => {}
                Some(_) => bail!("{parent} is not a directory"),
                None => self.entries.push(root_entry(&parent, S_IFDIR | 0o755, Vec::new())),
            }
        }
        self.entries.push(root_entry(name, mode, data));
        Ok(())
    }
}

fn root_entry(name: &str, mode: u32, data: Vec<u8>) -> Entry {
    let nlink = if mode & S_IFMT == S_IFDIR { 2 } else { 1 };
    Entry { name: name.to_string(), mode, uid: 0, gid: 0, mtime: 0, nlink, dev: (0, 0), rdev: (0, 0), data, ino: None }
}

/// Validate a cpio entry name is strictly relative under `root` (rejecting
/// absolute paths, `..`, empty names, and bare `.`).
fn safe_rel_path(name: &str) -> Result<PathBuf> {
    let stripped = name.trim_start_matches("./");
    ensure!(!stripped.is_empty() && !stripped.starts_with('/'), "unsafe ramdisk path {name:?}");
    let mut rel = PathBuf::new();
    for comp in Path::new(stripped).components() {
        match comp {
            Component::Normal(part) => rel.push(part),
            _ => bail!("unsafe ramdisk path {name:?}"),
        }
    }
    ensure!(!rel.as_os_str().is_empty(), "unsafe ramdisk path {name:?}");
    Ok(rel)
}

/// Resolve `root.join(rel)` while verifying no existing ancestor component is
/// a symlink that would escape `root`.
fn checked_target(root: &Path, rel: &Path) -> Result<PathBuf> {
    let mut cur = root.to_path_buf();
    let comps: Vec<_> = rel.components().collect();
    for comp in &comps[..comps.len().saturating_sub(1)] {
        cur.push(comp);
        match fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                bail!("refusing to traverse symlink parent {}", cur.display());
            }
            Ok(meta) if !meta.is_dir() => {
                bail!("parent {} is not a directory", cur.display());
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err).with_context(|| format!("inspect parent {}", cur.display())),
        }
    }
    Ok(root.join(rel))
}

fn c_path(path: &Path) -> Result<CString> {
    CString::new(path.as_os_str().as_bytes()).context("a NUL in the path")
}

/// One entry of [`Ramdisk::unpack`] at `path`.
fn unpack(e: &Entry, path: &Path) -> Result<()> {
    let kind = e.mode & S_IFMT;
    let mode = e.mode & 0o7777;
    let kept = match fs::symlink_metadata(path) {
        Ok(there) if there.is_dir() && kind == S_IFDIR => true,
        Ok(there) if there.is_dir() => {
            fs::remove_dir(path).context("take away the folder there")?;
            false
        }
        Ok(_) => {
            fs::remove_file(path).context("take away what is there")?;
            false
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => return Err(err).context("look at what is there"),
    };
    match kind {
        S_IFDIR if kept => {}
        S_IFDIR => fs::DirBuilder::new().mode(mode).create(path).context("make the folder")?,
        S_IFREG => {
            let mut file = fs::OpenOptions::new().write(true).create_new(true).mode(mode).open(path).context("make the file")?;
            file.write_all(&e.data).context("write the file")?;
        }
        S_IFLNK => std::os::unix::fs::symlink(OsStr::from_bytes(&e.data), path).context("make the link")?,
        S_IFCHR | S_IFBLK | S_IFIFO | S_IFSOCK => {
            let dev = libc::makedev(e.rdev.0 as _, e.rdev.1 as _);
            if unsafe { libc::mknod(c_path(path)?.as_ptr(), e.mode as libc::mode_t, dev) } != 0 {
                return Err(std::io::Error::last_os_error()).context("make the node");
            }
        }
        _ => bail!("mode {:o} is no kind of file", e.mode),
    }
    std::os::unix::fs::lchown(path, Some(e.uid), Some(e.gid)).context("give it its owner")?;
    // Taking an owner clears the set-ID bits, so the mode comes after; a
    // link has none of its own.
    if kind != S_IFLNK {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).context("give it its mode")?;
    }
    if kind != S_IFDIR {
        set_time(path, e.mtime)?;
    }
    Ok(())
}

/// Give `path` itself, a link or not, `mtime` as the time it was last
/// changed and read.
fn set_time(path: &Path, mtime: u32) -> Result<()> {
    let at = libc::timespec { tv_sec: mtime as libc::time_t, tv_nsec: 0 };
    let times = [at, at];
    if unsafe { libc::utimensat(libc::AT_FDCWD, c_path(path)?.as_ptr(), times.as_ptr(), libc::AT_SYMLINK_NOFOLLOW) } != 0 {
        return Err(std::io::Error::last_os_error()).context("give it its time");
    }
    Ok(())
}

/// The legacy LZ4 framing's magic number.
const LZ4_LEGACY_MAGIC: u32 = 0x184C_2102;
/// The most a block of the legacy framing unpacks to; the kernel unpacks no
/// more of one.
const LZ4_LEGACY_BLOCK: usize = 8 << 20;
/// Worst-case LZ4 compressed size for an 8 MiB block (`LZ4_COMPRESSBOUND`).
const LZ4_LEGACY_MAX_COMPRESSED: usize = LZ4_LEGACY_BLOCK + LZ4_LEGACY_BLOCK / 255 + 16;

/// `input` compressed in LZ4's legacy framing, the one the kernel's initramfs
/// unpacker reads: the magic number, then each 8 MiB of `input` as one LZ4
/// block with its compressed length before it. The kernel reads the ramdisks
/// the bootloader joins as one such stream, going on from one into the next
/// only where that one starts with the magic number. Compressed in process,
/// with no `lz4` tool, as the recovery does on the phone.
pub fn lz4_legacy(input: &[u8]) -> Vec<u8> {
    let mut out = LZ4_LEGACY_MAGIC.to_le_bytes().to_vec();
    for chunk in input.chunks(LZ4_LEGACY_BLOCK) {
        let block = lz4_flex::block::compress(chunk);
        let len = u32::try_from(block.len()).expect("8 MiB compresses to less than 4 GiB");
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&block);
    }
    out
}

/// Decompress one or more concatenated LZ4 legacy-framed streams (matching
/// Linux `lib/decompress_unlz4.c`), supporting incompressible 8 MiB blocks up
/// to `LZ4_COMPRESSBOUND(8 MiB)` and optional zero padding between/after
/// streams.
pub fn unlz4_legacy(input: &[u8]) -> Result<Vec<u8>> {
    ensure!(
        input.len() >= 4 && u32::from_le_bytes(input[..4].try_into().unwrap()) == LZ4_LEGACY_MAGIC,
        "input does not start with LZ4 legacy magic"
    );
    let mut out = Vec::new();
    let mut pos = 4usize;
    while pos < input.len() {
        let rest = &input[pos..];
        if rest.len() < 4 {
            ensure!(
                rest.iter().all(|&b| b == 0),
                "truncated LZ4 legacy block length at offset {pos}"
            );
            break;
        }
        let word = u32::from_le_bytes(rest[..4].try_into().unwrap());
        pos += 4;
        if word == LZ4_LEGACY_MAGIC {
            continue;
        }
        if word == 0 {
            while pos < input.len() && input[pos] == 0 {
                pos += 1;
            }
            if pos == input.len() {
                break;
            }
            ensure!(
                input.get(pos..pos + 4) == Some(&LZ4_LEGACY_MAGIC.to_le_bytes()),
                "unexpected trailing bytes after LZ4 legacy zero padding at offset {pos}"
            );
            pos += 4;
            continue;
        }
        let block_len = word as usize;
        ensure!(
            block_len <= LZ4_LEGACY_MAX_COMPRESSED,
            "LZ4 legacy block length {block_len} exceeds maximum {LZ4_LEGACY_MAX_COMPRESSED}"
        );
        let end = pos
            .checked_add(block_len)
            .filter(|&e| e <= input.len())
            .with_context(|| format!("truncated LZ4 legacy block of {block_len} bytes at offset {pos}"))?;
        let block = lz4_flex::block::decompress(&input[pos..end], LZ4_LEGACY_BLOCK)
            .with_context(|| format!("decompress LZ4 legacy block at offset {pos}"))?;
        let new_len = out
            .len()
            .checked_add(block.len())
            .filter(|&n| n <= MAX_DECOMPRESSED_RAMDISK)
            .with_context(|| format!("decompressed ramdisk exceeds {MAX_DECOMPRESSED_RAMDISK} bytes"))?;
        out.reserve(new_len - out.len());
        out.extend_from_slice(&block);
        pos = end;
    }
    Ok(out)
}

fn lz4_tool(input: &[u8]) -> Result<Vec<u8>> {
    let mut child = Command::new("lz4")
        .args(["-l", "-12", "--favor-decSpeed", "-c"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("run lz4 (install it, e.g. `brew install lz4`)")?;
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let input = input.to_vec();
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let out = child.wait_with_output().context("lz4")?;
    let wrote = writer.join().expect("lz4 writer thread");
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("lz4 exited with {}: {}", out.status, stderr.trim());
    }
    wrote.context("feed lz4")?;
    Ok(out.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_keeps_metadata() {
        let mut rd = Ramdisk { entries: Vec::new() };
        rd.add("system/bin/recovery", 0o750, b"binary".to_vec()).unwrap();
        rd.entries.push(Entry {
            name: "dev/console".into(),
            mode: 0o020600,
            uid: 0,
            gid: 0,
            mtime: 0,
            nlink: 1,
            dev: (0, 0),
            rdev: (5, 1),
            data: Vec::new(),
            ino: None,
        });
        let back = Ramdisk::decode(&rd.encode().unwrap()).unwrap();
        let names: Vec<&str> = back.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["system", "system/bin", "system/bin/recovery", "dev/console"]);
        let bin = back.find("system/bin/recovery").unwrap();
        assert_eq!((bin.mode, bin.data.as_slice()), (S_IFREG | 0o750, b"binary".as_slice()));
        assert_eq!(back.find("dev/console").unwrap().rdev, (5, 1));
        assert!(rd.add("system/bin/recovery", 0o644, Vec::new()).is_err());
    }

    /// What the reference `lz4` tool unpacks `packed` to.
    fn unpacked_by_the_tool(packed: &[u8]) -> Vec<u8> {
        let mut child = Command::new("lz4").args(["-d", "-c"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let input = packed.to_vec();
        let writer = std::thread::spawn(move || stdin.write_all(&input));
        let out = child.wait_with_output().unwrap();
        writer.join().unwrap().unwrap();
        assert!(out.status.success(), "lz4 -d exited with {}", out.status);
        out.stdout
    }

    #[test]
    fn a_legacy_stream_starts_with_its_magic_and_unpacks_whole() {
        // Past one block of 8 MiB, compressible in places.
        let input: Vec<u8> = (0..20u32 << 20).map(|i| if i % 3 == 0 { (i / 7) as u8 } else { 0x5a }).collect();
        let packed = lz4_legacy(&input);
        assert_eq!(packed[..4], [0x02, 0x21, 0x4c, 0x18]);
        assert!(packed.len() < input.len());
        assert_eq!(unpacked_by_the_tool(&packed), input, "the reference tool reads it");
        let mut back = Vec::new();
        lz4_flex::frame::FrameDecoder::new(packed.as_slice()).read_to_end(&mut back).unwrap();
        assert_eq!(back, input);
    }

    #[test]
    fn a_stream_after_the_vendor_ramdisk_is_read_on_into() {
        let mut vendor = Ramdisk { entries: Vec::new() };
        vendor.add("lib/modules/ufs_qcom.ko", 0o644, b"module".to_vec()).unwrap();
        let mut ours = Ramdisk { entries: Vec::new() };
        ours.add("init", 0o750, b"program".to_vec()).unwrap();
        let joined = [vendor.encode().unwrap(), lz4_legacy(&ours.archive().unwrap())].concat();
        assert_eq!(unpacked_by_the_tool(&joined), [vendor.archive().unwrap(), ours.archive().unwrap()].concat(), "both archives, one after the other");
    }

    #[test]
    fn a_link_is_kept_as_a_link_to_its_target() {
        let mut rd = Ramdisk { entries: Vec::new() };
        rd.add("system/bin/recovery", 0o750, b"binary".to_vec()).unwrap();
        rd.link("system/bin/zstd", "recovery").unwrap();
        rd.link("sbin/sh", "/system/bin/sh").unwrap();
        let back = Ramdisk::decode(&rd.encode().unwrap()).unwrap();
        let zstd = back.find("system/bin/zstd").unwrap();
        assert_eq!((zstd.mode, zstd.data.as_slice()), (S_IFLNK | LINK_MODE, b"recovery".as_slice()));
        assert_eq!((zstd.uid, zstd.gid, zstd.nlink), (0, 0, 1));
        assert!(back.find("sbin").is_some_and(Entry::is_dir), "a missing folder is made");
        assert!(rd.link("system/bin/recovery", "zstd").is_err(), "a file is no link to point anew");
        assert!(rd.link("system/bin/recovery/7za", "recovery").is_err(), "a file holds no links");
    }

    /// An entry owned by whoever runs the tests, who can give it that owner.
    fn mine(name: &str, mode: u32, data: &[u8]) -> Entry {
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        Entry { name: name.into(), mode, uid, gid, mtime: 1_500_000_000, nlink: 1, dev: (0, 0), rdev: (0, 0), data: data.to_vec(), ino: None }
    }

    #[test]
    fn unpacking_over_an_archive_unpacked_before_follows_the_kernel() {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // As the archives before it left the root.
        fs::write(root.join("init"), b"old program").unwrap();
        fs::create_dir(root.join("skyward")).unwrap();
        fs::write(root.join("skyward/system.toml"), b"id = \"test\"").unwrap();
        fs::DirBuilder::new().mode(0o700).create(root.join("dev")).unwrap();
        fs::write(root.join("etc"), b"a file").unwrap();
        std::os::unix::fs::symlink("nowhere", root.join("bin")).unwrap();
        let rd = Ramdisk {
            entries: vec![
                mine("init", S_IFLNK | 0o750, b"/system/bin/init"),
                mine("dev", S_IFDIR | 0o755, b""),
                mine("etc", S_IFLNK | 0o644, b"/system/etc"),
                mine("bin", S_IFDIR | 0o751, b""),
                mine("skyward", S_IFDIR | 0o750, b""),
                mine("system", S_IFDIR | 0o755, b""),
                mine("system/bin", S_IFDIR | 0o755, b""),
                mine("system/bin/init", S_IFREG | 0o750, b"new program"),
                mine("system/bin/pipe", S_IFIFO | 0o600, b""),
            ],
        };
        rd.unpack(root).unwrap();
        let meta = |name: &str| fs::symlink_metadata(root.join(name)).unwrap();
        assert_eq!(fs::read_link(root.join("init")).unwrap(), Path::new("/system/bin/init"), "a link in the file's place");
        assert_eq!(fs::read(root.join("skyward/system.toml")).unwrap(), b"id = \"test\"", "what the archive leaves out stays");
        assert_eq!(meta("dev").permissions().mode() & 0o7777, 0o755, "a folder there stays, with the archive's mode");
        assert_eq!(fs::read_link(root.join("etc")).unwrap(), Path::new("/system/etc"), "a link in the file's place");
        assert!(meta("bin").is_dir(), "a folder in the link's place");
        assert_eq!(meta("bin").permissions().mode() & 0o7777, 0o751);
        assert_eq!(fs::read(root.join("system/bin/init")).unwrap(), b"new program");
        assert_eq!(meta("system/bin/init").permissions().mode() & 0o7777, 0o750);
        assert!(meta("system/bin/pipe").file_type().is_fifo());
        for e in &rd.entries {
            let m = meta(&e.name);
            assert_eq!(m.mtime(), 1_500_000_000, "{} has the archive's time", e.name);
            assert_eq!((m.uid(), m.gid()), (e.uid, e.gid), "{} has the archive's owner", e.name);
        }
    }

    #[test]
    fn a_folder_with_files_in_it_keeps_its_place() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("lib")).unwrap();
        fs::write(dir.path().join("lib/modules.load"), b"").unwrap();
        let rd = Ramdisk { entries: vec![mine("lib", S_IFREG | 0o644, b"a file")] };
        assert!(rd.unpack(dir.path()).is_err());
        assert!(dir.path().join("lib/modules.load").exists());
    }

    #[test]
    fn a_link_already_there_is_pointed_anew_keeping_the_rest_of_its_entry() {
        let mut rd = Ramdisk { entries: Vec::new() };
        rd.add("system/bin/ziptool", 0o755, b"binary".to_vec()).unwrap();
        rd.entries.push(Entry {
            name: "system/bin/unzip".into(),
            mode: S_IFLNK | 0o755,
            uid: 0,
            gid: 2000,
            mtime: 0,
            nlink: 1,
            dev: (0, 0),
            rdev: (0, 0),
            data: b"ziptool".to_vec(),
            ino: None,
        });
        let count = rd.entries.len();
        rd.link("system/bin/unzip", "recovery").unwrap();
        let back = Ramdisk::decode(&rd.encode().unwrap()).unwrap();
        let unzip = back.find("system/bin/unzip").unwrap();
        assert_eq!((unzip.data.as_slice(), unzip.mode, unzip.gid), (b"recovery".as_slice(), S_IFLNK | 0o755, 2000));
        assert_eq!(back.entries.len(), count, "no second entry of the name");
        assert!(back.find("system/bin/ziptool").is_some(), "what it pointed to stays");
    }

    #[test]
    fn unlz4_legacy_handles_incompressible_8mib_and_concatenated_streams() {
        // Pseudo-random incompressible 8 MiB block whose LZ4-compressed size exceeds 8 MiB.
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let incompressible: Vec<u8> = (0..LZ4_LEGACY_BLOCK)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect();
        let packed = lz4_legacy(&incompressible);
        let block_len = u32::from_le_bytes(packed[4..8].try_into().unwrap()) as usize;
        assert!(block_len > LZ4_LEGACY_BLOCK, "block expanded past 8 MiB: {block_len}");
        assert_eq!(unlz4_legacy(&packed).unwrap(), incompressible);

        // Concatenated LZ4 legacy streams + concatenated CPIO archives.
        let mut a = Ramdisk { entries: Vec::new() };
        a.add("lib/modules/ufs.ko", 0o644, b"mod".to_vec()).unwrap();
        let mut b = Ramdisk { entries: Vec::new() };
        b.add("init", 0o755, b"init-bin".to_vec()).unwrap();
        let joined_lz4 = [lz4_legacy(&a.archive().unwrap()), vec![0, 0, 0, 0], lz4_legacy(&b.archive().unwrap())].concat();
        let decoded = Ramdisk::decode(&joined_lz4).unwrap();
        assert_eq!(decoded.find("lib/modules/ufs.ko").unwrap().data, b"mod");
        assert_eq!(decoded.find("init").unwrap().data, b"init-bin");

        let joined_cpio = [a.archive().unwrap(), vec![0, 0, 0, 0], b.archive().unwrap()].concat();
        let decoded_cpio = Ramdisk::decode_cpio(&joined_cpio).unwrap();
        assert_eq!(decoded_cpio.find("lib/modules/ufs.ko").unwrap().data, b"mod");
        assert_eq!(decoded_cpio.find("init").unwrap().data, b"init-bin");
    }

    #[test]
    fn unlz4_legacy_tolerates_short_trailing_nul_padding_only() {
        let payload = b"skyward-ramdisk-payload";
        let packed = lz4_legacy(payload);
        for pad in 1..=3 {
            let mut padded = packed.clone();
            padded.extend(std::iter::repeat_n(0u8, pad));
            assert_eq!(
                unlz4_legacy(&padded).unwrap(),
                payload,
                "{pad} trailing NUL byte(s) must stop cleanly"
            );
        }
        for bad in [&[1u8][..], &[0u8, 1][..], &[0u8, 0, 0xff][..]] {
            let mut truncated = packed.clone();
            truncated.extend_from_slice(bad);
            assert!(
                unlz4_legacy(&truncated).is_err(),
                "non-NUL trailing bytes {bad:?} must still fail"
            );
        }
    }

    #[test]
    fn hardlinks_preserve_shared_inode_on_round_trip() {
        let mut cpio = Vec::new();
        // SVR4 newc hardlinks: first link has file_size 0, second carries data, both share ino 42.
        NewcBuilder::new("bin/a").ino(42).mode(S_IFREG | 0o755).nlink(2).write(&mut cpio, 0).finish().unwrap();
        let mut w = NewcBuilder::new("bin/b").ino(42).mode(S_IFREG | 0o755).nlink(2).write(&mut cpio, 5);
        w.write_all(b"hello").unwrap();
        w.finish().unwrap();
        cpio::newc::trailer(&mut cpio).unwrap();

        let rd = Ramdisk::decode_cpio(&cpio).unwrap();
        let repacked = rd.archive().unwrap();
        let mut cur = Cursor::new(repacked.as_slice());
        let r1 = NewcReader::new(cur).unwrap();
        let ino1 = r1.entry().ino();
        cur = r1.finish().unwrap();
        let r2 = NewcReader::new(cur).unwrap();
        let ino2 = r2.entry().ino();
        assert_eq!(ino1, ino2, "hardlinks must keep the same inode");
    }

    #[test]
    fn malformed_cpio_huge_file_size_does_not_oom() {
        // Craft a minimal valid-looking 110-byte newc header claiming file_size = 0xFFFF_FFFF.
        let header = b"07070100000001000081a400000000000000000000000100000000ffffffff000000000000000000000000000000000000000500000000test\0\0\0";
        assert!(Ramdisk::decode_cpio(header).is_err());
    }

    #[test]
    fn unpack_rejects_cpio_slip_and_symlink_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        fs::create_dir(&outside).unwrap();
        let root = dir.path().join("root");
        fs::create_dir(&root).unwrap();

        for bad in ["/etc/evil", "../outside/evil", "a/../../outside/evil", ".", ""] {
            let rd = Ramdisk { entries: vec![mine(bad, S_IFREG | 0o644, b"x")] };
            assert!(rd.unpack(&root).is_err(), "{bad:?} must be rejected");
        }
        let rd = Ramdisk {
            entries: vec![
                mine("escape", S_IFLNK | 0o777, outside.to_str().unwrap().as_bytes()),
                mine("escape/pwned", S_IFREG | 0o644, b"x"),
            ],
        };
        assert!(rd.unpack(&root).is_err(), "symlink traversal must be rejected");
        assert!(!outside.join("pwned").exists());

        let mut rd2 = Ramdisk { entries: Vec::new() };
        assert!(rd2.add("/leading", 0o644, Vec::new()).is_err());
        assert!(rd2.add("a//b", 0o644, Vec::new()).is_err());
        assert!(rd2.add("a/../b", 0o644, Vec::new()).is_err());
    }
}
