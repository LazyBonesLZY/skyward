//! Pure-Rust Linux 6.6 KernelSU (`kernelsu.ko` + `ksuinit`) `boot` / `init_boot`
//! ramdisk detector, in-process LZ4-legacy patcher, AVB v1.0 hash-footer
//! builder, and 4 MiB page-aligned partition flasher.

use abootimg_oxide::{binrw::io::Cursor as BinCursor, Header};
use anyhow::{bail, ensure, Context, Result};
use flate2::read::MultiGzDecoder;
use sha2::{Digest, Sha256};
use skyward_block::{AlignedBuf, IO_BUF_LEN};
use skyward_bootimg::{lz4_legacy, BootImage, Entry, Ramdisk};
use skyward_vab::Slot;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const AVB_BLOCK: usize = 4096;
const AVB_FOOTER_MAGIC: &[u8] = b"AVBf";
const AVB_FOOTER_LEN: usize = 64;
const AVB_HEADER_LEN: usize = 256;
const AVB_TAG_HASH: u64 = 2;
const AVB_RELEASE: &[u8] = b"skyward-pack";

const S_IFMT: u32 = 0o170000;
const S_IFREG: u32 = 0o100000;

const KSU_KO_NAME: &str = "kernelsu.ko";
const LEGACY_KSU_RC_NAME: &str = "init.ksu.rc";
const MAX_RAMDISK_BYTES: usize = 512 << 20;
const MAX_INSPECT_RAMDISK_BYTES: u32 = 256 << 20;

/// Built-in Linux 6.6 KernelSU LKM `.ko` bundled inside the recovery ramdisk.
pub const BUILTIN_LKM_PATH: &str = "/skyward/lkm/kernelsu.ko";
/// Built-in Linux 6.6 KernelSU PID-1 wrapper (`ksuinit`) bundled inside the recovery ramdisk.
pub const BUILTIN_KSUINIT_PATH: &str = "/skyward/lkm/ksuinit";

/// Standard locations searched when looking for a KernelSU LKM `.ko`.
pub const SEARCH_DIRS: [&str; 4] = [
    "/skyward/lkm",
    "/data/adb/ksu",
    "/sdcard/Download",
    "/tmp",
];

/// Live KernelSU installation status of a slot's boot partition (`boot_a` / `boot_b`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlotKsuStatus {
    pub partition: String,
    pub installed: bool,
}

/// Outcome of [`ensure_builtin_ksu_on_slot`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EnsureKsuOutcome {
    AlreadyInstalled { partition: String },
    Patched { partition: String, lkm: String },
}

/// Whether both built-in 6.6 `kernelsu.ko` and `ksuinit` are present in the recovery ramdisk.
pub fn builtin_lkm_ready() -> bool {
    Path::new(BUILTIN_LKM_PATH).is_file() && Path::new(BUILTIN_KSUINIT_PATH).is_file()
}

/// Locate the built-in 6.6 `kernelsu.ko` first, or fall back to standard device locations.
pub fn find_default_lkm() -> Option<PathBuf> {
    for candidate in [
        BUILTIN_LKM_PATH,
        "/data/adb/ksu/kernelsu.ko",
        "/tmp/kernelsu.ko",
    ] {
        let p = Path::new(candidate);
        if p.is_file() {
            return Some(p.to_path_buf());
        }
    }
    for dir in SEARCH_DIRS {
        let Ok(entries) = fs::read_dir(dir) else { continue };
        let mut found: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.is_file()
                    && p.file_name().and_then(|n| n.to_str()).is_some_and(|name| {
                        let lower = name.to_ascii_lowercase();
                        lower.ends_with(".ko")
                            && (lower.contains("kernelsu") || lower.contains("ksu"))
                    })
            })
            .collect();
        found.sort();
        if let Some(first) = found.into_iter().next() {
            return Some(first);
        }
    }
    None
}

/// Locate the built-in `ksuinit` PID-1 loader first, or fall back to `/data/adb/ksu/bin/ksuinit`.
pub fn find_default_ksuinit() -> Option<PathBuf> {
    for candidate in [
        BUILTIN_KSUINIT_PATH,
        "/data/adb/ksu/bin/ksuinit",
        "/tmp/ksuinit",
    ] {
        let p = Path::new(candidate);
        if p.is_file() {
            return Some(p.to_path_buf());
        }
    }
    None
}

fn norm_name(mut name: &str) -> &str {
    while let Some(rest) = name.strip_prefix("./") {
        name = rest;
    }
    name
}

