//! USB drives plugged into the phone's port: found among the kernel's
//! disks by the USB bus they hang from, header-sniffed, and mounted read-only
//! (all partitions across all plugged disks, with on-demand FUSE-aware
//! read-write toggling for backups and file operations).

use crate::mount;
use anyhow::{bail, Context, Result};
use std::cmp::Ordering;
use std::collections::HashSet;
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

/// Where the kernel lists its disks, each a link to the device it is.
const SYS_BLOCK: &str = "/sys/block";

/// Where ueventd makes the nodes of disks and partitions.
const DEV_BLOCK: &str = "/dev/block";

/// Bytes read from the start of a block device to sniff its filesystem
/// superblock (68 KiB covers btrfs at 65536 + 64 and 64 KiB Linux swap).
const SNIFF_LEN: usize = 68 * 1024;

/// MBR extended-partition container entries are reported by the kernel as
/// 2 sectors (1024 bytes); skip them and any 0-sector partitions.
const MIN_PART_SECTORS: u64 = 3;

/// Paths checked for the bundled userspace `ntfs-3g` FUSE driver.
const NTFS3G_PATHS: [&str; 3] = ["/system/bin/ntfs-3g", "/skyward/ntfs-3g", "/sbin/ntfs-3g"];

/// Mount options tried in order when mounting NTFS read-write via `ntfs-3g`.
const NTFS3G_RW_OPTIONS: [&str; 3] = [
    "rw,nosuid,nodev,noexec,big_writes,recover",
    "rw,nosuid,nodev,noexec,recover",
    "rw,nosuid,nodev,noexec",
];

/// Filesystem signature identified from a partition's on-disk header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SniffedFs {
    Fat12,
    Fat16,
    Fat32,
    Exfat,
    Ntfs,
    Ext4,
    Ext3,
    Ext2,
    F2fs,
    Erofs,
    Btrfs,
    Xfs,
    Iso9660,
    Udf,
    Squashfs,
    Hfsplus,
    BitLocker,
    Luks,
    Lvm2,
    Swap,
}

impl SniffedFs {
    /// Human-readable filesystem name for diagnostics.
    pub fn label(self) -> &'static str {
        match self {
            SniffedFs::Fat12 => "FAT12",
            SniffedFs::Fat16 => "FAT16",
            SniffedFs::Fat32 => "FAT32",
            SniffedFs::Exfat => "exFAT",
            SniffedFs::Ntfs => "NTFS",
            SniffedFs::Ext4 => "ext4",
            SniffedFs::Ext3 => "ext3",
            SniffedFs::Ext2 => "ext2",
            SniffedFs::F2fs => "f2fs",
            SniffedFs::Erofs => "erofs",
            SniffedFs::Btrfs => "btrfs",
            SniffedFs::Xfs => "XFS",
            SniffedFs::Iso9660 => "ISO 9660",
            SniffedFs::Udf => "UDF",
            SniffedFs::Squashfs => "squashfs",
            SniffedFs::Hfsplus => "HFS+",
            SniffedFs::BitLocker => "BitLocker",
            SniffedFs::Luks => "LUKS",
            SniffedFs::Lvm2 => "LVM2",
            SniffedFs::Swap => "Linux swap",
        }
    }

    /// If this header belongs to a known non-mountable container/volume, return
    /// a clear diagnostic reason instead of attempting filesystem mounts.
    pub fn unsupported_reason(self) -> Option<&'static str> {
        match self {
            SniffedFs::BitLocker => Some("BitLocker-encrypted volume is not supported"),
            SniffedFs::Luks => Some("LUKS-encrypted volume is not supported"),
            SniffedFs::Lvm2 => Some("LVM2 physical volume is not supported"),
            SniffedFs::Swap => Some("Linux swap partition is not mountable"),
            _ => None,
        }
    }
}

/// Mount drivers supported by the USB OTG mount pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MountFormat {
    Vfat,
    Exfat,
    Ntfs3,
    NtfsLegacy,
    Ntfs3g,
    Ext4,
    Ext3,
    Ext2,
    F2fs,
    Erofs,
    Btrfs,
    Xfs,
    Iso9660,
    Udf,
    Squashfs,
    Hfsplus,
    Msdos,
}

impl MountFormat {
    /// Complete fallback order across all supported USB filesystem drivers.
    pub const ALL: [MountFormat; 17] = [
        MountFormat::Vfat,
        MountFormat::Exfat,
        MountFormat::Ntfs3,
        MountFormat::NtfsLegacy,
        MountFormat::Ntfs3g,
        MountFormat::Ext4,
        MountFormat::Ext3,
        MountFormat::Ext2,
        MountFormat::F2fs,
        MountFormat::Erofs,
        MountFormat::Btrfs,
        MountFormat::Xfs,
        MountFormat::Iso9660,
        MountFormat::Udf,
        MountFormat::Squashfs,
        MountFormat::Hfsplus,
        MountFormat::Msdos,
    ];

    /// Kernel filesystem name passed to `mount(2)`, or `None` for userspace FUSE.
    pub fn kernel_name(self) -> Option<&'static str> {
        match self {
            MountFormat::Vfat => Some("vfat"),
            MountFormat::Exfat => Some("exfat"),
            MountFormat::Ntfs3 => Some("ntfs3"),
            MountFormat::NtfsLegacy => Some("ntfs"),
            MountFormat::Ntfs3g => None,
            MountFormat::Ext4 => Some("ext4"),
            MountFormat::Ext3 => Some("ext3"),
            MountFormat::Ext2 => Some("ext2"),
            MountFormat::F2fs => Some("f2fs"),
            MountFormat::Erofs => Some("erofs"),
            MountFormat::Btrfs => Some("btrfs"),
            MountFormat::Xfs => Some("xfs"),
            MountFormat::Iso9660 => Some("iso9660"),
            MountFormat::Udf => Some("udf"),
            MountFormat::Squashfs => Some("squashfs"),
            MountFormat::Hfsplus => Some("hfsplus"),
            MountFormat::Msdos => Some("msdos"),
        }
    }

    /// Driver display name used in diagnostics and logs.
    pub fn display_name(self) -> &'static str {
        self.kernel_name().unwrap_or("ntfs-3g")
    }

    /// Read-only mount option sets tried in order for this driver.
    pub fn ro_options(self) -> &'static [&'static str] {
        match self {
            MountFormat::Vfat => &["utf8", ""],
            MountFormat::Exfat => &["iocharset=utf8", ""],
            MountFormat::Ntfs3 => &["iocharset=utf8", "iocharset=utf8,force", ""],
            MountFormat::NtfsLegacy => &["utf8", ""],
            // Note: ntfs-3g exposes UTF-8 natively without a `utf8` option
            // (and rejects `-o utf8` as unknown); try `big_writes` first for
            // integrated FUSE 28, then plain options (FUSE 3 compatible), then
            // `norecover` for read-only dirty media.
            MountFormat::Ntfs3g => &[
                "ro,nosuid,nodev,noexec,big_writes",
                "ro,nosuid,nodev,noexec",
                "ro,nosuid,nodev,noexec,norecover",
            ],
            MountFormat::Ext4 => &["", "noload"],
            MountFormat::Ext3 => &["", "noload"],
            MountFormat::Ext2 => &[""],
            MountFormat::F2fs => &["", "norecovery", "disable_roll_forward"],
            MountFormat::Erofs => &[""],
            MountFormat::Btrfs => &["", "norecovery"],
            MountFormat::Xfs => &["", "norecovery"],
            MountFormat::Iso9660 => &["utf8", ""],
            MountFormat::Udf => &["iocharset=utf8", ""],
            MountFormat::Squashfs => &[""],
            MountFormat::Hfsplus => &[""],
            MountFormat::Msdos => &[""],
        }
    }
}

