//! Marble's small vendor_boot reader. No archive-supplied path is ever opened.
use anyhow::{Context, Result, bail, ensure};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

const MAX: usize = 128 << 20;
fn le(b: &[u8], at: usize) -> usize {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) as usize
}
fn name_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() < 240
        && !s.starts_with('.')
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_+.".contains(&c))
}
fn canonical(s: &str) -> String {
    s.trim_end_matches(".ko").replace('-', "_")
}

const MODULE_LISTS: [&str; 5] = [
    "modules.dep",
    "modules.options",
    "modules.softdep",
    "modules.load",
    "modules.load.recovery",
];

fn fragment(b: &[u8], out: &Path, budget: &mut usize) -> Result<usize> {
    let buf = match b {
        [2, 33, 76, 24, ..] => {
            let decoded = skyward_bootimg::unlz4_legacy(b)?;
            ensure!(decoded.len() <= *budget, "ramdisk expansion limit");
            decoded
        }
        [4, 34, 77, 24, ..] => {
            let mut decoded = Vec::new();
            lz4_flex::frame::FrameDecoder::new(b)
                .take(*budget as u64 + 1)
                .read_to_end(&mut decoded)?;
            ensure!(decoded.len() <= *budget, "ramdisk expansion limit");
            decoded
        }
        [31, 139, ..] => {
            let mut decoded = Vec::new();
            flate2::read::MultiGzDecoder::new(b)
                .take(*budget as u64 + 1)
                .read_to_end(&mut decoded)?;
            ensure!(decoded.len() <= *budget, "ramdisk expansion limit");
            decoded
        }
        _ if b.starts_with(b"070701") => {
            ensure!(b.len() <= *budget, "ramdisk expansion limit");
            b.to_vec()
        }
        _ => bail!("unknown vendor ramdisk compression"),
    };
    *budget -= buf.len();
    let mut count = 0;
    let mut pos = 0usize;
    loop {
        let header_end = pos.checked_add(110).context("cpio header offset overflow")?;
        let h = buf.get(pos..header_end).context("missing newc trailer")?;
        ensure!(&h[..6] == b"070701", "invalid newc header");
        let hex = |at| -> Result<usize> {
            Ok(usize::from_str_radix(
                std::str::from_utf8(&h[at..at + 8])?,
                16,
            )?)
        };
        let (mode, len, ns) = (hex(14)?, hex(54)?, hex(94)?);
        ensure!((1..=4096).contains(&ns), "bad name size");
        let name_end = header_end.checked_add(ns).context("cpio name offset overflow")?;
        let path = buf.get(header_end..name_end).context("truncated name")?;
        ensure!(path.last() == Some(&0), "missing name terminator");
        let at = name_end.checked_next_multiple_of(4).context("cpio data alignment overflow")?;
        let data_end = at.checked_add(len).context("cpio entry size overflow")?;
        let data = buf.get(at..data_end).context("truncated entry")?;
        pos = data_end.checked_next_multiple_of(4).context("cpio next entry overflow")?;
        if path == b"TRAILER!!!\0" {
            while buf.get(pos) == Some(&0) {
                pos += 1;
            }
            if pos >= buf.len() {
                break;
            }
            continue;
        }
        if mode & 0o170000 != 0o100000 {
            continue;
        }
        let Ok(full) = std::str::from_utf8(&path[..ns - 1]) else {
            continue;
        };
        let Some(rel) = full
            .strip_prefix("./")
            .unwrap_or(full)
            .strip_prefix("lib/modules/")
        else {
            continue;
        };
        ensure!(rel.split('/').all(name_ok), "invalid module path");
        let n = rel.rsplit('/').next().unwrap();
        if n.ends_with(".ko") {
            ensure!(
                data.starts_with(b"\x7fELF") && data.get(18..20) == Some(&[183, 0]),
                "not an arm64 module: {n}"
            );
            let p = out.join(n);
            if p.exists() {
                ensure!(fs::read(p)? == data, "ambiguous module {n}");
            } else {
                fs::write(p, data)?;
                count += 1;
            }
        } else if MODULE_LISTS.contains(&n) {
            use std::io::Write;
            let mut f = fs::OpenOptions::new()
                .append(true)
                .create(true)
                .open(out.join(n))?;
            f.write_all(data)?;
            if !data.ends_with(b"\n") {
                f.write_all(b"\n")?
            }
        }
    }
    Ok(count)
}