fn bytes_contain(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

fn is_ksuinit_entry(entry: &Entry) -> bool {
    (entry.mode & S_IFMT) == S_IFREG
        && entry.data.starts_with(b"\x7fELF")
        && (bytes_contain(&entry.data, b"kernelsu.ko") || bytes_contain(&entry.data, b"KernelSU"))
}

/// Whether `rd` already has KernelSU (`ksuinit` at `/init` + `/kernelsu.ko`) installed.
pub fn is_ramdisk_ksu_installed(rd: &Ramdisk) -> bool {
    let has_ko = rd.entries.iter().any(|e| norm_name(&e.name) == KSU_KO_NAME);
    let has_init_real = rd.entries.iter().any(|e| norm_name(&e.name) == "init.real");
    let last_init_is_ksu = rd
        .entries
        .iter()
        .rev()
        .find(|e| norm_name(&e.name) == "init")
        .is_some_and(is_ksuinit_entry);
    has_ko && (has_init_real || last_init_is_ksu)
}

fn decode_boot_ramdisk(compressed: &[u8]) -> Result<Ramdisk> {
    if compressed.is_empty() {
        return Ok(Ramdisk { entries: Vec::new() });
    }
    if compressed.starts_with(b"\x1f\x8b") {
        let mut cpio = Vec::new();
        MultiGzDecoder::new(compressed)
            .take(MAX_RAMDISK_BYTES as u64 + 1)
            .read_to_end(&mut cpio)
            .context("gzip decode boot ramdisk")?;
        ensure!(
            cpio.len() <= MAX_RAMDISK_BYTES,
            "decompressed gzip boot ramdisk exceeds {MAX_RAMDISK_BYTES} bytes"
        );
        return Ramdisk::decode_cpio(&cpio);
    }
    if compressed.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        let mut cpio = Vec::new();
        zstd::stream::read::Decoder::new(compressed)
            .context("init zstd decoder for boot ramdisk")?
            .take(MAX_RAMDISK_BYTES as u64 + 1)
            .read_to_end(&mut cpio)
            .context("zstd decode boot ramdisk")?;
        ensure!(
            cpio.len() <= MAX_RAMDISK_BYTES,
            "decompressed zstd boot ramdisk exceeds {MAX_RAMDISK_BYTES} bytes"
        );
        return Ramdisk::decode_cpio(&cpio);
    }
    if compressed.starts_with(b"070701") {
        ensure!(
            compressed.len() <= MAX_RAMDISK_BYTES,
            "raw cpio boot ramdisk exceeds {MAX_RAMDISK_BYTES} bytes"
        );
        return Ramdisk::decode_cpio(compressed);
    }
    Ramdisk::decode(compressed)
}

/// Strip slot suffix (`_a` / `_b`) to yield the AVB hash-descriptor partition name (`"boot"`).
pub fn partition_base_name(part_name: &str) -> &str {
    part_name
        .strip_suffix("_a")
        .or_else(|| part_name.strip_suffix("_b"))
        .unwrap_or(part_name)
}

/// Inspect a `boot` (or `init_boot`) image file/block device without reading the
/// entire 64–100 MiB partition into memory: reads only the 4 KiB header and the
/// ramdisk section to check whether KernelSU is already installed.
pub fn inspect_partition_file_ksu(part_path: &Path) -> Result<bool> {
    let mut f = File::open(part_path).with_context(|| format!("open {}", part_path.display()))?;
    skyward_block::drop_cache(&f).with_context(|| format!("drop cache for {}", part_path.display()))?;
    let part_len = f.seek(SeekFrom::End(0)).with_context(|| format!("size {}", part_path.display()))?;
    ensure!(part_len >= 64, "{} is too small for an Android boot header", part_path.display());
    f.seek(SeekFrom::Start(0)).with_context(|| format!("rewind {}", part_path.display()))?;
    let mut hdr_buf = [0u8; 4096];
    let n = (part_len as usize).min(hdr_buf.len());
    f.read_exact(&mut hdr_buf[..n]).with_context(|| format!("read header of {}", part_path.display()))?;
    let header = match Header::parse(&mut BinCursor::new(&hdr_buf[..n])).context("parse boot header")? {
        Header::V3(h) => h,
        Header::V0(h) => bail!("unsupported legacy boot header v{}", h.header_version()),
    };
    if header.ramdisk_size == 0 {
        return Ok(false);
    }
    ensure!(
        header.ramdisk_size <= MAX_INSPECT_RAMDISK_BYTES,
        "boot ramdisk size {} in {} exceeds limit",
        header.ramdisk_size,
        part_path.display()
    );
    let kernel_padded = u64::from(header.kernel_size)
        .checked_next_multiple_of(4096)
        .context("boot header kernel size overflow")?;
    let pos = 4096u64.checked_add(kernel_padded).context("boot header ramdisk offset overflow")?;
    let end = pos.checked_add(u64::from(header.ramdisk_size)).context("boot header ramdisk range overflow")?;
    ensure!(
        end <= part_len,
        "boot ramdisk ({pos}..{end}) exceeds {} ({part_len} bytes)",
        part_path.display()
    );
    f.seek(SeekFrom::Start(pos)).with_context(|| format!("seek ramdisk in {}", part_path.display()))?;
    let mut rd_bytes = vec![0u8; header.ramdisk_size as usize];
    f.read_exact(&mut rd_bytes).with_context(|| format!("read ramdisk of {}", part_path.display()))?;
    let rd = decode_boot_ramdisk(&rd_bytes).context("decode boot ramdisk")?;
    Ok(is_ramdisk_ksu_installed(&rd))
}

