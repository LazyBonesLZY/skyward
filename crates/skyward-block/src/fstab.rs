//! The table a phone keeps of its own filesystems: where each one is, what
//! it holds, and how it is encrypted.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

/// Where the phone's own partitions keep the table.
///
/// A running system's table is on its vendor or odm partition; a recovery
/// carries its own table in the ramdisk, at `/system/etc/recovery.fstab`.
/// A phone whose recovery ramdisk holds only that one — marble among them,
/// with neither `/vendor/etc/fstab.qcom` nor `/odm/etc/fstab.qcom` — would
/// otherwise have no table at all, and every partition the recovery names
/// would fail to mount, the metadata partition among them.
pub const FILES: [&str; 4] = [
    "/vendor/etc/fstab.qcom",
    "/odm/etc/fstab.qcom",
    "/system/etc/recovery.fstab",
    "/first_stage_ramdisk/system/etc/recovery.fstab",
];

/// One filesystem the phone knows about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub device: String,
    pub mount_point: String,
    pub filesystem: String,
    /// How the phone mounts it: the kernel's flags and the filesystem's
    /// own options, as one list.
    pub options: Vec<String>,
    /// What the phone says about the filesystem beyond how to mount it,
    /// such as how it is encrypted.
    pub extras: Vec<String>,
}

impl Entry {
    /// The value of an extra written as `name=value`.
    pub fn extra(&self, name: &str) -> Option<&str> {
        let prefix = format!("{name}=");
        self.extras.iter().find_map(|e| e.strip_prefix(&prefix))
    }
}

/// Every filesystem a table names. A phone may name the same mount point
/// more than once, once per filesystem it might hold.
pub fn entries(text: &str) -> Vec<Entry> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            continue;
        }
        let fields: Vec<&str> = line.split_whitespace().collect();
        let [device, mount_point, filesystem, options, extras] = fields[..] else { continue };
        out.push(Entry {
            device: device.to_string(),
            mount_point: mount_point.to_string(),
            filesystem: filesystem.to_string(),
            options: options.split(',').map(str::to_string).collect(),
            extras: extras.split(',').map(str::to_string).collect(),
        });
    }
    out
}

/// Every entry of the phone's own table, read from wherever the table is.
fn table() -> Result<Vec<Entry>> {
    let mut out = Vec::new();
    for file in FILES {
        let text = match std::fs::read_to_string(file) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("read {file}")),
        };
        out.extend(entries(&text));
    }
    Ok(out)
}

/// What the phone's own table says about `mount_point`.
pub fn read(mount_point: &str) -> Result<Vec<Entry>> {
    Ok(table()?.into_iter().filter(|e| e.mount_point == mount_point).collect())
}

/// What the phone's own table says about the partition `name`: the first
/// entry naming it, by whichever path the table reaches it.
pub fn partition(name: &str) -> Result<Option<Entry>> {
    Ok(table()?.into_iter().find(|e| names(e, name)))
}

/// Whether an entry is of the partition `name`.
fn names(entry: &Entry, name: &str) -> bool {
    Path::new(&entry.device).file_name().is_some_and(|n| n == name)
}

/// The partition an entry names, as it is reachable now: of the booted
/// slot, where the phone keeps one of it per slot. A phone's table points
/// at its storage controller by a path a recovery need not have.
pub fn device(entry: &Entry) -> Result<String> {
    let path = match entry.extras.iter().any(|e| e == "slotselect") {
        true => format!("{}{}", entry.device, crate::slot_suffix()?.with_context(|| format!("{} is of a slot, and the phone has none", entry.device))?),
        false => entry.device.clone(),
    };
    if Path::new(&path).exists() {
        return Ok(path);
    }
    let name = Path::new(&path).file_name().with_context(|| format!("{path} names no partition"))?;
    let by_name = Path::new(crate::BY_NAME).join(name);
    if by_name.exists() {
        return Ok(by_name.to_string_lossy().into_owned());
    }
    anyhow::bail!("neither {path} nor {} is here", by_name.display())
}

/// Mount the partition `name` where and as the phone's own table mounts
/// it, and say where. Whatever shows there already, as what an earlier run
/// of the recovery service mounted does, is taken as it is.
pub fn mount(name: &str) -> Result<PathBuf> {
    let entry = partition(name)?.with_context(|| format!("the phone's own table does not mount {name}"))?;
    let at = PathBuf::from(&entry.mount_point);
    if crate::mount::is_mount_point(&at)? {
        return Ok(at);
    }
    std::fs::create_dir_all(&at).with_context(|| format!("make {}", at.display()))?;
    crate::mount::mount(Path::new(&device(&entry)?), &at, &entry.filesystem, &entry.options)?;
    Ok(at)
}


/// A backupable partition dynamically discovered from the device `fstab`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupablePartition {
    pub name: String,
    pub mount_point: String,
    pub filesystem: String,
    pub device: String,
    pub logical: bool,
    pub is_userdata: bool,
    pub size: u64,
}

/// Every entry of the phone's own filesystem table.
pub fn all_entries() -> Result<Vec<Entry>> {
    table()
}

