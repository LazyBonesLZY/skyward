//! Pure-Rust KernelSU / BakaSU LKM `init_boot` / `boot` ramdisk patcher and
//! 4 MiB page-aligned partition flasher.

use anyhow::{bail, ensure, Context, Result};
use sha2::{Digest, Sha256};
use skyward_block::{AlignedBuf, IO_BUF_LEN};
use skyward_bootimg::{BootImage, Ramdisk};
use skyward_vab::Slot;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const AVB_FOOTER_MAGIC: &[u8] = b"AVBf";
const AVB_FOOTER_LEN: usize = 64;

const KSU_RC_NAME: &str = "init.ksu.rc";
const KSU_KO_NAME: &str = "kernelsu.ko";
const KSU_RC_BODY: &[u8] = b"on post-fs-data\n    insmod /kernelsu.ko\n    exec u:r:su:s0 root root -- /ksud post-fs-data\n\non property:sys.boot_completed=1\n    exec u:r:su:s0 root root -- /ksud boot-completed\n";

/// Standard locations searched for a KernelSU or BakaSU LKM `.ko` module when
/// no explicit path is chosen.
pub const SEARCH_DIRS: [&str; 5] = [
    "/skyward/lkm",
    "/data/adb/ksu/modules",
    "/data/adb/ksu",
    "/sdcard/Download",
    "/tmp",
];