/// Inspect whether `slot`'s target boot partition (`boot_a` / `boot_b` on Marble)
/// currently has KernelSU installed.
pub fn inspect_slot_ksu(by_name: &Path, slot: Slot) -> Result<SlotKsuStatus> {
    let (partition, part_path) = select_target_partition(by_name, slot)?;
    let installed = inspect_partition_file_ksu(&part_path)?;
    Ok(SlotKsuStatus { partition, installed })
}

/// Patch a `boot` (or `init_boot`) partition byte buffer in memory using the
/// GKI 6.6 `ksuinit` + `kernelsu.ko` method:
/// 1. Preserves stock `init` (whether symlink `init -> /system/bin/init` or
///    regular ELF) at `init.real` (idempotent when `init.real` already exists),
/// 2. Installs `ksuinit` at `init` (`0o755`) and `lkm_ko` at `kernelsu.ko` (`0o644`),
/// 3. Re-encodes the ramdisk in-process in legacy LZ4 framing (`0x184C_2102`)
///    without calling external CLI tools,
/// 4. Rebuilds a valid unsigned AVB v1.0 `AVB0` hash-descriptor vbmeta block and
///    64-byte `AVBf` footer (carrying forward `rollback_index`) whenever the
///    partition ends with `AVBf`.
pub fn patch_boot_bytes(
    raw_partition: &[u8],
    partition_base: &str,
    lkm_ko: &[u8],
    ksuinit: &[u8],
) -> Result<Vec<u8>> {
    ensure!(lkm_ko.starts_with(b"\x7fELF"), "kernelsu.ko is not a valid ELF .ko kernel module");
    ensure!(ksuinit.starts_with(b"\x7fELF"), "ksuinit is not a valid aarch64 ELF binary");

    let part_len = raw_partition.len();
    let has_avb_footer = part_len >= AVB_FOOTER_LEN
        && &raw_partition[part_len - AVB_FOOTER_LEN..part_len - AVB_FOOTER_LEN + 4] == AVB_FOOTER_MAGIC;
    let rollback_index = if has_avb_footer {
        avb_rollback_index(raw_partition)
            .context("partition ends with AVBf footer but has a corrupt or out-of-bounds AVB0 vbmeta block")?
    } else {
        0
    };

    let mut img = BootImage::parse(raw_partition).context("parse boot/init_boot header")?;
    ensure!(!img.ramdisk.is_empty(), "boot image has no ramdisk to patch");
    let mut rd = decode_boot_ramdisk(&img.ramdisk).context("decode boot/init_boot ramdisk")?;

    // Clean up any stale init.ksu.rc from legacy recoveries.
    rd.entries.retain(|e| norm_name(&e.name) != LEGACY_KSU_RC_NAME);

    // Move stock `init` (regular file OR symlink) -> `init.real` on first patch,
    // or preserve existing `init.real` on re-patch.
    if rd.entries.iter().any(|e| norm_name(&e.name) == "init.real") {
        rd.entries.retain(|e| norm_name(&e.name) != "init");
    } else if let Some(idx) = rd.entries.iter().rposition(|e| norm_name(&e.name) == "init") {
        ensure!(
            !is_ksuinit_entry(&rd.entries[idx]),
            "boot ramdisk already has ksuinit at /init without /init.real; refusing to lose stock init"
        );
        rd.entries[idx].name = "init.real".to_string();
        rd.entries.retain(|e| norm_name(&e.name) != "init");
    } else {
        bail!("boot ramdisk has no stock /init to preserve as /init.real");
    }

    rd.add("init", 0o755, ksuinit.to_vec()).context("insert ksuinit as /init")?;
    rd.entries.retain(|e| norm_name(&e.name) != KSU_KO_NAME);
    rd.add(KSU_KO_NAME, 0o644, lkm_ko.to_vec()).context("insert /kernelsu.ko")?;

    let cpio_archive = rd.archive().context("build patched cpio archive")?;
    img.ramdisk = lz4_legacy(&cpio_archive);
    let out = img.to_bytes().context("serialize patched boot image")?;

    if has_avb_footer {
        let salt = Sha256::digest(&out);
        avb_footed(&out, partition_base, part_len, &salt, rollback_index)
    } else {
        ensure!(
            out.len() <= part_len,
            "patched boot image ({} bytes) exceeds partition capacity ({part_len} bytes)",
            out.len()
        );
        Ok(out)
    }
}