/// Resolve backupable partitions from parsed `fstab` `entries`, resolving
/// block devices under `by_name` and optional A/B `slot_suffix` (e.g. `"_a"`).
pub fn backupable_partitions_from(
    entries: &[Entry],
    by_name: &Path,
    slot_suffix: Option<&str>,
) -> Vec<BackupablePartition> {
    const SKIP_FS: &[&str] = &[
        "swap", "ramdisk", "tmpfs", "proc", "sysfs", "devpts", "selinuxfs",
        "pstore", "bpf", "cgroup", "cgroup2", "configfs", "debugfs",
        "tracefs", "functionfs", "overlay", "none",
    ];
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for entry in entries {
        let fs_lower = entry.filesystem.to_ascii_lowercase();
        if SKIP_FS.contains(&fs_lower.as_str()) {
            continue;
        }
        if matches!(entry.mount_point.as_str(), "none" | "swap") {
            continue;
        }
        if entry.device.starts_with("/devices/")
            || entry.extras.iter().any(|e| e.starts_with("voldmanaged="))
        {
            continue;
        }
        let logical = entry.extras.iter().any(|e| e == "logical");
        let slotselect = entry.extras.iter().any(|e| e == "slotselect");
        let raw_base = Path::new(&entry.device)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| entry.device.clone());
        if raw_base.is_empty() {
            continue;
        }
        let base_name = if let Some(suf) = slot_suffix {
            raw_base.strip_suffix(suf).unwrap_or(&raw_base).to_string()
        } else {
            raw_base.clone()
        };
        if !seen.insert(base_name.clone()) {
            continue;
        }
        let actual_name = match (slotselect, slot_suffix) {
            (true, Some(suf)) if !raw_base.ends_with(suf) => format!("{base_name}{suf}"),
            _ => raw_base,
        };
        let candidate_direct = match (slotselect, slot_suffix) {
            (true, Some(suf)) if !entry.device.ends_with(suf) => format!("{}{suf}", entry.device),
            _ => entry.device.clone(),
        };
        let by_name_path = by_name.join(&actual_name);
        let direct_exists = Path::new(&candidate_direct).exists();
        let by_name_exists = by_name_path.exists();
        if !logical && by_name.is_dir() && !direct_exists && !by_name_exists {
            continue;
        }
        let resolved = if direct_exists {
            candidate_direct
        } else if by_name_exists {
            by_name_path.to_string_lossy().into_owned()
        } else {
            candidate_direct
        };
        let size = if !logical && (direct_exists || by_name_exists) {
            crate::size_bytes(Path::new(&resolved)).unwrap_or(0)
        } else {
            0
        };
        let is_userdata = entry.mount_point == "/data" || base_name == "userdata";
        out.push(BackupablePartition {
            name: base_name,
            mount_point: entry.mount_point.clone(),
            filesystem: entry.filesystem.clone(),
            device: resolved,
            logical,
            is_userdata,
            size,
        });
    }
    // Also include boot-chain / calibration raw partitions present in `by_name`
    // that recovery.fstab may omit when only filesystem mounts are listed.
    for extra_base in [
        "boot", "init_boot", "vendor_boot", "dtbo", "vbmeta", "vbmeta_system",
        "vbmeta_vendor", "recovery", "persist", "metadata", "cust",
        "modemst1", "modemst2", "fsg", "fsc",
    ] {
        if seen.contains(extra_base) {
            continue;
        }
        let candidates = match slot_suffix {
            Some(suf) => vec![format!("{extra_base}{suf}"), extra_base.to_string()],
            None => vec![extra_base.to_string()],
        };
        for cand in candidates {
            let p = by_name.join(&cand);
            if p.exists() {
                seen.insert(extra_base.to_string());
                let size = crate::size_bytes(&p).unwrap_or(0);
                out.push(BackupablePartition {
                    name: extra_base.to_string(),
                    mount_point: format!("/{extra_base}"),
                    filesystem: "emmc".into(),
                    device: p.to_string_lossy().into_owned(),
                    logical: false,
                    is_userdata: false,
                    size,
                });
                break;
            }
        }
    }
    out
}