/// Preferred drivers for a sniffed filesystem, tried before the fallback list.
fn preferred_formats(sniffed: SniffedFs) -> &'static [MountFormat] {
    match sniffed {
        SniffedFs::Fat12 | SniffedFs::Fat16 | SniffedFs::Fat32 => &[MountFormat::Vfat, MountFormat::Msdos],
        SniffedFs::Exfat => &[MountFormat::Exfat],
        SniffedFs::Ntfs => &[MountFormat::Ntfs3, MountFormat::NtfsLegacy, MountFormat::Ntfs3g],
        SniffedFs::Ext4 => &[MountFormat::Ext4],
        SniffedFs::Ext3 => &[MountFormat::Ext4, MountFormat::Ext3],
        SniffedFs::Ext2 => &[MountFormat::Ext4, MountFormat::Ext2],
        SniffedFs::F2fs => &[MountFormat::F2fs],
        SniffedFs::Erofs => &[MountFormat::Erofs],
        SniffedFs::Btrfs => &[MountFormat::Btrfs],
        SniffedFs::Xfs => &[MountFormat::Xfs],
        SniffedFs::Iso9660 => &[MountFormat::Iso9660, MountFormat::Udf],
        SniffedFs::Udf => &[MountFormat::Udf, MountFormat::Iso9660],
        SniffedFs::Squashfs => &[MountFormat::Squashfs],
        SniffedFs::Hfsplus => &[MountFormat::Hfsplus],
        SniffedFs::BitLocker | SniffedFs::Luks | SniffedFs::Lvm2 | SniffedFs::Swap => &[],
    }
}

/// Ordered list of mount drivers to try for a partition given its sniffed
/// header. Returns empty for known non-mountable formats (BitLocker, LUKS,
/// LVM2, swap).
pub fn format_order(sniffed: Option<SniffedFs>) -> Vec<MountFormat> {
    let Some(sniffed) = sniffed else {
        return MountFormat::ALL.to_vec();
    };
    if sniffed.unsupported_reason().is_some() {
        return Vec::new();
    }
    let mut order = Vec::with_capacity(MountFormat::ALL.len());
    for &fmt in preferred_formats(sniffed) {
        if !order.contains(&fmt) {
            order.push(fmt);
        }
    }
    for fmt in MountFormat::ALL {
        if !order.contains(&fmt) {
            order.push(fmt);
        }
    }
    order
}

/// Read up to 68 KiB from `dev` and identify its filesystem header.
/// Non-fatal on open/read errors (returns `None`).
pub fn sniff_filesystem(dev: &Path) -> Option<SniffedFs> {
    let mut file = fs::File::open(dev).ok()?;
    let mut buf = Vec::with_capacity(SNIFF_LEN);
    let mut chunk = [0u8; 8192];
    while buf.len() < SNIFF_LEN {
        let want = (SNIFF_LEN - buf.len()).min(chunk.len());
        match file.read(&mut chunk[..want]) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    sniff_bytes(&buf)
}

/// Pure-Rust filesystem header sniffer operating on the leading bytes of a
/// block device (up to 68 KiB).
pub fn sniff_bytes(buf: &[u8]) -> Option<SniffedFs> {
    // 1. Non-mountable known containers/encrypted volumes first so they never
    //    collide with FAT/NTFS boot-sector layouts.
    if buf.get(3..11) == Some(b"-FVE-FS-") {
        return Some(SniffedFs::BitLocker);
    }
    if buf.get(0..6) == Some(b"LUKS\xba\xbe") {
        return Some(SniffedFs::Luks);
    }
    if buf.get(512..520) == Some(b"LABELONE") {
        return Some(SniffedFs::Lvm2);
    }

    // 2. High-confidence 4-8 byte filesystem superblock signatures.
    if buf.get(3..11) == Some(b"NTFS    ") {
        return Some(SniffedFs::Ntfs);
    }
    if buf.get(3..11) == Some(b"EXFAT   ") {
        return Some(SniffedFs::Exfat);
    }
    if buf.get(0..4) == Some(b"XFSB") {
        return Some(SniffedFs::Xfs);
    }
    if matches!(buf.get(0..4), Some(b"hsqs" | b"sqsh")) {
        return Some(SniffedFs::Squashfs);
    }
    if buf.get(65536 + 64..65536 + 72) == Some(b"_BHRfS_M") {
        return Some(SniffedFs::Btrfs);
    }

    // 3. Superblocks at offset 1024 (ext2/3/4, f2fs, erofs).
    if let Some(ext) = sniff_ext(buf) {
        return Some(ext);
    }
    let f2fs_magic = 0xF2F5_2010u32.to_le_bytes();
    if [1024usize, 5120, 4096].into_iter().any(|off| buf.get(off..off + 4) == Some(&f2fs_magic)) {
        return Some(SniffedFs::F2fs);
    }
    if buf.get(1024..1028) == Some(&0xE0F5_E1E2u32.to_le_bytes()) {
        return Some(SniffedFs::Erofs);
    }

    // 4. Optical / bridge formats (ISO 9660 & UDF at sector 16 = 32768).
    if let Some(iso_or_udf) = sniff_iso_udf(buf) {
        return Some(iso_or_udf);
    }

    // 5. FAT12 / FAT16 / FAT32 boot sector + BPB validation.
    if let Some(fat) = sniff_fat(buf) {
        return Some(fat);
    }

    // 6. HFS+ / HFSX (2-byte magic at 1024, checked after stronger magics).
    if matches!(buf.get(1024..1026), Some(b"H+" | b"HX")) {
        return Some(SniffedFs::Hfsplus);
    }

    // 7. Linux swap (4 KiB, 16 KiB, and 64 KiB page sizes).
    for off in [4086usize, 16374, 65526] {
        if matches!(buf.get(off..off + 10), Some(b"SWAPSPACE2" | b"SWAP-SPACE")) {
            return Some(SniffedFs::Swap);
        }
    }

    None
}

fn sniff_ext(buf: &[u8]) -> Option<SniffedFs> {
    if buf.get(1024 + 56..1024 + 58) != Some(&0xEF53u16.to_le_bytes()) {
        return None;
    }
    if buf.len() < 1024 + 104 {
        return Some(SniffedFs::Ext4);
    }
    let le32 = |off: usize| u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]);
    let compat = le32(1024 + 92);
    let incompat = le32(1024 + 96);
    let ro_compat = le32(1024 + 100);
    const EXT3_COMPAT_HAS_JOURNAL: u32 = 0x0004;
    const EXT4_INCOMPAT_MASK: u32 = 0x0040 | 0x0080 | 0x0100 | 0x0200 | 0x2000 | 0x4000 | 0x8000 | 0x1_0000;
    const EXT4_RO_COMPAT_MASK: u32 = 0x0008 | 0x0010 | 0x0020 | 0x0040 | 0x0400;
    if (incompat & EXT4_INCOMPAT_MASK) != 0 || (ro_compat & EXT4_RO_COMPAT_MASK) != 0 {
        Some(SniffedFs::Ext4)
    } else if (compat & EXT3_COMPAT_HAS_JOURNAL) != 0 {
        Some(SniffedFs::Ext3)
    } else {
        Some(SniffedFs::Ext2)
    }
}