fn avb_rollback_index(raw: &[u8]) -> Option<u64> {
    let footer = raw.len().checked_sub(AVB_FOOTER_LEN)?;
    if raw.get(footer..footer + 4)? != AVB_FOOTER_MAGIC {
        return None;
    }
    let offset_u64 = u64::from_be_bytes(raw[footer + 20..footer + 28].try_into().ok()?);
    let offset = usize::try_from(offset_u64).ok()?;
    let end = offset.checked_add(AVB_HEADER_LEN)?;
    let header = raw.get(offset..end)?;
    if header.get(..4)? != b"AVB0" {
        return None;
    }
    Some(u64::from_be_bytes(header[112..120].try_into().ok()?))
}

fn avb_footed(
    image: &[u8],
    partition: &str,
    partition_size: usize,
    salt: &[u8],
    rollback_index: u64,
) -> Result<Vec<u8>> {
    let digest = Sha256::new().chain_update(salt).chain_update(image).finalize();
    let desc = avb_hash_descriptor(image.len() as u64, partition, salt, &digest);
    let vbmeta = avb_vbmeta(&desc, rollback_index);
    let offset = image.len().checked_next_multiple_of(AVB_BLOCK).context("image size overflow")?;
    let vbmeta_padded = vbmeta.len().checked_next_multiple_of(AVB_BLOCK).context("vbmeta size overflow")?;
    let end = offset.checked_add(vbmeta_padded).context("AVB layout overflow")?;
    let required = end.checked_add(AVB_BLOCK).context("AVB partition requirement overflow")?;
    ensure!(
        required <= partition_size && partition_size >= AVB_FOOTER_LEN,
        "patched {}-byte {partition} image and AVB vbmeta block exceed {partition_size}-byte partition",
        image.len()
    );
    let mut out = Vec::with_capacity(partition_size);
    out.extend_from_slice(image);
    out.resize(offset, 0);
    out.extend_from_slice(&vbmeta);
    out.resize(partition_size - AVB_FOOTER_LEN, 0);
    out.extend_from_slice(AVB_FOOTER_MAGIC);
    out.extend_from_slice(&1u32.to_be_bytes());
    out.extend_from_slice(&0u32.to_be_bytes());
    for n in [image.len(), offset, vbmeta.len()] {
        out.extend_from_slice(&(n as u64).to_be_bytes());
    }
    out.resize(partition_size, 0);
    Ok(out)
}

fn avb_hash_descriptor(image_size: u64, partition: &str, salt: &[u8], digest: &[u8]) -> Vec<u8> {
    let mut algorithm = [0u8; 32];
    algorithm[..6].copy_from_slice(b"sha256");
    let mut d = Vec::new();
    d.extend_from_slice(&AVB_TAG_HASH.to_be_bytes());
    d.extend_from_slice(&0u64.to_be_bytes());
    d.extend_from_slice(&image_size.to_be_bytes());
    d.extend_from_slice(&algorithm);
    for n in [partition.len(), salt.len(), digest.len(), 0] {
        d.extend_from_slice(&(n as u32).to_be_bytes());
    }
    d.extend_from_slice(&[0; 60]);
    d.extend_from_slice(partition.as_bytes());
    d.extend_from_slice(salt);
    d.extend_from_slice(digest);
    d.resize(d.len().next_multiple_of(8), 0);
    let following = (d.len() - 16) as u64;
    d[8..16].copy_from_slice(&following.to_be_bytes());
    d
}