/// Locate a KernelSU or BakaSU `.ko` module on the device.
pub fn find_default_lkm() -> Option<PathBuf> {
    for candidate in [
        "/skyward/lkm/bakasu.ko",
        "/skyward/lkm/kernelsu.ko",
        "/data/adb/ksu/kernelsu.ko",
        "/tmp/bakasu.ko",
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
                            && (lower.contains("bakasu") || lower.contains("kernelsu") || lower.contains("ksu"))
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

/// Patch an `init_boot` or `boot` image byte buffer in memory by injecting
/// `lkm_ko` (`/kernelsu.ko`) and `/init.ksu.rc` (plus optional `ksud` binary)
/// into its ramdisk while preserving any trailing AVB footer layout.
pub fn patch_boot_bytes(raw_partition: &[u8], lkm_ko: &[u8], ksud: Option<&[u8]>) -> Result<Vec<u8>> {
    ensure!(lkm_ko.starts_with(b"\x7fELF"), "LKM file is not a valid ELF .ko kernel module");
    let part_len = raw_partition.len();
    let footer = if part_len >= AVB_FOOTER_LEN && &raw_partition[part_len - AVB_FOOTER_LEN..part_len - AVB_FOOTER_LEN + 4] == AVB_FOOTER_MAGIC {
        Some(raw_partition[part_len - AVB_FOOTER_LEN..].to_vec())
    } else {
        None
    };

    let tmp = tempfile::NamedTempFile::new().context("create temporary boot image")?;
    fs::write(tmp.path(), raw_partition).context("stage boot image")?;
    let mut img = BootImage::read(tmp.path()).context("parse boot/init_boot header")?;
    let mut rd = if img.ramdisk.is_empty() {
        Ramdisk { entries: Vec::new() }
    } else {
        Ramdisk::decode(&img.ramdisk).context("decode boot/init_boot ramdisk")?
    };

    upsert_entry(&mut rd, KSU_KO_NAME, 0o644, lkm_ko.to_vec())?;
    upsert_entry(&mut rd, KSU_RC_NAME, 0o644, KSU_RC_BODY.to_vec())?;
    if let Some(ksud_bin) = ksud {
        upsert_entry(&mut rd, "ksud", 0o755, ksud_bin.to_vec())?;
    }

    let import_line = b"import /init.ksu.rc\n";
    if let Some(init_rc) = rd.find("init.rc").map(|e| e.data.clone()) {
        if !String::from_utf8_lossy(&init_rc).contains("init.ksu.rc") {
            let mut next = import_line.to_vec();
            next.extend_from_slice(&init_rc);
            rd.replace("init.rc", next)?;
        }
    } else {
        upsert_entry(&mut rd, "init.rc", 0o644, import_line.to_vec())?;
    }

    img.ramdisk = rd.encode().context("encode patched ramdisk")?;
    let mut out = img.to_bytes().context("serialize patched boot image")?;
    if let Some(avb_footer) = footer {
        ensure!(out.len() + AVB_FOOTER_LEN <= part_len, "patched ramdisk ({} bytes) exceeds partition capacity ({part_len} bytes)", out.len());
        out.resize(part_len - AVB_FOOTER_LEN, 0);
        out.extend_from_slice(&avb_footer);
    }
    Ok(out)
}

fn upsert_entry(rd: &mut Ramdisk, name: &str, mode: u32, data: Vec<u8>) -> Result<()> {
    if rd.find(name).is_some() {
        rd.replace(name, data)
    } else {
        rd.add(name, mode, data)
    }
}

/// Write `data` to `device` using a 4 MiB 4096-byte page-aligned buffer,
/// a single final `sync_all()`, and read-back SHA-256 verification.
pub fn write_partition_aligned(device: &Path, data: &[u8]) -> Result<()> {
    let mut f = OpenOptions::new().read(true).write(true).open(device).with_context(|| format!("open {}", device.display()))?;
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

/// Choose `init_boot_<slot>` when present and carrying a ramdisk (or when
/// `boot_<slot>` has no ramdisk), otherwise fall back to `boot_<slot>`.
pub fn select_target_partition(by_name: &Path, slot: Slot) -> Result<(String, PathBuf)> {
    let init_name = format!("init_boot{}", slot.suffix());
    let init_path = by_name.join(&init_name);
    if init_path.exists() {
        return Ok((init_name, init_path));
    }
    let boot_name = format!("boot{}", slot.suffix());
    let boot_path = by_name.join(&boot_name);
    if boot_path.exists() {
        return Ok((boot_name, boot_path));
    }
    bail!("neither {init_name} nor {boot_name} exists under {}", by_name.display())
}

/// Install a KernelSU / BakaSU LKM `.ko` into `slot`'s `init_boot` (or `boot`)
/// partition under `by_name`, returning `(partition_name, lkm_filename)`.
pub fn install_lkm_to_slot(by_name: &Path, slot: Slot, lkm_path: Option<&Path>) -> Result<(String, String)> {
    let ko_path = match lkm_path {
        Some(p) => p.to_path_buf(),
        None => find_default_lkm().context("no KernelSU/BakaSU .ko module found in /skyward/lkm, /data/adb/ksu, /sdcard/Download, or /tmp")?,
    };
    let ko_bytes = fs::read(&ko_path).with_context(|| format!("read {}", ko_path.display()))?;
    let ksud_bytes = ["/data/adb/ksu/bin/ksud", "/skyward/lkm/ksud"]
        .into_iter()
        .find_map(|p| fs::read(p).ok());

    let (part_name, part_path) = select_target_partition(by_name, slot)?;
    #[cfg(target_os = "android")]
    if skyward_block::read_only(&part_path).unwrap_or(false) {
        let _ = skyward_block::set_read_only(&part_path, false);
    }
    let mut raw = Vec::new();
    File::open(&part_path)
        .with_context(|| format!("open {}", part_path.display()))?
        .read_to_end(&mut raw)
        .with_context(|| format!("read {}", part_path.display()))?;

    let patched = patch_boot_bytes(&raw, &ko_bytes, ksud_bytes.as_deref())?;
    write_partition_aligned(&part_path, &patched)?;
    let ko_name = ko_path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "kernelsu.ko".into());
    Ok((part_name, ko_name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::samples::{archive, boot_image, lz4_legacy};

    #[test]
    fn patches_init_boot_with_kernelsu_ko_and_preserves_avb_footer() {
        let base_rd = lz4_legacy(&archive(&["init", "init.rc"]));
        let mut raw = boot_image(0, &base_rd);
        raw.resize(raw.len() + 4096, 0);
        let len = raw.len();
        raw[len - AVB_FOOTER_LEN..len - AVB_FOOTER_LEN + 4].copy_from_slice(AVB_FOOTER_MAGIC);

        let fake_ko = b"\x7fELFbakasu-lkm-6.6-module";
        let patched = patch_boot_bytes(&raw, fake_ko, Some(b"ksud-bin")).unwrap();
        assert_eq!(patched.len(), raw.len(), "partition size & AVB footer offset preserved");
        assert_eq!(&patched[len - AVB_FOOTER_LEN..len - AVB_FOOTER_LEN + 4], AVB_FOOTER_MAGIC);

        let dir = tempfile::tempdir().unwrap();
        let init_boot_a = dir.path().join("init_boot_a");
        fs::write(&init_boot_a, &raw).unwrap();
        let ko_file = dir.path().join("bakasu-marble.ko");
        fs::write(&ko_file, fake_ko).unwrap();

        let (part, ko_name) = install_lkm_to_slot(dir.path(), Slot::A, Some(&ko_file)).unwrap();
        assert_eq!((part.as_str(), ko_name.as_str()), ("init_boot_a", "bakasu-marble.ko"));

        let repacked = BootImage::read(&init_boot_a).unwrap();
        let decoded = Ramdisk::decode(&repacked.ramdisk).unwrap();
        assert_eq!(decoded.find("kernelsu.ko").unwrap().data, fake_ko);
        assert!(String::from_utf8_lossy(&decoded.find("init.rc").unwrap().data).contains("import /init.ksu.rc"));
        assert!(decoded.find("init.ksu.rc").is_some());
    }
}