/// Dynamically read all backupable partitions from the phone's `fstab` and
/// `/dev/block/by-name`.
pub fn backupable_partitions() -> Result<Vec<BackupablePartition>> {
    let entries = table()?;
    let suffix = crate::slot_suffix().ok().flatten();
    Ok(backupable_partitions_from(&entries, Path::new(crate::BY_NAME), suffix.as_deref()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A recovery carries its own table in the ramdisk. marble's has
    /// `/system/etc/recovery.fstab` and neither of the two a running system
    /// keeps, so without that path the recovery would have no table at all
    /// and could mount nothing, the metadata partition among them.
    #[test]
    fn a_recoverys_own_table_is_read_as_well() {
        assert!(FILES.contains(&"/vendor/etc/fstab.qcom"));
        assert!(FILES.contains(&"/system/etc/recovery.fstab"));
        let table = "/dev/block/bootdevice/by-name/metadata /metadata ext4 noatime,nosuid,nodev wait,check,formattable\n";
        let read = entries(table);
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].mount_point, "/metadata");
        assert_eq!(read[0].filesystem, "ext4");
    }

    const TABLE: &str = "\
# a comment
/dev/block/bootdevice/by-name/metadata /metadata f2fs noatime,nosuid wait,check,formattable
/dev/block/bootdevice/by-name/userdata /data f2fs noatime,discard latemount,wait,fileencryption=aes-256-xts:aes-256-cts:v2,keydirectory=/metadata/vold/metadata_encryption,metadata_encryption=aes-256-xts:wrappedkey_v0,quota
/dev/block/bootdevice/by-name/userdata /data mifs noatime,discard latemount,wait,keydirectory=/metadata/vold/metadata_encryption
";

    #[test]
    fn a_mount_point_can_be_named_once_per_filesystem_it_might_hold() {
        let data: Vec<Entry> = entries(TABLE).into_iter().filter(|e| e.mount_point == "/data").collect();
        assert_eq!(data.len(), 2);
        assert_eq!(data[0].filesystem, "f2fs");
        assert_eq!(data[1].filesystem, "mifs");
        assert_eq!(data[0].device, "/dev/block/bootdevice/by-name/userdata");
    }

    #[test]
    fn how_the_phone_mounts_a_filesystem_is_kept_apart_from_the_rest() {
        let data = &entries(TABLE)[1];
        assert_eq!(data.options, ["noatime", "discard"]);
        assert!(data.extras.iter().any(|e| e == "latemount") && !data.extras.iter().any(|e| e == "noatime"));
    }

    #[test]
    fn what_the_phone_says_about_encryption_is_read_off_the_entry() {
        let data = &entries(TABLE)[1];
        assert_eq!(data.extra("metadata_encryption"), Some("aes-256-xts:wrappedkey_v0"));
        assert_eq!(data.extra("keydirectory"), Some("/metadata/vold/metadata_encryption"));
        assert_eq!(data.extra("quota"), None, "a word on its own has no value");
        assert_eq!(data.extra("keydir"), None, "a shorter name is another extra");
    }

    #[test]
    fn an_entry_is_of_the_partition_its_path_ends_in() {
        let modem = &entries(
            "/dev/block/bootdevice/by-name/modem /vendor/firmware_mnt vfat ro,uid=1000,context=u:object_r:firmware_file:s0 wait,slotselect\n",
        )[0];
        assert!(names(modem, "modem"));
        assert!(!names(modem, "modemfirmware") && !names(modem, "mode"), "a name is matched whole");
        assert_eq!(modem.options[0], "ro");
        assert!(modem.extras.iter().any(|e| e == "slotselect"), "one of each slot");
    }

    #[test]
    fn comments_and_short_lines_are_passed_over() {
        assert!(entries("# nothing\n\n/dev/x /y f2fs rw\n").is_empty());
        assert_eq!(entries(TABLE).len(), 3);
    }

    #[test]
    fn dynamic_backupable_partitions_deduplicate_and_filter_pseudo_entries() {
        let sample = "system /system erofs ro wait,slotselect,avb=vbmeta_system,logical,first_stage_mount
system /system ext4 ro wait,slotselect,avb=vbmeta_system,logical,first_stage_mount
vendor /vendor erofs ro wait,slotselect,avb,logical,first_stage_mount
/dev/block/bootdevice/by-name/metadata /metadata ext4 noatime,nosuid,nodev wait,check,formattable
/dev/block/bootdevice/by-name/persist /mnt/vendor/persist ext4 noatime,nosuid,nodev wait
/dev/block/bootdevice/by-name/modem /vendor/firmware_mnt vfat ro wait,slotselect
/dev/block/bootdevice/by-name/userdata /data f2fs noatime,discard latemount,wait,fileencryption=aes-256-xts:aes-256-cts:v2
/devices/platform/soc/8804000.sdhci/mmc_host* auto auto defaults voldmanaged=sdcard1:auto
/dev/block/zram0 none swap defaults zramsize=50%
";
        let parsed = entries(sample);
        let parts = backupable_partitions_from(&parsed, Path::new("/nonexistent-by-name"), Some("_a"));
        let names: Vec<&str> = parts.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["system", "vendor", "metadata", "persist", "modem", "userdata"]);
        assert!(parts[0].logical && parts[0].filesystem == "erofs");
        assert!(parts[4].device.ends_with("modem_a"));
        assert!(parts[5].is_userdata);

        // When by_name exists on device, phantom non-logical partitions are excluded and already-suffixed paths aren't double-suffixed.
        let dir = std::env::temp_dir().join(format!("skyward-fstab-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("modem_a"), b"").unwrap();
        let sample2 = "/dev/block/bootdevice/by-name/modem_a /vendor/firmware_mnt vfat ro wait,slotselect
/dev/block/bootdevice/by-name/phantom_cache /cache ext4 noatime wait
";
        let resolved = backupable_partitions_from(&entries(sample2), &dir, Some("_a"));
        let names2: Vec<&str> = resolved.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names2, ["modem"]);
        assert!(resolved[0].device.ends_with("modem_a") && !resolved[0].device.ends_with("modem_a_a"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