fn avb_vbmeta(descriptors: &[u8], rollback_index: u64) -> Vec<u8> {
    let aux = descriptors.len().next_multiple_of(64);
    let mut v = Vec::with_capacity(AVB_HEADER_LEN + aux);
    v.extend_from_slice(b"AVB0");
    v.extend_from_slice(&1u32.to_be_bytes());
    v.extend_from_slice(&0u32.to_be_bytes());
    v.extend_from_slice(&0u64.to_be_bytes());
    v.extend_from_slice(&(aux as u64).to_be_bytes());
    v.extend_from_slice(&0u32.to_be_bytes());
    let n = descriptors.len() as u64;
    let fields: [u64; 11] = [0, 0, 0, 0, n, 0, n, 0, 0, n, rollback_index];
    for field in fields {
        v.extend_from_slice(&field.to_be_bytes());
    }
    v.extend_from_slice(&0u32.to_be_bytes());
    v.extend_from_slice(&0u32.to_be_bytes());
    v.extend_from_slice(AVB_RELEASE);
    v.resize(AVB_HEADER_LEN, 0);
    v.extend_from_slice(descriptors);
    v.resize(AVB_HEADER_LEN + aux, 0);
    v
}

/// Write `data` to `device` using a 4 MiB 4096-byte page-aligned buffer,
/// a single final `sync_all()`, and read-back SHA-256 verification.
pub fn write_partition_aligned(device: &Path, data: &[u8]) -> Result<()> {
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(device)
        .with_context(|| format!("open {}", device.display()))?;
    let dev_size = f.seek(SeekFrom::End(0)).with_context(|| format!("size {}", device.display()))?;
    ensure!(
        data.len() as u64 <= dev_size,
        "image ({} bytes) exceeds {} ({dev_size} bytes)",
        data.len(),
        device.display()
    );
    let mut buf = AlignedBuf::new(IO_BUF_LEN);
    f.seek(SeekFrom::Start(0))?;
    let mut at = 0usize;
    while at < data.len() {
        let n = (data.len() - at).min(buf.len());
        buf[..n].copy_from_slice(&data[at..at + n]);
        f.write_all(&buf[..n]).with_context(|| format!("write {}", device.display()))?;
        at += n;
    }
    f.sync_all().with_context(|| format!("sync {}", device.display()))?;
    skyward_block::drop_cache(&f)?;
    f.seek(SeekFrom::Start(0))?;
    let mut hasher = Sha256::new();
    let mut left = data.len();
    while left > 0 {
        let n = left.min(buf.len());
        f.read_exact(&mut buf[..n]).with_context(|| format!("verify {}", device.display()))?;
        hasher.update(&buf[..n]);
        left -= n;
    }
    ensure!(hasher.finalize() == Sha256::digest(data), "read-back digest mismatch on {}", device.display());
    Ok(())
}

fn partition_has_boot_ramdisk(path: &Path) -> bool {
    let Ok(mut f) = File::open(path) else { return false };
    let _ = skyward_block::drop_cache(&f);
    let Ok(len) = f.seek(SeekFrom::End(0)) else { return false };
    if len < 64 || f.seek(SeekFrom::Start(0)).is_err() {
        return false;
    }
    let mut hdr = [0u8; 4096];
    let n = (len as usize).min(hdr.len());
    if f.read_exact(&mut hdr[..n]).is_err() {
        return false;
    }
    matches!(Header::parse(&mut BinCursor::new(&hdr[..n])), Ok(Header::V3(h)) if h.ramdisk_size > 0)
}

/// Choose `init_boot_<slot>` ONLY on devices that actually have an `init_boot`
/// partition carrying a boot ramdisk; on devices without `init_boot` (such as
/// REDMI Note 12 Turbo `marble`), directly selects `boot_<slot>` (`boot_a` / `boot_b`).
pub fn select_target_partition(by_name: &Path, slot: Slot) -> Result<(String, PathBuf)> {
    let init_name = format!("init_boot{}", slot.suffix());
    let init_path = by_name.join(&init_name);
    let boot_name = format!("boot{}", slot.suffix());
    let boot_path = by_name.join(&boot_name);
    if init_path.exists() && (!boot_path.exists() || partition_has_boot_ramdisk(&init_path)) {
        return Ok((init_name, init_path));
    }
    if boot_path.exists() {
        return Ok((boot_name, boot_path));
    }
    bail!("neither {boot_name} nor {init_name} exists under {}", by_name.display())
}