pub fn unpack(path: &Path, out: &Path) -> Result<()> {
    for list in MODULE_LISTS {
        match fs::remove_file(out.join(list)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("clear existing {list}")),
        }
    }
    let mut f = fs::File::open(path)?;
    let mut h = [0u8; 2128];
    f.read_exact(&mut h)?;
    let (ver, page, size) = (le(&h, 8), le(&h, 12), le(&h, 24));
    ensure!(
        &h[..8] == b"VNDRBOOT"
            && matches!(ver, 3 | 4)
            && le(&h, 2096) == if ver == 4 { 2128 } else { 2112 },
        "invalid vendor_boot header"
    );
    ensure!(
        page.is_power_of_two() && (2048..=65536).contains(&page) && (1..=MAX).contains(&size),
        "invalid sizes"
    );
    let align = |n: usize| n.checked_next_multiple_of(page).context("alignment overflow");
    let base = align(le(&h, 2096))?;
    f.seek(SeekFrom::Start(base as u64))?;
    let mut data = vec![0u8; size];
    f.read_exact(&mut data)?;
    let mut count = 0;
    let mut budget = MAX * 2;
    if ver == 3 || (le(&h, 2116) == 0 && le(&h, 2112) == 0) {
        count += fragment(&data, out, &mut budget)?;
    } else {
        let (sz, n, ent) = (le(&h, 2112), le(&h, 2116), le(&h, 2120));
        ensure!(
            (1..=128).contains(&n) && (108..=4096).contains(&ent) && n.checked_mul(ent) == Some(sz),
            "invalid fragment table"
        );
        let dtb_aligned = align(le(&h, 2100))?;
        let table_off = base
            .checked_add(align(size)?)
            .and_then(|v| v.checked_add(dtb_aligned))
            .context("fragment table offset overflow")?;
        f.seek(SeekFrom::Start(table_off as u64))?;
        let mut table = vec![0; sz];
        f.read_exact(&mut table)?;
        let mut end = 0usize;
        let mut entries = table.chunks_exact(ent).collect::<Vec<_>>();
        entries.sort_by_key(|e| le(e, 4));
        for entry in entries {
            let (len, off, kind) = (le(entry, 0), le(entry, 4), le(entry, 8));
            let next_end = off.checked_add(len).context("fragment range overflow")?;
            ensure!(
                off >= end && len > 0 && next_end <= size,
                "invalid fragment range"
            );
            end = next_end;
            ensure!(kind <= 3, "unsupported fragment type");
            count += fragment(&data[off..end], out, &mut budget)?;
        }
    }
    ensure!(count > 0, "no vendor modules");
    println!("vendor_boot v{ver}, {count} modules");
    Ok(())
}