fn sniff_iso_udf(buf: &[u8]) -> Option<SniffedFs> {
    match buf.get(32769..32774) {
        Some(b"BEA01" | b"NSR02" | b"NSR03") => return Some(SniffedFs::Udf),
        Some(b"CD001") => return Some(SniffedFs::Iso9660),
        _ => {}
    }
    for k in 1..8usize {
        let off = 32768 + k * 2048 + 1;
        if matches!(buf.get(off..off + 5), Some(b"NSR02" | b"NSR03")) {
            return Some(SniffedFs::Udf);
        }
    }
    None
}

fn sniff_fat(buf: &[u8]) -> Option<SniffedFs> {
    if buf.len() < 512 || buf[510] != 0x55 || buf[511] != 0xAA {
        return None;
    }
    let bytes_per_sector = u16::from_le_bytes([buf[11], buf[12]]);
    let sectors_per_cluster = buf[13];
    let reserved_sectors = u16::from_le_bytes([buf[14], buf[15]]);
    let num_fats = buf[16];
    let root_entries = u16::from_le_bytes([buf[17], buf[18]]);
    let total_16 = u16::from_le_bytes([buf[19], buf[20]]);
    let fat_16 = u16::from_le_bytes([buf[22], buf[23]]);
    let total_32 = u32::from_le_bytes([buf[32], buf[33], buf[34], buf[35]]);
    let fat_32 = u32::from_le_bytes([buf[36], buf[37], buf[38], buf[39]]);

    let valid_bpb = matches!(bytes_per_sector, 512 | 1024 | 2048 | 4096)
        && sectors_per_cluster > 0
        && sectors_per_cluster.is_power_of_two()
        && reserved_sectors >= 1
        && (1..=4).contains(&num_fats);

    if valid_bpb {
        if &buf[82..87] == b"FAT32" || (fat_16 == 0 && fat_32 != 0 && root_entries == 0) {
            return Some(SniffedFs::Fat32);
        }
        if &buf[54..59] == b"FAT16" {
            return Some(SniffedFs::Fat16);
        }
        if &buf[54..59] == b"FAT12" {
            return Some(SniffedFs::Fat12);
        }
        if fat_16 != 0 {
            let total = if total_16 != 0 { u32::from(total_16) } else { total_32 };
            let root_dir_sectors = (u32::from(root_entries) * 32).div_ceil(u32::from(bytes_per_sector));
            let first_data = u32::from(reserved_sectors) + u32::from(num_fats) * u32::from(fat_16) + root_dir_sectors;
            if total > first_data {
                let clusters = (total - first_data) / u32::from(sectors_per_cluster);
                return Some(if clusters < 4085 {
                    SniffedFs::Fat12
                } else if clusters < 65525 {
                    SniffedFs::Fat16
                } else {
                    SniffedFs::Fat32
                });
            }
        }
    }

    // Minimal boot sectors carrying explicit FAT type strings.
    if &buf[82..90] == b"FAT32   " {
        return Some(SniffedFs::Fat32);
    }
    if &buf[54..62] == b"FAT16   " {
        return Some(SniffedFs::Fat16);
    }
    if &buf[54..62] == b"FAT12   " {
        return Some(SniffedFs::Fat12);
    }
    None
}

/// How a mounted USB partition is backed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MountedFs {
    /// Mounted via Linux `mount(2)` with `fs` and the fs-specific read-only
    /// option string that succeeded (e.g. `"utf8"`, `"noload"`, `""`).
    Kernel { fs: &'static str, ro_options: String },
    /// Mounted via userspace FUSE `ntfs-3g` binary.
    Ntfs3g { bin: PathBuf },
}

impl MountedFs {
    /// Filesystem / driver name for display and diagnostics.
    pub fn name(&self) -> &'static str {
        match self {
            MountedFs::Kernel { fs, .. } => fs,
            MountedFs::Ntfs3g { .. } => "ntfs-3g",
        }
    }

    /// Whether the filesystem format itself is inherently read-only.
    pub fn is_read_only_fs(&self) -> bool {
        matches!(self, MountedFs::Kernel { fs: "erofs" | "iso9660" | "squashfs", .. })
    }
}

/// One mounted USB partition (or whole-disk superfloppy).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountedPart {
    pub disk: String,
    pub part: String,
    pub dev: PathBuf,
    pub mountpoint: PathBuf,
    pub fs: MountedFs,
    pub bytes: u64,
}

impl MountedPart {
    /// Toggle this mounted USB partition between writable (`true`) and
    /// read-only (`false`), handling both FUSE `ntfs-3g` (unmount + remount)
    /// and kernel filesystems mounted with `noload`/`norecovery`.
    pub fn set_writable(&self, writable: bool) -> Result<()> {
        if writable && self.fs.is_read_only_fs() {
            return Err(std::io::Error::from_raw_os_error(libc::EROFS))
                .with_context(|| format!("{} ({}) is a read-only filesystem", self.part, self.fs.name()));
        }
        if let Ok(currently_ro) = mount::is_read_only(&self.mountpoint)
            && currently_ro == !writable
        {
            return Ok(());
        }
        if !writable {
            unsafe { libc::sync() };
        }
        match &self.fs {
            MountedFs::Ntfs3g { bin } => self.remount_ntfs3g(bin, writable),
            MountedFs::Kernel { fs, ro_options } => self.remount_kernel(fs, ro_options, writable),
        }
    }

    fn remount_ntfs3g(&self, bin: &Path, writable: bool) -> Result<()> {
        unmount_with_retry(&self.mountpoint, 20)?;
        let option_sets: &[&str] = if writable { &NTFS3G_RW_OPTIONS } else { MountFormat::Ntfs3g.ro_options() };
        match mount_ntfs3g_with_retry(bin, &self.dev, &self.mountpoint, option_sets) {
            Ok(()) => Ok(()),
            Err(err) => {
                if writable {
                    // Best-effort restore read-only mount so the user's drive
                    // remains readable after a refused RW toggle (e.g. Windows
                    // Fast Startup / hibernated NTFS volume).
                    let _ = mount_ntfs3g_with_retry(bin, &self.dev, &self.mountpoint, MountFormat::Ntfs3g.ro_options());
                }
                let mode = if writable { "writable" } else { "read-only" };
                Err(err).with_context(|| format!("remount {} ({}) {mode} via ntfs-3g", self.part, self.mountpoint.display()))
            }
        }
    }