/// Patch `slot`'s `boot` (or `init_boot`) partition using the built-in 6.6
/// `kernelsu.ko` + `ksuinit` (or explicit override paths when provided),
/// returning `(partition_name, lkm_filename)`.
pub fn install_lkm_with_init_to_slot(
    by_name: &Path,
    slot: Slot,
    lkm_path: Option<&Path>,
    ksuinit_path: Option<&Path>,
) -> Result<(String, String)> {
    let ko_path = match lkm_path {
        Some(p) => p.to_path_buf(),
        None => find_default_lkm()
            .with_context(|| format!("missing built-in 6.6 LKM at {BUILTIN_LKM_PATH}"))?,
    };
    let init_path = match ksuinit_path {
        Some(p) => p.to_path_buf(),
        None => find_default_ksuinit()
            .with_context(|| format!("missing built-in ksuinit at {BUILTIN_KSUINIT_PATH}"))?,
    };
    let ko_bytes = fs::read(&ko_path).with_context(|| format!("read {}", ko_path.display()))?;
    let init_bytes = fs::read(&init_path).with_context(|| format!("read {}", init_path.display()))?;

    let (part_name, part_path) = select_target_partition(by_name, slot)?;
    #[cfg(target_os = "android")]
    let restored_ro = {
        use std::os::unix::fs::FileTypeExt;
        let is_block = fs::metadata(&part_path)
            .with_context(|| format!("stat {}", part_path.display()))?
            .file_type()
            .is_block_device();
        if is_block && skyward_block::read_only(&part_path).with_context(|| format!("check read-only on {}", part_path.display()))? {
            skyward_block::set_read_only(&part_path, false)
                .with_context(|| format!("clear read-only on {}", part_path.display()))?;
            true
        } else {
            false
        }
    };

    let outcome = (|| -> Result<(String, String)> {
        let mut raw = Vec::new();
        let mut f = File::open(&part_path).with_context(|| format!("open {}", part_path.display()))?;
        skyward_block::drop_cache(&f).with_context(|| format!("drop cache for {}", part_path.display()))?;
        f.read_to_end(&mut raw).with_context(|| format!("read {}", part_path.display()))?;
        drop(f);

        let base_name = partition_base_name(&part_name);
        let patched = patch_boot_bytes(&raw, base_name, &ko_bytes, &init_bytes)?;
        if let Err(write_err) = write_partition_aligned(&part_path, &patched) {
            match write_partition_aligned(&part_path, &raw) {
                Ok(()) => bail!(
                    "flash {} failed ({write_err:#}); rolled back original partition image",
                    part_path.display()
                ),
                Err(rb_err) => bail!(
                    "flash {} failed ({write_err:#}); rollback also failed ({rb_err:#})",
                    part_path.display()
                ),
            }
        }
        let ko_name = ko_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| KSU_KO_NAME.into());
        Ok((part_name, ko_name))
    })();

    #[cfg(target_os = "android")]
    if restored_ro {
        let _ = skyward_block::set_read_only(&part_path, true);
    }

    outcome
}

/// Patch `slot`'s `boot` (or `init_boot`) partition using built-in 6.6 `ksuinit`
/// and either `lkm_path` or built-in `/skyward/lkm/kernelsu.ko`.
pub fn install_lkm_to_slot(by_name: &Path, slot: Slot, lkm_path: Option<&Path>) -> Result<(String, String)> {
    install_lkm_with_init_to_slot(by_name, slot, lkm_path, None)
}