// Rebuild the text index used by Skyward. Keep external edges so that
// modules on vendor_dlkm may supply providers outside the vendor ramdisk.
pub fn depmod(dir: &Path) -> Result<()> {
    let mut names = BTreeMap::new();
    let mut edges = BTreeMap::<String, Vec<String>>::new();
    for file in fs::read_dir(dir)? {
        let item = file?;
        let n = item
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("invalid file"))?;
        if n.ends_with(".ko") {
            ensure!(name_ok(&n) && item.file_type()?.is_file(), "unsafe module");
            ensure!(
                names.insert(canonical(&n), n.clone()).is_none(),
                "ambiguous name"
            );
            edges.entry(n).or_default();
        }
    }
    ensure!(!names.is_empty(), "no modules to index");
    let dep = dir.join("modules.dep");
    if dep.exists() {
        for line in fs::read_to_string(&dep)?.lines() {
            let Some((k, v)) = line.split_once(':') else {
                continue;
            };
            if let Some(list) = edges.get_mut(k.rsplit('/').next().unwrap()) {
                for p in v.split_whitespace() {
                    let n = p.rsplit('/').next().unwrap();
                    ensure!(name_ok(n) && n.ends_with(".ko"), "bad dependency");
                    if !list.iter().any(|s| s == n) {
                        list.push(n.to_owned());
                    }
                }
            }
        }
    }
    let mut index = String::new();
    for (n, list) in &mut edges {
        let data = fs::read(dir.join(n.as_str()))?;
        for key in data
            .split(|&v| v == 0)
            .filter_map(|s| s.strip_prefix(b"depends="))
        {
            for m in std::str::from_utf8(key)?
                .split(',')
                .filter(|s| !s.is_empty())
            {
                if let Some(f) = names.get(&canonical(m))
                    && f != n
                    && !list.contains(f)
                {
                    list.push(f.clone())
                }
            }
        }
        index += &format!("{n}: {}\n", list.join(" "));
    }
    fs::write(dep, index)?;
    println!("indexed {} modules", names.len());
    Ok(())
}
pub fn dispatch(name: &str, args: &[String]) -> Result<()> {
    match (name, args) {
        ("unpackbootimg", [image, out]) => unpack(Path::new(image), Path::new(out)),
        ("depmod", [flag, base, release]) if flag == "-b" && name_ok(release) => {
            depmod(&Path::new(base).join("lib/modules").join(release))
        }
        _ => bail!("expected unpackbootimg IMAGE OUT or depmod -b ROOT RELEASE"),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_flat_regular_modules() {
        use std::io::Write;
        let mut data = Vec::new();
        let mut bytes = [0u8; 64];
        bytes[..4].copy_from_slice(b"\x7fELF");
        bytes[18] = 183;
        let mut archive = cpio::NewcBuilder::new("lib/modules/ok.ko")
            .mode(0o100644)
            .write(&mut data, 64);
        archive.write_all(&bytes).unwrap();
        archive.finish().unwrap();
        cpio::newc::trailer(&mut data).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gzip.write_all(&data).unwrap();
        assert_eq!(
            fragment(&gzip.finish().unwrap(), dir.path(), &mut 4096).unwrap(),
            1
        );
        assert!(fragment(&data[..120], dir.path(), &mut 4096).is_err());
        assert!(!name_ok("../evil"));
        assert!(!name_ok("/root"));

        // Concatenated CPIO inside multi-member gzip + LZ4 legacy.
        let mut second = Vec::new();
        let mut w2 = cpio::NewcBuilder::new("lib/modules/second.ko")
            .mode(0o100644)
            .write(&mut second, 64);
        w2.write_all(&bytes).unwrap();
        w2.finish().unwrap();
        cpio::newc::trailer(&mut second).unwrap();

        let mut multi_gz = Vec::new();
        for part in [&data, &second] {
            let mut g = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            g.write_all(part).unwrap();
            multi_gz.extend_from_slice(&g.finish().unwrap());
        }
        let dir2 = tempfile::tempdir().unwrap();
        assert_eq!(fragment(&multi_gz, dir2.path(), &mut 8192).unwrap(), 2);
        assert!(dir2.path().join("ok.ko").is_file());
        assert!(dir2.path().join("second.ko").is_file());

        let mut cat_lz4 = skyward_bootimg::lz4_legacy(&data);
        cat_lz4.extend_from_slice(&skyward_bootimg::lz4_legacy(&second));
        let dir3 = tempfile::tempdir().unwrap();
        assert_eq!(fragment(&cat_lz4, dir3.path(), &mut 8192).unwrap(), 2);
    }
}