    fn remount_kernel(&self, fs: &str, ro_options: &str, writable: bool) -> Result<()> {
        match mount::remount_writable(&self.mountpoint, writable) {
            Ok(()) => Ok(()),
            Err(err) => {
                if !writable || !is_remount_fallback_errno(&err) {
                    return Err(err);
                }
                // Kernel mounts using `noload`/`norecovery`/`disable_roll_forward`
                // cannot flip RW in-place via MS_REMOUNT; unmount and remount RW.
                unmount_with_retry(&self.mountpoint, 20)?;
                let rw_opts = kernel_rw_options(ro_options);
                match mount::mount(&self.dev, &self.mountpoint, fs, &rw_opts) {
                    Ok(()) => Ok(()),
                    Err(rw_err) => {
                        let ro_opts = kernel_ro_options(ro_options);
                        let _ = mount::mount(&self.dev, &self.mountpoint, fs, &ro_opts);
                        Err(rw_err).with_context(|| {
                            format!("remount {} ({}) writable as {fs} after {err:#}", self.part, self.mountpoint.display())
                        })
                    }
                }
            }
        }
    }
}

/// Active USB OTG mount state at `root` (e.g. `/mnt/usb`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbMount {
    pub root: PathBuf,
    pub parts: Vec<MountedPart>,
    pub skipped: Vec<String>,
    /// True when `root` holds a tmpfs container with subdirectories
    /// `root/<part>` for 2+ mounted partitions.
    pub container_tmpfs: bool,
}

impl UsbMount {
    /// Find the mounted partition covering `path` (longest matching mountpoint
    /// prefix, component-wise). Returns `None` for the multi-partition tmpfs
    /// container directory itself or paths outside `root`.
    pub fn part_for_path(&self, path: &Path) -> Option<&MountedPart> {
        self.parts
            .iter()
            .filter(|p| path.starts_with(&p.mountpoint))
            .max_by_key(|p| p.mountpoint.components().count())
    }

    /// Every mounted partition root to scan for `<mp>/Skyward/backups`.
    pub fn backup_roots(&self) -> Vec<PathBuf> {
        self.parts.iter().map(|p| p.mountpoint.clone()).collect()
    }

    /// Pick the best writable mounted partition for storing a new backup:
    /// skips inherently read-only filesystems (`erofs`/`iso9660`/`squashfs`)
    /// and prefers the partition with the most available space (falling back
    /// to partition size in bytes if `statvfs` is unavailable).
    pub fn preferred_writable_part(&self) -> Option<&MountedPart> {
        self.parts
            .iter()
            .filter(|p| !p.fs.is_read_only_fs())
            .max_by_key(|p| {
                let avail = mount::space(&p.mountpoint).ok().map_or(p.bytes, |s| s.available);
                (avail, p.bytes)
            })
    }

    /// Toggle the partition covering `path` writable or read-only.
    pub fn set_writable(&self, path: &Path, writable: bool) -> Result<()> {
        let part = self
            .part_for_path(path)
            .with_context(|| format!("{} is not on a mounted USB partition", path.display()))?;
        part.set_writable(writable)
    }

    /// Aggregate total/free/available space across all mounted partitions.
    pub fn total_space(&self) -> Result<mount::Space> {
        let mut total = 0u64;
        let mut free = 0u64;
        let mut available = 0u64;
        let mut any = false;
        let mut last_err = None;
        for part in &self.parts {
            match mount::space(&part.mountpoint) {
                Ok(s) => {
                    total = total.saturating_add(s.total);
                    free = free.saturating_add(s.free);
                    available = available.saturating_add(s.available);
                    any = true;
                }
                Err(e) => last_err = Some(e),
            }
        }
        if any {
            Ok(mount::Space { total, free, available })
        } else if let Some(e) = last_err {
            Err(e).context("read USB drive space")
        } else {
            bail!("no mounted USB partitions")
        }
    }

    /// Cleanly unmount every mounted USB partition (letting any `ntfs-3g` FUSE
    /// daemons exit cleanly) and tear down the container tmpfs if used.
    pub fn unmount(self) -> Vec<(PathBuf, anyhow::Error)> {
        unsafe { libc::sync() };
        let mut errors = Vec::new();
        for part in self.parts.iter().rev() {
            if let Err(e) = unmount_with_retry(&part.mountpoint, 10) {
                errors.push((part.mountpoint.clone(), e));
            }
        }
        if self.container_tmpfs
            && let Err(e) = unmount_with_retry(&self.root, 10)
        {
            errors.push((self.root.clone(), e));
        }
        errors
    }
}

/// A USB drive as the kernel lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Drive {
    /// The disk's name, such as `sdg`.
    pub disk: String,
    /// Whole-disk size in bytes.
    pub bytes: u64,
    /// Its partitions by name (natural-sorted), each with its size in bytes.
    pub parts: Vec<(String, u64)>,
}

impl Drive {
    /// Whether ueventd has made the nodes of the disk and its partitions,
    /// which come a moment after the kernel lists them.
    pub fn ready(&self) -> bool {
        std::iter::once(&self.disk)
            .chain(self.parts.iter().map(|(name, _)| name))
            .all(|name| Path::new(DEV_BLOCK).join(name).exists())
    }

    /// Partitions of this drive to try mounting, or the whole disk for a
    /// superfloppy drive formatted without a partition table.
    pub fn candidates(&self) -> Vec<(String, u64)> {
        if self.parts.is_empty() {
            return vec![(self.disk.clone(), self.bytes)];
        }
        self.parts.clone()
    }
}

/// Natural ordering for block device and partition names so `sdg2` comes
/// before `sdg10` and `nvme0n1p2` before `nvme0n1p10`.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let mut ab = a.as_bytes();
    let mut bb = b.as_bytes();
    while !ab.is_empty() && !bb.is_empty() {
        if ab[0].is_ascii_digit() && bb[0].is_ascii_digit() {
            let an = ab.iter().take_while(|c| c.is_ascii_digit()).count();
            let bn = bb.iter().take_while(|c| c.is_ascii_digit()).count();
            let a_num = &ab[..an];
            let b_num = &bb[..bn];
            let a_trim = &a_num[a_num.iter().position(|&c| c != b'0').unwrap_or(an)..];
            let b_trim = &b_num[b_num.iter().position(|&c| c != b'0').unwrap_or(bn)..];
            match a_trim.len().cmp(&b_trim.len()).then_with(|| a_trim.cmp(b_trim)) {
                Ordering::Equal => {
                    if an != bn {
                        return an.cmp(&bn);
                    }
                }
                ord => return ord,
            }
            ab = &ab[an..];
            bb = &bb[bn..];
        } else {
            match ab[0].cmp(&bb[0]) {
                Ordering::Equal => {
                    ab = &ab[1..];
                    bb = &bb[1..];
                }
                ord => return ord,
            }
        }
    }
    ab.len().cmp(&bb.len())
}

/// The USB drives plugged in that hold anything, by the names of their
/// disks. A drive pulled out while it is looked at is left out.
pub fn drives() -> Result<Vec<Drive>> {
    drives_in(Path::new(SYS_BLOCK))
}