/// Inspect `slot`'s `boot_<slot>` partition and, if KernelSU is NOT yet installed,
/// directly patch it using ONLY the built-in 6.6 `kernelsu.ko` and `ksuinit`.
pub fn ensure_builtin_ksu_on_slot(by_name: &Path, slot: Slot) -> Result<EnsureKsuOutcome> {
    let status = inspect_slot_ksu(by_name, slot)?;
    if status.installed {
        return Ok(EnsureKsuOutcome::AlreadyInstalled { partition: status.partition });
    }
    ensure!(
        builtin_lkm_ready(),
        "built-in 6.6 KernelSU assets missing ({BUILTIN_LKM_PATH}, {BUILTIN_KSUINIT_PATH})"
    );
    let (partition, lkm) = install_lkm_with_init_to_slot(
        by_name,
        slot,
        Some(Path::new(BUILTIN_LKM_PATH)),
        Some(Path::new(BUILTIN_KSUINIT_PATH)),
    )?;
    Ok(EnsureKsuOutcome::Patched { partition, lkm })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::samples::boot_image;

    const S_IFLNK: u32 = 0o120000;

    fn sample_ksuinit() -> Vec<u8> {
        b"\x7fELFksuinit-aarch64-Hello, KernelSU!-/kernelsu.ko".to_vec()
    }

    fn sample_ko() -> Vec<u8> {
        b"\x7fELFlkm-aarch64-android15-6.6_kernelsu.ko".to_vec()
    }

    fn make_marble_stock_boot(symlink_init: bool, rollback: u64) -> Vec<u8> {
        let mut rd = Ramdisk { entries: Vec::new() };
        rd.add("system/bin/init", 0o750, b"\x7fELFfirst-stage-init".to_vec()).unwrap();
        if symlink_init {
            rd.link("init", "/system/bin/init").unwrap();
        } else {
            rd.add("init", 0o750, b"\x7fELFstock-init".to_vec()).unwrap();
        }
        let rd_lz4 = lz4_legacy(&rd.archive().unwrap());
        let raw_img = boot_image(4096, &rd_lz4);
        let part_size = raw_img.len() + 65536;
        let salt = Sha256::digest(&raw_img);
        avb_footed(&raw_img, "boot", part_size, &salt, rollback).unwrap()
    }

    #[test]
    fn patches_marble_boot_without_init_boot_preserving_symlink_init_and_rebuilding_avb() {
        let dir = tempfile::tempdir().unwrap();
        let stock_boot_a = make_marble_stock_boot(true, 3);
        let boot_a_path = dir.path().join("boot_a");
        fs::write(&boot_a_path, &stock_boot_a).unwrap();

        let before = inspect_slot_ksu(dir.path(), Slot::A).unwrap();
        assert_eq!(before, SlotKsuStatus { partition: "boot_a".into(), installed: false });

        let ko_file = dir.path().join("kernelsu.ko");
        let init_file = dir.path().join("ksuinit");
        fs::write(&ko_file, sample_ko()).unwrap();
        fs::write(&init_file, sample_ksuinit()).unwrap();

        let (part, ko_name) = install_lkm_with_init_to_slot(
            dir.path(),
            Slot::A,
            Some(&ko_file),
            Some(&init_file),
        )
        .unwrap();
        assert_eq!((part.as_str(), ko_name.as_str()), ("boot_a", "kernelsu.ko"));

        let after = inspect_slot_ksu(dir.path(), Slot::A).unwrap();
        assert_eq!(after, SlotKsuStatus { partition: "boot_a".into(), installed: true });

        let flashed = fs::read(&boot_a_path).unwrap();
        assert_eq!(flashed.len(), stock_boot_a.len(), "partition size preserved");
        assert_eq!(avb_rollback_index(&flashed), Some(3), "valid AVB0 vbmeta + AVBf footer with rollback_index=3");

        let parsed = BootImage::parse(&flashed).unwrap();
        let decoded = Ramdisk::decode(&parsed.ramdisk).unwrap();
        let init_real = decoded.find("init.real").expect("stock symlink moved to init.real");
        assert_eq!(init_real.mode & S_IFMT, S_IFLNK);
        assert_eq!(init_real.data, b"/system/bin/init");

        let new_init = decoded.find("init").expect("ksuinit installed at /init");
        assert_eq!(new_init.mode, S_IFREG | 0o755);
        assert_eq!(new_init.data, sample_ksuinit());
        assert_eq!(decoded.find("kernelsu.ko").unwrap().data, sample_ko());

        // Idempotent second patch keeps original init.real untouched.
        let updated_ko = b"\x7fELFupdated-6.6-kernelsu.ko";
        let re_patched = patch_boot_bytes(&flashed, "boot", updated_ko, &sample_ksuinit()).unwrap();
        let decoded2 = Ramdisk::decode(&BootImage::parse(&re_patched).unwrap().ramdisk).unwrap();
        assert_eq!(decoded2.find("init.real").unwrap().data, b"/system/bin/init");
        assert_eq!(decoded2.find("kernelsu.ko").unwrap().data, updated_ko);
    }

    #[test]
    fn regular_init_binary_and_gzip_boot_ramdisk_patch_cleanly() {
        let mut rd = Ramdisk { entries: Vec::new() };
        rd.add("init", 0o750, b"\x7fELFstock-regular-init".to_vec()).unwrap();
        let mut gz = Vec::new();
        flate2::write::GzEncoder::new(&mut gz, flate2::Compression::fast())
            .write_all(&rd.archive().unwrap())
            .unwrap();
        let raw = boot_image(4096, &gz);
        let mut part = raw.clone();
        part.resize(raw.len() + 32768, 0);

        let patched = patch_boot_bytes(&part, "boot", &sample_ko(), &sample_ksuinit()).unwrap();
        let decoded = Ramdisk::decode(&BootImage::parse(&patched).unwrap().ramdisk).unwrap();
        assert!(is_ramdisk_ksu_installed(&decoded));
        assert_eq!(decoded.find("init.real").unwrap().data, b"\x7fELFstock-regular-init");
        assert_eq!(decoded.find("init").unwrap().data, sample_ksuinit());
    }

    #[test]
    fn dot_slash_init_is_normalized_and_preserved_as_init_real() {
        let mut raw_cpio = Vec::new();
        let stock = b"\x7fELFstock-dot-slash-init";
        let mut w = cpio::NewcBuilder::new("./init").mode(S_IFREG | 0o750).write(raw_cpio, stock.len() as u32);
        w.write_all(stock).unwrap();
        raw_cpio = cpio::newc::trailer(w.finish().unwrap()).unwrap();
        let mut part = boot_image(4096, &lz4_legacy(&raw_cpio));
        part.resize(part.len() + 32768, 0);

        let patched = patch_boot_bytes(&part, "boot", &sample_ko(), &sample_ksuinit()).unwrap();
        let decoded = Ramdisk::decode(&BootImage::parse(&patched).unwrap().ramdisk).unwrap();
        assert!(is_ramdisk_ksu_installed(&decoded));
        assert_eq!(decoded.find("init.real").unwrap().data, stock);
        assert_eq!(decoded.entries.iter().filter(|e| norm_name(&e.name) == "init").count(), 1);
    }

    #[test]
    fn refuses_empty_ramdisk_missing_stock_init_and_corrupt_avb_footer() {
        // Empty ramdisk refused.
        let mut empty_rd = boot_image(4096, &[]);
        empty_rd.resize(empty_rd.len() + 32768, 0);
        assert!(patch_boot_bytes(&empty_rd, "boot", &sample_ko(), &sample_ksuinit()).is_err());

        // ksuinit at /init without /init.real refused.
        let mut rd = Ramdisk { entries: Vec::new() };
        rd.add("init", 0o755, sample_ksuinit()).unwrap();
        let mut orphan = boot_image(4096, &lz4_legacy(&rd.archive().unwrap()));
        orphan.resize(orphan.len() + 32768, 0);
        assert!(patch_boot_bytes(&orphan, "boot", &sample_ko(), &sample_ksuinit()).is_err());

        // Corrupt AVBf footer with overflowing vbmeta offset refused (not silently zeroed).
        let mut corrupt_avb = make_marble_stock_boot(true, 5);
        let footer = corrupt_avb.len() - AVB_FOOTER_LEN;
        corrupt_avb[footer + 20..footer + 28].copy_from_slice(&u64::MAX.to_be_bytes());
        assert_eq!(avb_rollback_index(&corrupt_avb), None);
        assert!(patch_boot_bytes(&corrupt_avb, "boot", &sample_ko(), &sample_ksuinit()).is_err());
    }

    #[test]
    fn inspect_refuses_crafted_ramdisk_size_exceeding_file_without_oom() {
        let dir = tempfile::tempdir().unwrap();
        let mut raw = boot_image(4096, b"tiny");
        // Set v3/v4 ramdisk_size (offset 12) to 1 GiB.
        raw[12..16].copy_from_slice(&(1u32 << 30).to_le_bytes());
        let p = dir.path().join("boot_a");
        fs::write(&p, &raw).unwrap();
        assert!(inspect_partition_file_ksu(&p).is_err());
    }

    #[test]
    fn select_target_partition_falls_back_to_boot_when_init_boot_has_no_ramdisk() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("init_boot_a"), vec![0u8; 8192]).unwrap();
        fs::write(dir.path().join("boot_a"), make_marble_stock_boot(true, 1)).unwrap();
        let (name, _) = select_target_partition(dir.path(), Slot::A).unwrap();
        assert_eq!(name, "boot_a");
    }
}