fn drives_in(listed: &Path) -> Result<Vec<Drive>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(listed).with_context(|| format!("read {}", listed.display()))? {
        let link = entry.with_context(|| format!("read {}", listed.display()))?.path();
        let Some(device) = present(fs::canonicalize(&link)).with_context(|| format!("follow {}", link.display()))? else { continue };
        if !on_usb(&device) {
            continue;
        }
        // A card reader with no card in it is a disk of no size.
        let Some(disk_sectors) = sectors(&device)? else { continue };
        if disk_sectors == 0 {
            continue;
        }
        let Some(inside) = present(fs::read_dir(&device)).with_context(|| format!("read {}", device.display()))? else { continue };
        let mut parts = Vec::new();
        for entry in inside {
            let dir = entry.with_context(|| format!("read {}", device.display()))?.path();
            if !dir.join("partition").is_file() {
                continue;
            }
            let Some(part_sectors) = sectors(&dir)? else { continue };
            if part_sectors < MIN_PART_SECTORS {
                continue;
            }
            parts.push((name(&dir)?, part_sectors.saturating_mul(512)));
        }
        parts.sort_by(|a, b| natural_cmp(&a.0, &b.0));
        found.push(Drive { disk: name(&link)?, bytes: disk_sectors.saturating_mul(512), parts });
    }
    found.sort_by(|a, b| natural_cmp(&a.disk, &b.disk));
    Ok(found)
}

/// Whether a disk's device hangs from a USB bus, `usb1` and the like, as a
/// drive plugged into the port does; the phone's own storage hangs from
/// its UFS controller.
fn on_usb(device: &Path) -> bool {
    device.components().any(|part| match part {
        Component::Normal(name) => name
            .to_str()
            .and_then(|n| n.strip_prefix("usb"))
            .is_some_and(|bus| !bus.is_empty() && bus.bytes().all(|b| b.is_ascii_digit())),
        _ => false,
    })
}

/// The size the kernel gives a disk or partition at `dir`, in 512-byte
/// sectors; none once it is gone.
fn sectors(dir: &Path) -> Result<Option<u64>> {
    let path = dir.join("size");
    let Some(text) = present(fs::read_to_string(&path)).with_context(|| format!("read {}", path.display()))? else { return Ok(None) };
    let sectors = text.trim().parse().with_context(|| format!("{} holds {text:?}", path.display()))?;
    Ok(Some(sectors))
}

fn name(path: &Path) -> Result<String> {
    Ok(path.file_name().with_context(|| format!("{} has no name", path.display()))?.to_string_lossy().into_owned())
}

/// What `r` holds, or nothing for what was gone when it was looked at.
fn present<T>(r: std::io::Result<T>) -> std::io::Result<Option<T>> {
    match r {
        Ok(v) => Ok(Some(v)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Candidate {
    disk: String,
    part: String,
    dev: PathBuf,
    bytes: u64,
}

fn collect_candidates(drives: &[Drive]) -> Vec<Candidate> {
    let mut out = Vec::new();
    for drive in drives {
        for (part, bytes) in drive.candidates() {
            let dev = Path::new(DEV_BLOCK).join(&part);
            out.push(Candidate { disk: drive.disk.clone(), part, dev, bytes });
        }
    }
    out
}

/// Mount every readable partition across all ready USB `drives` at `at`
/// (e.g. `/mnt/usb`):
/// - If exactly one partition is mountable, mounts it directly at `at`.
/// - If two or more partitions are mountable, mounts a small read-only `tmpfs`
///   container at `at` with each partition at `at/<part>`.
pub fn mount_all(drives: &[Drive], at: &Path) -> Result<UsbMount> {
    let candidates = collect_candidates(drives);
    if candidates.is_empty() {
        bail!("no USB storage partitions found");
    }
    cleanup_stale_mounts(at);
    fs::create_dir_all(at).with_context(|| format!("create {}", at.display()))?;

    if candidates.len() == 1 {
        let cand = &candidates[0];
        let part = mount_one(cand, at).map_err(|diag| anyhow::anyhow!("{} holds no readable filesystem: {diag}", cand.disk))?;
        return Ok(UsbMount { root: at.to_path_buf(), parts: vec![part], skipped: Vec::new(), container_tmpfs: false });
    }

    let tmpfs_opts: Vec<String> = ["rw", "nosuid", "nodev", "noexec", "size=4M", "mode=0755"].map(String::from).into();
    mount::mount(Path::new("tmpfs"), at, "tmpfs", &tmpfs_opts)
        .with_context(|| format!("mount container tmpfs on {}", at.display()))?;

    let mut mounted: Vec<(Candidate, MountedPart)> = Vec::new();
    let mut skipped = Vec::new();
    for cand in &candidates {
        let sub = at.join(&cand.part);
        if let Err(e) = fs::create_dir(&sub) {
            skipped.push(format!("{}: create {}: {e}", cand.part, sub.display()));
            continue;
        }
        match mount_one(cand, &sub) {
            Ok(part) => mounted.push((cand.clone(), part)),
            Err(diag) => {
                let _ = fs::remove_dir(&sub);
                skipped.push(diag);
            }
        }
    }

    if mounted.is_empty() {
        let _ = unmount_with_retry(at, 10);
        bail!("USB drive holds no readable filesystem: {}", skipped.join("; "));
    }

    // If only one of multiple partitions was actually mountable (e.g. GPT drive
    // with a 16 MiB Microsoft Reserved Partition + one NTFS data partition),
    // promote it directly onto `at` for clean single-drive UX.
    if mounted.len() == 1 {
        let (only_cand, only_part) = mounted.pop().expect("len == 1");
        if unmount_with_retry(&only_part.mountpoint, 20).is_ok() && unmount_with_retry(at, 10).is_ok() {
            match mount_one(&only_cand, at) {
                Ok(direct) => {
                    return Ok(UsbMount { root: at.to_path_buf(), parts: vec![direct], skipped, container_tmpfs: false });
                }
                Err(diag) => {
                    bail!("{} holds no readable filesystem: {diag}", only_cand.disk);
                }
            }
        }
        // Fallback: if teardown failed for any reason, keep the working sub-mount.
        let _ = mount::remount_writable(at, false);
        return Ok(UsbMount { root: at.to_path_buf(), parts: vec![only_part], skipped, container_tmpfs: true });
    }

    let _ = mount::remount_writable(at, false);
    Ok(UsbMount {
        root: at.to_path_buf(),
        parts: mounted.into_iter().map(|(_, p)| p).collect(),
        skipped,
        container_tmpfs: true,
    })
}

/// Best-effort teardown of any mounts left over at or below `at` from a
/// previous crash/restart before mounting fresh.
fn cleanup_stale_mounts(at: &Path) {
    let Ok(ids) = mount::mount_ids() else { return };
    let mut stale: Vec<PathBuf> = ids
        .into_iter()
        .map(|(_, p)| p)
        .filter(|p| p == at || p.starts_with(at))
        .collect();
    stale.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    stale.dedup();
    for p in stale {
        let _ = unmount_with_retry(&p, 5);
    }
}

fn kernel_ro_options(own: &str) -> Vec<String> {
    let mut opts: Vec<String> = ["ro", "nosuid", "nodev", "noexec"].map(String::from).into();
    for word in own.split(',').filter(|w| !w.is_empty()) {
        opts.push(word.to_string());
    }
    opts
}

fn kernel_rw_options(ro_options: &str) -> Vec<String> {
    let mut opts: Vec<String> = ["rw", "nosuid", "nodev", "noexec"].map(String::from).into();
    for word in ro_options.split(',').filter(|w| !w.is_empty()) {
        if !matches!(word, "ro" | "rw" | "noload" | "norecovery" | "disable_roll_forward") {
            opts.push(word.to_string());
        }
    }
    opts
}

fn parse_proc_filesystems(text: &str) -> HashSet<String> {
    text.lines()
        .filter_map(|line| line.split_whitespace().last())
        .map(str::to_string)
        .collect()
}

fn kernel_filesystems() -> Option<HashSet<String>> {
    fs::read_to_string("/proc/filesystems").ok().map(|s| parse_proc_filesystems(&s))
}

fn find_ntfs3g() -> Option<PathBuf> {
    NTFS3G_PATHS.iter().map(PathBuf::from).find(|p| p.is_file())
}

fn raw_os_errno(err: &anyhow::Error) -> Option<i32> {
    err.chain()
        .find_map(|cause| cause.downcast_ref::<std::io::Error>())
        .and_then(std::io::Error::raw_os_error)
}

fn is_remount_fallback_errno(err: &anyhow::Error) -> bool {
    matches!(raw_os_errno(err), Some(libc::EINVAL | libc::EROFS | libc::EACCES))
}

fn is_ntfs3g_busy_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("already exclusively opened") || lower.contains("device or resource busy") || lower.contains("busy")
}

fn run_ntfs3g(bin: &Path, dev: &Path, at: &Path, opts: &str) -> Result<()> {
    let out = Command::new(bin)
        .args(["-o", opts])
        .arg(dev)
        .arg(at)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("run {} -o {opts} {} {}", bin.display(), dev.display(), at.display()))?;
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let detail = match (stderr.is_empty(), stdout.is_empty()) {
        (false, _) => stderr,
        (true, false) => stdout,
        (true, true) => format!("exited with {}", out.status),
    };
    bail!("{detail}")
}

fn mount_ntfs3g_with_retry(bin: &Path, dev: &Path, at: &Path, option_sets: &[&str]) -> Result<()> {
    let mut last_err = None;
    for attempt in 0..10 {
        let mut saw_busy = false;
        for &opts in option_sets {
            match run_ntfs3g(bin, dev, at, opts) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    let msg = format!("{e:#}");
                    if is_ntfs3g_busy_error(&msg) {
                        saw_busy = true;
                        last_err = Some(e);
                        break;
                    }
                    last_err = Some(e);
                }
            }
        }
        if !saw_busy || attempt + 1 == 10 {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("ntfs-3g failed")))
}

fn unmount_with_retry(target: &Path, max_attempts: usize) -> Result<()> {
    for attempt in 0..max_attempts {
        match mount::umount(target) {
            Ok(()) => return Ok(()),
            Err(e) => match raw_os_errno(&e) {
                Some(libc::EINVAL | libc::ENOENT) => return Ok(()),
                Some(libc::EBUSY) if attempt + 1 < max_attempts => {
                    thread::sleep(Duration::from_millis(100));
                }
                _ => break,
            },
        }
    }
    match mount::umount_detach(target) {
        Ok(()) => Ok(()),
        Err(e) if matches!(raw_os_errno(&e), Some(libc::EINVAL | libc::ENOENT)) => Ok(()),
        Err(e) => Err(e),
    }
}

/// Mount a single candidate partition at `at`. On failure returns a concise
/// human-readable diagnostic string naming the partition and sniffed format.
fn mount_one(cand: &Candidate, at: &Path) -> Result<MountedPart, String> {
    let sniffed = sniff_filesystem(&cand.dev);
    if let Some(s) = sniffed
        && let Some(reason) = s.unsupported_reason()
    {
        return Err(format!("{} ({}): {reason}", cand.part, s.label()));
    }

    let preferred: &[MountFormat] = sniffed.map_or(&[], preferred_formats);
    let supported_kernel = kernel_filesystems();
    let order = format_order(sniffed);

    let mut primary_errors = Vec::new();
    let mut fallback_errors = Vec::new();

    for fmt in order {
        let is_primary = preferred.contains(&fmt);
        if let Some(kernel_fs) = fmt.kernel_name() {
            if !is_primary
                && let Some(ref supported) = supported_kernel
                && !supported.contains(kernel_fs)
            {
                continue;
            }
            let mut last_opt_err = None;
            for &own in fmt.ro_options() {
                let options = kernel_ro_options(own);
                match mount::mount(&cand.dev, at, kernel_fs, &options) {
                    Ok(()) => {
                        return Ok(MountedPart {
                            disk: cand.disk.clone(),
                            part: cand.part.clone(),
                            dev: cand.dev.clone(),
                            mountpoint: at.to_path_buf(),
                            fs: MountedFs::Kernel { fs: kernel_fs, ro_options: own.to_string() },
                            bytes: cand.bytes,
                        });
                    }
                    Err(e) => {
                        let errno = raw_os_errno(&e);
                        last_opt_err = Some(format!("{kernel_fs}: {}", e.root_cause()));
                        if matches!(errno, Some(libc::ENODEV | libc::ENOENT | libc::ENXIO)) {
                            break;
                        }
                    }
                }
            }
            if let Some(err) = last_opt_err {
                if is_primary {
                    primary_errors.push(err);
                } else {
                    fallback_errors.push(err);
                }
            }
        } else {
            // Userspace FUSE `ntfs-3g`. Try whenever NTFS was sniffed or when
            // no filesystem header was recognized.
            if !is_primary && sniffed.is_some() {
                continue;
            }
            match find_ntfs3g() {
                Some(bin) => match mount_ntfs3g_with_retry(&bin, &cand.dev, at, fmt.ro_options()) {
                    Ok(()) => {
                        return Ok(MountedPart {
                            disk: cand.disk.clone(),
                            part: cand.part.clone(),
                            dev: cand.dev.clone(),
                            mountpoint: at.to_path_buf(),
                            fs: MountedFs::Ntfs3g { bin },
                            bytes: cand.bytes,
                        });
                    }
                    Err(e) => {
                        let err = format!("ntfs-3g: {e:#}");
                        if is_primary {
                            primary_errors.push(err);
                        } else {
                            fallback_errors.push(err);
                        }
                    }
                },
                None => {
                    if is_primary {
                        primary_errors.push("ntfs-3g not installed".to_string());
                    }
                }
            }
        }
    }

    let details = if !primary_errors.is_empty() {
        primary_errors.join("; ")
    } else if !fallback_errors.is_empty() {
        fallback_errors.join("; ")
    } else {
        "no matching filesystem driver".to_string()
    };
    match sniffed {
        Some(s) => Err(format!("{} ({}): {details}", cand.part, s.label())),
        None => Err(format!("{}: {details}", cand.part)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    /// A disk at `path` under `root`'s devices, with `sectors` and these
    /// partitions, each with its sectors, listed in `root`'s block folder
    /// as the kernel lists its disks.
    fn disk(root: &Path, path: &str, sectors: u64, parts: &[(&str, u64)]) {
        let dir = root.join("devices").join(path);
        fs::create_dir_all(dir.join("queue")).unwrap();
        fs::write(dir.join("size"), format!("{sectors}\n")).unwrap();
        for (k, (part, sectors)) in parts.iter().enumerate() {
            fs::create_dir_all(dir.join(part)).unwrap();
            fs::write(dir.join(part).join("partition"), format!("{}\n", k + 1)).unwrap();
            fs::write(dir.join(part).join("size"), format!("{sectors}\n")).unwrap();
        }
        let name = dir.file_name().unwrap().to_owned();
        fs::create_dir_all(root.join("block")).unwrap();
        symlink(&dir, root.join("block").join(name)).unwrap();
    }

    #[test]
    fn only_disks_on_a_usb_bus_that_hold_something_are_drives() {
        let root = std::env::temp_dir().join(format!("skyward-usb-basic-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        disk(&root, "platform/soc/1d84000.ufshc/host0/target0:0:0/0:0:0:0/block/sda", 61_440_000, &[("sda1", 8), ("sda2", 2_048)]);
        disk(&root, "virtual/block/loop0", 2_048, &[]);
        let usb = "platform/soc/a600000.ssusb/a600000.dwc3/xhci-hcd.0.auto/usb1";
        disk(&root, &format!("{usb}/1-1/1-1:1.0/host1/target1:0:0/1:0:0:0/block/sdg"), 60_437_492, &[("sdg2", 60_000_000), ("sdg1", 409_600)]);
        disk(&root, &format!("{usb}/1-2/1-2:1.0/host2/target2:0:0/2:0:0:0/block/sdh"), 0, &[]);
        let found = drives_in(&root.join("block")).unwrap();
        let sdg = Drive {
            disk: "sdg".into(),
            bytes: 60_437_492 * 512,
            parts: vec![("sdg1".into(), 409_600 * 512), ("sdg2".into(), 60_000_000 * 512)],
        };
        assert_eq!(found, [sdg], "the phone's storage, a loop device and an empty card reader are left out");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn mbr_extended_containers_are_filtered_and_partitions_are_naturally_sorted() {
        let root = std::env::temp_dir().join(format!("skyward-usb-mbr-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let usb = "platform/soc/a600000.ssusb/a600000.dwc3/xhci-hcd.0.auto/usb1";
        disk(
            &root,
            &format!("{usb}/1-1/1-1:1.0/host1/target1:0:0/1:0:0:0/block/sdg"),
            100_000_000,
            &[
                ("sdg10", 5_000_000),
                ("sdg2", 2), // MBR extended container (1024 B) -> filtered
                ("sdg3", 0), // 0-sector partition -> filtered
                ("sdg1", 10_000_000),
                ("sdg5", 20_000_000),
                ("sdg9", 15_000_000),
            ],
        );
        disk(&root, &format!("{usb}/1-2/1-2:1.0/host2/target2:0:0/2:0:0:0/block/sdh"), 8_000_000, &[]);
        let found = drives_in(&root.join("block")).unwrap();
        assert_eq!(found.len(), 2);
        let part_names: Vec<&str> = found[0].parts.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(part_names, ["sdg1", "sdg5", "sdg9", "sdg10"], "MBR extended container filtered and natural-sorted");
        assert_eq!(found[1].candidates(), [("sdh".into(), 8_000_000 * 512)], "whole disk for superfloppy");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn natural_cmp_orders_numeric_suffixes_cleanly() {
        let mut names = ["sdg10", "sdg2", "sdg1", "sdg20", "sdg3", "sdh1", "sdg11"];
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(names, ["sdg1", "sdg2", "sdg3", "sdg10", "sdg11", "sdg20", "sdh1"]);
    }

    #[test]
    fn sniff_detects_ntfs_exfat_fat_and_bitlocker() {
        let mut buf = vec![0u8; SNIFF_LEN];

        // NTFS
        buf.fill(0);
        buf[3..11].copy_from_slice(b"NTFS    ");
        buf[510] = 0x55;
        buf[511] = 0xAA;
        assert_eq!(sniff_bytes(&buf), Some(SniffedFs::Ntfs));

        // exFAT
        buf.fill(0);
        buf[3..11].copy_from_slice(b"EXFAT   ");
        buf[510] = 0x55;
        buf[511] = 0xAA;
        assert_eq!(sniff_bytes(&buf), Some(SniffedFs::Exfat));

        // BitLocker (must not be misdetected as FAT/NTFS)
        buf.fill(0);
        buf[3..11].copy_from_slice(b"-FVE-FS-");
        buf[510] = 0x55;
        buf[511] = 0xAA;
        assert_eq!(sniff_bytes(&buf), Some(SniffedFs::BitLocker));
        assert!(SniffedFs::BitLocker.unsupported_reason().is_some());

        // FAT32 with valid BPB
        buf.fill(0);
        buf[11..13].copy_from_slice(&512u16.to_le_bytes());
        buf[13] = 8;
        buf[14..16].copy_from_slice(&32u16.to_le_bytes());
        buf[16] = 2;
        buf[32..36].copy_from_slice(&2_097_152u32.to_le_bytes());
        buf[36..40].copy_from_slice(&2048u32.to_le_bytes());
        buf[82..90].copy_from_slice(b"FAT32   ");
        buf[510] = 0x55;
        buf[511] = 0xAA;
        assert_eq!(sniff_bytes(&buf), Some(SniffedFs::Fat32));

        // FAT16 by cluster count without FS label
        buf.fill(0);
        buf[11..13].copy_from_slice(&512u16.to_le_bytes());
        buf[13] = 4;
        buf[14..16].copy_from_slice(&1u16.to_le_bytes());
        buf[16] = 2;
        buf[17..19].copy_from_slice(&512u16.to_le_bytes());
        buf[22..24].copy_from_slice(&64u16.to_le_bytes());
        buf[32..36].copy_from_slice(&65_536u32.to_le_bytes());
        buf[510] = 0x55;
        buf[511] = 0xAA;
        assert_eq!(sniff_bytes(&buf), Some(SniffedFs::Fat16));

        // Plain MBR with 0x55AA must NOT false-positive as FAT
        buf.fill(0);
        buf[510] = 0x55;
        buf[511] = 0xAA;
        assert_eq!(sniff_bytes(&buf), None);
    }

    #[test]
    fn sniff_detects_linux_optical_and_non_mountable_filesystems() {
        let mut buf = vec![0u8; SNIFF_LEN];

        // ext4 (magic + extents feature)
        buf.fill(0);
        buf[1024 + 56..1024 + 58].copy_from_slice(&0xEF53u16.to_le_bytes());
        buf[1024 + 96..1024 + 100].copy_from_slice(&0x0040u32.to_le_bytes());
        assert_eq!(sniff_bytes(&buf), Some(SniffedFs::Ext4));

        // ext3 (magic + journal only)
        buf.fill(0);
        buf[1024 + 56..1024 + 58].copy_from_slice(&0xEF53u16.to_le_bytes());
        buf[1024 + 92..1024 + 96].copy_from_slice(&0x0004u32.to_le_bytes());
        assert_eq!(sniff_bytes(&buf), Some(SniffedFs::Ext3));

        // ext2 (magic, no journal/ext4 features)
        buf.fill(0);
        buf[1024 + 56..1024 + 58].copy_from_slice(&0xEF53u16.to_le_bytes());
        assert_eq!(sniff_bytes(&buf), Some(SniffedFs::Ext2));

        // f2fs at 1024 and backup at 4096 / 5120
        for off in [1024usize, 4096, 5120] {
            buf.fill(0);
            buf[off..off + 4].copy_from_slice(&0xF2F5_2010u32.to_le_bytes());
            assert_eq!(sniff_bytes(&buf), Some(SniffedFs::F2fs), "f2fs at {off}");
        }

        // erofs
        buf.fill(0);
        buf[1024..1028].copy_from_slice(&0xE0F5_E1E2u32.to_le_bytes());
        assert_eq!(sniff_bytes(&buf), Some(SniffedFs::Erofs));

        // btrfs at 65536 + 64
        buf.fill(0);
        buf[65536 + 64..65536 + 72].copy_from_slice(b"_BHRfS_M");
        assert_eq!(sniff_bytes(&buf), Some(SniffedFs::Btrfs));

        // xfs
        buf.fill(0);
        buf[0..4].copy_from_slice(b"XFSB");
        assert_eq!(sniff_bytes(&buf), Some(SniffedFs::Xfs));

        // squashfs
        buf.fill(0);
        buf[0..4].copy_from_slice(b"hsqs");
        assert_eq!(sniff_bytes(&buf), Some(SniffedFs::Squashfs));

        // iso9660 & udf
        buf.fill(0);
        buf[32769..32774].copy_from_slice(b"CD001");
        assert_eq!(sniff_bytes(&buf), Some(SniffedFs::Iso9660));
        buf.fill(0);
        buf[32769..32774].copy_from_slice(b"BEA01");
        assert_eq!(sniff_bytes(&buf), Some(SniffedFs::Udf));

        // hfsplus
        buf.fill(0);
        buf[1024..1026].copy_from_slice(b"H+");
        assert_eq!(sniff_bytes(&buf), Some(SniffedFs::Hfsplus));

        // LUKS, LVM2, Linux swap
        buf.fill(0);
        buf[0..6].copy_from_slice(b"LUKS\xba\xbe");
        assert_eq!(sniff_bytes(&buf), Some(SniffedFs::Luks));

        buf.fill(0);
        buf[512..520].copy_from_slice(b"LABELONE");
        assert_eq!(sniff_bytes(&buf), Some(SniffedFs::Lvm2));

        buf.fill(0);
        buf[4086..4096].copy_from_slice(b"SWAPSPACE2");
        assert_eq!(sniff_bytes(&buf), Some(SniffedFs::Swap));
    }

    #[test]
    fn sniff_filesystem_reads_file_and_is_non_fatal_when_missing() {
        let path = std::env::temp_dir().join(format!("skyward-sniff-{}.img", std::process::id()));
        let mut buf = vec![0u8; 68 * 1024];
        buf[65536 + 64..65536 + 72].copy_from_slice(b"_BHRfS_M");
        fs::write(&path, &buf).unwrap();
        assert_eq!(sniff_filesystem(&path), Some(SniffedFs::Btrfs));
        fs::remove_file(&path).unwrap();
        assert_eq!(sniff_filesystem(&path), None);
    }

    #[test]
    fn format_order_prioritizes_sniffed_fs_and_skips_unmountable_volumes() {
        let ntfs = format_order(Some(SniffedFs::Ntfs));
        assert_eq!(&ntfs[..3], &[MountFormat::Ntfs3, MountFormat::NtfsLegacy, MountFormat::Ntfs3g]);
        assert_eq!(ntfs.len(), MountFormat::ALL.len());

        let fat = format_order(Some(SniffedFs::Fat32));
        assert_eq!(&fat[..2], &[MountFormat::Vfat, MountFormat::Msdos]);

        let ext4 = format_order(Some(SniffedFs::Ext4));
        assert_eq!(ext4[0], MountFormat::Ext4);
        assert_eq!(MountFormat::Ext4.ro_options(), &["", "noload"]);
        assert_eq!(MountFormat::F2fs.ro_options(), &["", "norecovery", "disable_roll_forward"]);
        assert_eq!(MountFormat::Ntfs3.ro_options(), &["iocharset=utf8", "iocharset=utf8,force", ""]);

        assert!(format_order(Some(SniffedFs::BitLocker)).is_empty());
        assert!(format_order(Some(SniffedFs::Luks)).is_empty());
        assert!(format_order(Some(SniffedFs::Lvm2)).is_empty());
        assert!(format_order(Some(SniffedFs::Swap)).is_empty());
        assert_eq!(format_order(None), MountFormat::ALL);
    }

    #[test]
    fn kernel_rw_options_strips_ro_and_recovery_disabling_flags() {
        assert_eq!(kernel_rw_options("noload"), ["rw", "nosuid", "nodev", "noexec"]);
        assert_eq!(kernel_rw_options("norecovery"), ["rw", "nosuid", "nodev", "noexec"]);
        assert_eq!(kernel_rw_options("disable_roll_forward"), ["rw", "nosuid", "nodev", "noexec"]);
        assert_eq!(kernel_rw_options("iocharset=utf8,force"), ["rw", "nosuid", "nodev", "noexec", "iocharset=utf8", "force"]);
    }

    #[test]
    fn usb_mount_matches_longest_mountpoint_component_and_picks_writable_part() {
        let p1 = MountedPart {
            disk: "sdg".into(),
            part: "sdg1".into(),
            dev: PathBuf::from("/dev/block/sdg1"),
            mountpoint: PathBuf::from("/mnt/usb/sdg1"),
            fs: MountedFs::Kernel { fs: "erofs", ro_options: String::new() },
            bytes: 100_000_000_000,
        };
        let p2 = MountedPart {
            disk: "sdg".into(),
            part: "sdg10".into(),
            dev: PathBuf::from("/dev/block/sdg10"),
            mountpoint: PathBuf::from("/mnt/usb/sdg10"),
            fs: MountedFs::Ntfs3g { bin: PathBuf::from("/system/bin/ntfs-3g") },
            bytes: 64_000_000_000,
        };
        let p3 = MountedPart {
            disk: "sdh".into(),
            part: "sdh1".into(),
            dev: PathBuf::from("/dev/block/sdh1"),
            mountpoint: PathBuf::from("/mnt/usb/sdh1"),
            fs: MountedFs::Kernel { fs: "exfat", ro_options: "iocharset=utf8".into() },
            bytes: 32_000_000_000,
        };
        let m = UsbMount {
            root: PathBuf::from("/mnt/usb"),
            parts: vec![p1, p2.clone(), p3],
            skipped: Vec::new(),
            container_tmpfs: true,
        };
        assert_eq!(m.part_for_path(Path::new("/mnt/usb")), None, "container tmpfs is not a partition");
        assert_eq!(m.part_for_path(Path::new("/mnt/usb/sdg10/ROMs/a.zip")).map(|p| p.part.as_str()), Some("sdg10"));
        assert_eq!(m.part_for_path(Path::new("/mnt/usb/sdg1/foo")).map(|p| p.part.as_str()), Some("sdg1"));
        assert_eq!(m.preferred_writable_part(), Some(&p2), "skips erofs and picks largest writable partition");
    }

    #[test]
    fn parse_proc_filesystems_extracts_names() {
        let sample = "nodev\tsysfs\nnodev\ttmpfs\n\text4\n\tvfat\n\texfat\n\tfuseblk\n";
        let set = parse_proc_filesystems(sample);
        assert!(set.contains("ext4"));
        assert!(set.contains("vfat"));
        assert!(set.contains("exfat"));
        assert!(set.contains("fuseblk"));
        assert!(!set.contains("ntfs3"));
    }
}
