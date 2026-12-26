#![cfg_attr(not(target_os = "android"), allow(dead_code))]

//! Host-testable runtime policy and helper logic shared with the Android UI
//! and recovery worker loop.

use anyhow::{Context, Result};
use skyward_block::usb::{Drive, MountedPart, UsbMount};
use skyward_vab::Slot;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{compiler_fence, Ordering};

/// Where the recovery service keeps per-user Gatekeeper/Weaver throttle
/// deadlines (`CLOCK_BOOTTIME` ms). Lives on devtmpfs so it is SELinux-writable
/// in recovery and volatile across reboots.
pub const HELD_OFF_DIR: &str = "/dev/skyward-held-off";

/// Coarse locale selector matching [`skyward_ui::Lang::among`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextLocale {
    Hans,
    Hant,
    En,
}

/// Minimum interval between automatic gadget rebinds when UDC is present but
/// `/config/usb_gadget/g1/UDC` is empty (`""`), preventing gadget switch spam.
pub const USB_REBIND_COOLDOWN_MS: u64 = 2_500;

/// Action to take after inspecting USB host/UDC/gadget state in the UI loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsbGadgetAction {
    None,
    /// Exited USB OTG host mode (`true -> false`): ensure peripheral UDC exists
    /// and restore the resting ADB/MTP gadget.
    RestoreAfterHost,
    /// Peripheral UDC exists while resting in recovery, but configfs
    /// `/config/usb_gadget/g1/UDC` is currently unbound (`""`).
    RebindUnbound,
}

/// Update `was_host` with `is_host` and report whether recovery should restore
/// its peripheral MTP/ADB gadget binding (only on a `true -> false` edge when
/// neither fastbootd nor sideload/rescue owns USB).
pub fn should_restore_usb_gadget(was_host: &mut bool, is_host: bool, fastboot: bool, sideloading: bool) -> bool {
    let dropped_to_peripheral = *was_host && !is_host;
    *was_host = is_host;
    dropped_to_peripheral && !fastboot && !sideloading
}

/// Decide whether the recovery UI loop should restore/rebind the peripheral
/// USB gadget:
/// - Immediately on an OTG host exit edge (`was_host: true -> false`), when
///   `resting_enabled` is true and neither fastbootd nor sideload owns USB.
/// - Rate-limited (at most once per [`USB_REBIND_COOLDOWN_MS`]) when UDC
///   already exists (`udc_exists`) while configfs `g1/UDC` is unbound
///   (`!gadget_bound`), recovering from early `-ENODEV` or late UCSI UDC bringup.
#[allow(clippy::too_many_arguments)]
pub fn should_rebind_usb_gadget(
    was_host: &mut bool,
    is_host: bool,
    fastboot: bool,
    sideloading: bool,
    resting_enabled: bool,
    udc_exists: bool,
    gadget_bound: bool,
    now_ms: u64,
    last_rebind_ms: &mut Option<u64>,
) -> UsbGadgetAction {
    let exited_host = should_restore_usb_gadget(was_host, is_host, fastboot, sideloading);
    if exited_host {
        if resting_enabled {
            *last_rebind_ms = Some(now_ms);
            return UsbGadgetAction::RestoreAfterHost;
        }
        return UsbGadgetAction::None;
    }
    if is_host || fastboot || sideloading || !resting_enabled || !udc_exists || gadget_bound {
        return UsbGadgetAction::None;
    }
    if last_rebind_ms.is_some_and(|prev| now_ms.saturating_sub(prev) < USB_REBIND_COOLDOWN_MS) {
        return UsbGadgetAction::None;
    }
    *last_rebind_ms = Some(now_ms);
    UsbGadgetAction::RebindUnbound
}

/// Action to take after comparing the currently plugged USB drives snapshot
/// against the newly discovered ready drives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UsbWatchAction {
    /// Steady state, debouncing a topology change, or deferring a remount
    /// while a USB-using worker is active.
    NoChange,
    /// All USB drives were unplugged: unmount everything and clear UI state.
    Unplug,
    /// A new or updated set of ready drives has settled across two polls:
    /// unmount any prior mount and mount this snapshot.
    Mount(Vec<Drive>),
}

/// Reconcile ready USB drives against the currently active mounted snapshot
/// and the pending debounce snapshot:
/// - Immediately emits [`UsbWatchAction::Unplug`] when all drives vanish.
/// - Detects any disk addition/removal OR partition list change (`parts`) so
///   late-arriving partitions (`sdg2`, `sdg3`) or additional LUNs/disks (`sdh`)
///   trigger a clean remount once stable for one poll interval.
/// - Defers non-removal topology remounts while `busy` is true (e.g. during an
///   active backup, install, or file manager job).
pub fn reconcile_usb_drives(
    active: Option<&[Drive]>,
    pending: &mut Option<Vec<Drive>>,
    ready: Vec<Drive>,
    busy: bool,
) -> UsbWatchAction {
    if ready.is_empty() {
        *pending = None;
        return if active.is_some() { UsbWatchAction::Unplug } else { UsbWatchAction::NoChange };
    }
    if active == Some(ready.as_slice()) {
        *pending = None;
        return UsbWatchAction::NoChange;
    }
    let removed = active.is_some_and(|prev| {
        prev.iter().any(|old| {
            !ready.iter().any(|cur| {
                cur.disk == old.disk && old.parts.iter().all(|part| cur.parts.contains(part))
            })
        })
    });
    if busy && !removed {
        *pending = None;
        return UsbWatchAction::NoChange;
    }
    if pending.as_deref() == Some(ready.as_slice()) {
        *pending = None;
        UsbWatchAction::Mount(ready)
    } else {
        *pending = Some(ready);
        UsbWatchAction::NoChange
    }
}

/// Resolve a USB backup entry name (either `<stamp>` for single-partition mode
/// or `<part>/<stamp>` for multi-partition mode) back to its on-disk folder.
pub fn resolve_usb_backup_folder(
    usb_root: &Path,
    mount: Option<&UsbMount>,
    backup_folder: &str,
    name: &str,
) -> PathBuf {
    if let Some((part, stamp)) = name.split_once('/')
        && !part.is_empty()
        && !stamp.is_empty()
        && !part.contains("..")
        && !stamp.contains("..")
        && !stamp.contains('/')
    {
        if let Some(m) = mount
            && let Some(found) = m.parts.iter().find(|p| p.part == part)
        {
            return found.mountpoint.join(backup_folder).join(stamp);
        }
        return usb_root.join(part).join(backup_folder).join(stamp);
    }
    if let Some(m) = mount
        && m.container_tmpfs
    {
        for part in &m.parts {
            let candidate = part.mountpoint.join(backup_folder).join(name);
            if candidate.exists() {
                return candidate;
            }
        }
    }
    usb_root.join(backup_folder).join(name)
}

/// Collect the deduplicated set of mounted USB partitions covering any path
/// in `paths` (e.g. copy destination, move source + destination, delete targets).
pub fn usb_parts_for_paths(mount: &UsbMount, paths: &[PathBuf]) -> Vec<MountedPart> {
    let mut parts: Vec<MountedPart> = Vec::new();
    for path in paths {
        if let Some(part) = mount.part_for_path(path)
            && !parts.iter().any(|existing| existing.mountpoint == part.mountpoint)
        {
            parts.push(part.clone());
        }
    }
    parts
}

/// Snapshot of active background workers that touch storage, `/metadata`, or
/// boot partitions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ActiveWorkers {
    pub installer: bool,
    pub eraser: bool,
    pub backuper: bool,
    pub part_worker: bool,
    pub file_worker: bool,
    pub relabeler: bool,
    pub merger: bool,
    pub ksu_worker: bool,
    pub downloader: bool,
    pub skyward_updater: bool,
    pub systems_busy: bool,
}

impl ActiveWorkers {
    /// Returns `true` if any in-process worker could hold files on `/data`,
    /// `/metadata`, or write boot/dynamic partitions.
    pub fn any_storage_busy(self) -> bool {
        self.installer
            || self.eraser
            || self.backuper
            || self.part_worker
            || self.file_worker
            || self.relabeler
            || self.merger
            || self.ksu_worker
            || self.downloader
            || self.skyward_updater
            || self.systems_busy
    }
}

/// Per-slot outcome produced by background auto-KernelSU patching.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AutoKsuSlotResult {
    AlreadyInstalled { partition: String },
    Patched { partition: String, lkm: String },
    Failed { slot: Slot, err: String },
}

/// Select deduplicated target slots for auto-KernelSU patching, returning an
/// empty list when disabled or when the built-in LKM bundle is absent.
pub fn select_auto_ksu_slots(enabled: bool, builtin_ready: bool, candidates: &[Slot]) -> Vec<Slot> {
    if !enabled || !builtin_ready {
        return Vec::new();
    }
    let mut out = Vec::new();
    for &slot in candidates {
        if !out.contains(&slot) {
            out.push(slot);
        }
    }
    out
}

/// Format an aggregated, localized `auto_ksu_note` covering every slot patched
/// during an install so multi-slot flashes never lose earlier outcomes.
pub fn format_auto_ksu_note(locale: TextLocale, results: &[AutoKsuSlotResult]) -> Option<String> {
    if results.is_empty() {
        return None;
    }
    let parts: Vec<String> = results
        .iter()
        .map(|r| match r {
            AutoKsuSlotResult::AlreadyInstalled { partition } => match locale {
                TextLocale::Hans | TextLocale::Hant => format!("{partition} 已含 KernelSU"),
                TextLocale::En => format!("{partition} already has KernelSU"),
            },
            AutoKsuSlotResult::Patched { partition, lkm } => match locale {
                TextLocale::Hans => format!("已自动修补 {partition} ({lkm})"),
                TextLocale::Hant => format!("已自動修補 {partition} ({lkm})"),
                TextLocale::En => format!("Auto-patched {partition} ({lkm})"),
            },
            AutoKsuSlotResult::Failed { slot, err } => {
                let label = format!("boot{}", slot.suffix());
                match locale {
                    TextLocale::Hans => format!("{label} 自动修补失败: {err}"),
                    TextLocale::Hant => format!("{label} 自動修補失敗: {err}"),
                    TextLocale::En => format!("{label} auto-patch failed: {err}"),
                }
            }
        })
        .collect();
    Some(parts.join(" · "))
}

/// Summarize background auto-KernelSU results into the localized dock note and
/// whether any target slot failed.
pub fn summarize_auto_ksu(locale: TextLocale, results: &[AutoKsuSlotResult]) -> (Option<String>, bool) {
    let failed = results.iter().any(|r| matches!(r, AutoKsuSlotResult::Failed { .. }));
    (format_auto_ksu_note(locale, results), failed)
}

/// Format the localized outcome shown by `Screen::KsuLkm` and reported on
/// completion of a manual KernelSU LKM patch.
pub fn format_manual_ksu_result(locale: TextLocale, result: Result<(&str, &str), &str>) -> Result<String, String> {
    match result {
        Ok((partition, lkm)) => Ok(match locale {
            TextLocale::Hans => format!("KernelSU ({lkm}) 已修补刷入 {partition}"),
            TextLocale::Hant => format!("KernelSU ({lkm}) 已修補刷入 {partition}"),
            TextLocale::En => format!("KernelSU ({lkm}) patched into {partition}"),
        }),
        Err(why) => Err(match locale {
            TextLocale::Hans => format!("KernelSU 修补失败: {why}"),
            TextLocale::Hant => format!("KernelSU 修補失敗: {why}"),
            TextLocale::En => format!("KernelSU patch failed: {why}"),
        }),
    }
}

/// Compute the `poll(2)` timeout in milliseconds, clamping in `u64`/`u128`
/// before casting to `i32` so distant deadlines can never wrap negative.
pub fn poll_timeout_ms(ahead: bool, shown: bool, app_deadline: Option<u64>, now: u64, rest_left_ms: Option<u128>) -> i32 {
    if ahead {
        return 0;
    }
    let floor = if shown { 0 } else { 1 };
    let until_due = app_deadline.map(|d| d.saturating_sub(now).min(1000) as i32);
    let rest_left = rest_left_ms.map(|ms| ms.min(1000) as i32);
    until_due.into_iter().chain(rest_left).min().map_or(1000, |t| t.clamp(floor, 1000))
}

/// Overwrite sensitive credential bytes in place using volatile stores.
pub fn zeroize(bytes: &mut [u8]) {
    for b in bytes {
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    compiler_fence(Ordering::SeqCst);
}

fn held_off_file(dir: &Path, user: u32) -> PathBuf {
    dir.join(user.to_string())
}

/// Persist `until` (`CLOCK_BOOTTIME` ms) atomically under `dir`.
pub fn hold_off_in(dir: &Path, user: u32, until: u64) -> Result<()> {
    fs::create_dir_all(dir).with_context(|| format!("make {}", dir.display()))?;
    let (file, writing) = (held_off_file(dir, user), held_off_file(dir, user).with_extension("new"));
    fs::write(&writing, until.to_string()).with_context(|| format!("write {}", writing.display()))?;
    fs::rename(&writing, &file).with_context(|| format!("move {} over {}", writing.display(), file.display()))
}

/// Read remaining throttle milliseconds for `user` under `dir` relative to
/// `now_ms`. Trims whitespace and clears corrupt files instead of failing UI.
pub fn held_off_in(dir: &Path, user: u32, now_ms: u64) -> Result<Option<u64>> {
    let file = held_off_file(dir, user);
    let kept = match fs::read_to_string(&file) {
        Ok(kept) => kept,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("read {}", file.display())),
    };
    let Ok(until) = kept.trim().parse::<u64>() else {
        let _ = skyward_sys::kmsg(&format!("clearing corrupt throttle file {} ({kept:?})", file.display()));
        let _ = fs::remove_file(&file);
        return Ok(None);
    };
    Ok(until.checked_sub(now_ms).filter(|left| *left > 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn otg_host_to_peripheral_edge_restores_gadget_only_on_exit_in_recovery() {
        let mut was_host = false;
        assert!(!should_restore_usb_gadget(&mut was_host, false, false, false));
        // Entering host mode does not trigger peripheral restore.
        assert!(!should_restore_usb_gadget(&mut was_host, true, false, false));
        assert!(was_host);
        // Staying in host mode does not trigger restore.
        assert!(!should_restore_usb_gadget(&mut was_host, true, false, false));
        // Unplugging (true -> false) triggers restore in normal recovery.
        assert!(should_restore_usb_gadget(&mut was_host, false, false, false));
        assert!(!was_host);
        // Subsequent peripheral ticks do not re-trigger.
        assert!(!should_restore_usb_gadget(&mut was_host, false, false, false));

        // Fastboot and sideload suppress peripheral restore on host exit.
        was_host = true;
        assert!(!should_restore_usb_gadget(&mut was_host, false, true, false));
        was_host = true;
        assert!(!should_restore_usb_gadget(&mut was_host, false, false, true));
    }

    #[test]
    fn usb_gadget_rebind_recovers_late_udc_with_cooldown_and_restores_after_otg() {
        let mut was_host = false;
        let mut last_rebind = None;

        // No UDC yet: do not attempt rebind.
        assert_eq!(
            should_rebind_usb_gadget(&mut was_host, false, false, false, true, false, false, 1000, &mut last_rebind),
            UsbGadgetAction::None
        );

        // UDC appears while gadget UDC is still empty: rebind once, then cool down.
        assert_eq!(
            should_rebind_usb_gadget(&mut was_host, false, false, false, true, true, false, 1500, &mut last_rebind),
            UsbGadgetAction::RebindUnbound
        );
        assert_eq!(last_rebind, Some(1500));
        assert_eq!(
            should_rebind_usb_gadget(
                &mut was_host,
                false,
                false,
                false,
                true,
                true,
                false,
                1500 + USB_REBIND_COOLDOWN_MS - 1,
                &mut last_rebind,
            ),
            UsbGadgetAction::None
        );
        assert_eq!(
            should_rebind_usb_gadget(
                &mut was_host,
                false,
                false,
                false,
                true,
                true,
                false,
                1500 + USB_REBIND_COOLDOWN_MS,
                &mut last_rebind,
            ),
            UsbGadgetAction::RebindUnbound
        );

        // Once bound, no further rebinds occur.
        assert_eq!(
            should_rebind_usb_gadget(&mut was_host, false, false, false, true, true, true, 9000, &mut last_rebind),
            UsbGadgetAction::None
        );

        // Entering host mode suppresses rebind; exiting host mode immediately restores
        // even if within the cooldown window and even if UDC hasn't recreated yet.
        assert_eq!(
            should_rebind_usb_gadget(&mut was_host, true, false, false, true, false, false, 9100, &mut last_rebind),
            UsbGadgetAction::None
        );
        assert_eq!(
            should_rebind_usb_gadget(&mut was_host, false, false, false, true, false, false, 9200, &mut last_rebind),
            UsbGadgetAction::RestoreAfterHost
        );
        assert_eq!(last_rebind, Some(9200));

        // Disabled resting config, fastboot, and sideload suppress all actions.
        assert_eq!(
            should_rebind_usb_gadget(&mut was_host, false, false, false, false, true, false, 20_000, &mut last_rebind),
            UsbGadgetAction::None
        );
        assert_eq!(
            should_rebind_usb_gadget(&mut was_host, false, true, false, true, true, false, 20_000, &mut last_rebind),
            UsbGadgetAction::None
        );
        assert_eq!(
            should_rebind_usb_gadget(&mut was_host, false, false, true, true, true, false, 20_000, &mut last_rebind),
            UsbGadgetAction::None
        );
    }

    #[test]
    fn busy_worker_guard_rejects_format_data_when_any_worker_is_active() {
        let idle = ActiveWorkers::default();
        assert!(!idle.any_storage_busy());
        for active in [
            ActiveWorkers { installer: true, ..idle },
            ActiveWorkers { eraser: true, ..idle },
            ActiveWorkers { backuper: true, ..idle },
            ActiveWorkers { part_worker: true, ..idle },
            ActiveWorkers { file_worker: true, ..idle },
            ActiveWorkers { relabeler: true, ..idle },
            ActiveWorkers { merger: true, ..idle },
            ActiveWorkers { ksu_worker: true, ..idle },
            ActiveWorkers { downloader: true, ..idle },
            ActiveWorkers { skyward_updater: true, ..idle },
            ActiveWorkers { systems_busy: true, ..idle },
        ] {
            assert!(active.any_storage_busy(), "{active:?} must block concurrent storage/format work");
        }
    }

    #[test]
    fn auto_ksu_selection_skips_when_disabled_or_lkm_missing_and_deduplicates_slots() {
        assert!(select_auto_ksu_slots(false, true, &[Slot::A]).is_empty());
        assert!(select_auto_ksu_slots(true, false, &[Slot::A, Slot::B]).is_empty());
        assert_eq!(select_auto_ksu_slots(true, true, &[Slot::A, Slot::B, Slot::A]), vec![Slot::A, Slot::B]);
    }

    #[test]
    fn multi_slot_auto_ksu_note_aggregates_all_slots_in_each_locale() {
        assert_eq!(summarize_auto_ksu(TextLocale::En, &[]), (None, false));
        let results = vec![
            AutoKsuSlotResult::Patched { partition: "boot_a".into(), lkm: "kernelsu.ko".into() },
            AutoKsuSlotResult::AlreadyInstalled { partition: "boot_b".into() },
        ];
        let (en, failed) = summarize_auto_ksu(TextLocale::En, &results);
        let en = en.unwrap();
        assert!(!failed, "patched + already-installed has no failure");
        assert!(en.contains("boot_a") && en.contains("boot_b") && en.contains(" · "), "{en}");
        let (hans, failed) = summarize_auto_ksu(TextLocale::Hans, &results);
        let hans = hans.unwrap();
        assert!(!failed);
        assert!(hans.contains("已自动修补 boot_a") && hans.contains("boot_b 已含 KernelSU"), "{hans}");

        let mixed = vec![
            AutoKsuSlotResult::Failed { slot: Slot::A, err: "io error".into() },
            AutoKsuSlotResult::Patched { partition: "boot_b".into(), lkm: "kernelsu.ko".into() },
        ];
        let (hant, failed) = summarize_auto_ksu(TextLocale::Hant, &mixed);
        let hant = hant.unwrap();
        assert!(failed, "any failed slot marks auto_ksu_failed");
        assert!(hant.contains("boot_a 自動修補失敗: io error") && hant.contains("已自動修補 boot_b"), "{hant}");
    }

    #[test]
    fn manual_ksu_result_formats_success_and_error_in_every_locale() {
        assert_eq!(
            format_manual_ksu_result(TextLocale::Hans, Ok(("boot_a", "kernelsu.ko"))),
            Ok("KernelSU (kernelsu.ko) 已修补刷入 boot_a".into())
        );
        assert_eq!(
            format_manual_ksu_result(TextLocale::Hant, Ok(("boot_b", "kernelsu.ko"))),
            Ok("KernelSU (kernelsu.ko) 已修補刷入 boot_b".into())
        );
        assert_eq!(
            format_manual_ksu_result(TextLocale::En, Ok(("init_boot_a", "kernelsu.ko"))),
            Ok("KernelSU (kernelsu.ko) patched into init_boot_a".into())
        );
        assert_eq!(
            format_manual_ksu_result(TextLocale::Hans, Err("ENOSPC")),
            Err("KernelSU 修补失败: ENOSPC".into())
        );
        assert_eq!(
            format_manual_ksu_result(TextLocale::Hant, Err("ENOSPC")),
            Err("KernelSU 修補失敗: ENOSPC".into())
        );
        assert_eq!(
            format_manual_ksu_result(TextLocale::En, Err("ENOSPC")),
            Err("KernelSU patch failed: ENOSPC".into())
        );
    }

    #[test]
    fn poll_timeout_clamps_distant_u64_deadlines_without_wrapping_negative() {
        let now = 10_000u64;
        let far = now + i32::MAX as u64 + 5000;
        assert_eq!(poll_timeout_ms(false, false, Some(far), now, None), 1000);
        assert_eq!(poll_timeout_ms(false, true, Some(far), now, None), 1000);
        assert_eq!(poll_timeout_ms(false, false, Some(now), now, None), 1);
        assert_eq!(poll_timeout_ms(false, true, Some(now), now, None), 0);
        assert_eq!(poll_timeout_ms(true, false, Some(far), now, None), 0);
        assert_eq!(poll_timeout_ms(false, false, None, now, Some(u128::MAX)), 1000);
        assert_eq!(poll_timeout_ms(false, false, None, now, Some(250)), 250);
    }

    #[test]
    fn held_off_uses_devtmpfs_handles_whitespace_and_corruption_and_zeroizes() {
        assert!(HELD_OFF_DIR.starts_with("/dev/"), "throttle file must live on devtmpfs");
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(held_off_in(dir.path(), 0, 1000).unwrap(), None);

        hold_off_in(dir.path(), 0, 5000).unwrap();
        assert_eq!(held_off_in(dir.path(), 0, 1000).unwrap(), Some(4000));
        assert_eq!(held_off_in(dir.path(), 0, 5000).unwrap(), None);
        assert_eq!(held_off_in(dir.path(), 0, 6000).unwrap(), None);

        fs::write(held_off_file(dir.path(), 10), " 9500\n").unwrap();
        assert_eq!(held_off_in(dir.path(), 10, 9000).unwrap(), Some(500));

        fs::write(held_off_file(dir.path(), 11), "corrupt\n").unwrap();
        assert_eq!(held_off_in(dir.path(), 11, 9000).unwrap(), None);
        assert!(!held_off_file(dir.path(), 11).exists());

        let mut secret = b"pin-1234".to_vec();
        zeroize(&mut secret);
        assert_eq!(secret, vec![0u8; 8]);
    }

    fn drive(disk: &str, parts: &[(&str, u64)]) -> Drive {
        Drive {
            disk: disk.into(),
            bytes: parts.iter().map(|(_, b)| *b).sum::<u64>().max(1 << 30),
            parts: parts.iter().map(|(n, b)| ((*n).into(), *b)).collect(),
        }
    }

    #[test]
    fn reconcile_usb_drives_detects_late_partitions_multi_disk_and_busy_deferral() {
        let mut pending = None;
        let sdg_one = vec![drive("sdg", &[("sdg1", 10 << 30)])];
        let sdg_two = vec![drive("sdg", &[("sdg1", 10 << 30), ("sdg2", 20 << 30)])];
        let two_disks = vec![
            drive("sdg", &[("sdg1", 10 << 30), ("sdg2", 20 << 30)]),
            drive("sdh", &[("sdh1", 32 << 30)]),
        ];

        // First poll seeds pending; second identical poll mounts.
        assert_eq!(reconcile_usb_drives(None, &mut pending, sdg_one.clone(), false), UsbWatchAction::NoChange);
        assert_eq!(reconcile_usb_drives(None, &mut pending, sdg_one.clone(), false), UsbWatchAction::Mount(sdg_one.clone()));

        // Steady state does nothing.
        assert_eq!(reconcile_usb_drives(Some(&sdg_one), &mut pending, sdg_one.clone(), false), UsbWatchAction::NoChange);

        // Late-arriving partition sdg2 is detected and remounts after 1-tick settle.
        assert_eq!(reconcile_usb_drives(Some(&sdg_one), &mut pending, sdg_two.clone(), false), UsbWatchAction::NoChange);
        assert_eq!(reconcile_usb_drives(Some(&sdg_one), &mut pending, sdg_two.clone(), false), UsbWatchAction::Mount(sdg_two.clone()));

        // Second disk arriving while busy is deferred until idle.
        assert_eq!(reconcile_usb_drives(Some(&sdg_two), &mut pending, two_disks.clone(), true), UsbWatchAction::NoChange);
        assert_eq!(reconcile_usb_drives(Some(&sdg_two), &mut pending, two_disks.clone(), true), UsbWatchAction::NoChange);
        assert_eq!(reconcile_usb_drives(Some(&sdg_two), &mut pending, two_disks.clone(), false), UsbWatchAction::NoChange);
        assert_eq!(reconcile_usb_drives(Some(&sdg_two), &mut pending, two_disks.clone(), false), UsbWatchAction::Mount(two_disks.clone()));

        // Partial unplug settles to remaining disk; full unplug fires immediately even if busy.
        assert_eq!(reconcile_usb_drives(Some(&two_disks), &mut pending, sdg_two.clone(), true), UsbWatchAction::NoChange);
        assert_eq!(reconcile_usb_drives(Some(&two_disks), &mut pending, sdg_two.clone(), true), UsbWatchAction::Mount(sdg_two.clone()));
        assert_eq!(reconcile_usb_drives(Some(&sdg_two), &mut pending, Vec::new(), true), UsbWatchAction::Unplug);
        assert_eq!(reconcile_usb_drives(None, &mut pending, Vec::new(), false), UsbWatchAction::NoChange);
    }

    #[test]
    fn usb_backup_folder_resolution_and_mountpoint_lookup_handle_multi_partition() {
        use skyward_block::usb::MountedFs;

        let p1 = MountedPart {
            disk: "sdg".into(),
            part: "sdg1".into(),
            dev: PathBuf::from("/dev/block/sdg1"),
            mountpoint: PathBuf::from("/mnt/usb/sdg1"),
            fs: MountedFs::Kernel { fs: "vfat", ro_options: "utf8".into() },
            bytes: 4 << 30,
        };
        let p2 = MountedPart {
            disk: "sdg".into(),
            part: "sdg10".into(),
            dev: PathBuf::from("/dev/block/sdg10"),
            mountpoint: PathBuf::from("/mnt/usb/sdg10"),
            fs: MountedFs::Ntfs3g { bin: PathBuf::from("/system/bin/ntfs-3g") },
            bytes: 64 << 30,
        };
        let mount = UsbMount {
            root: PathBuf::from("/mnt/usb"),
            parts: vec![p1.clone(), p2.clone()],
            skipped: Vec::new(),
            container_tmpfs: true,
        };

        assert_eq!(
            resolve_usb_backup_folder(Path::new("/mnt/usb"), Some(&mount), "Skyward/backups", "sdg10/20261226-105000"),
            PathBuf::from("/mnt/usb/sdg10/Skyward/backups/20261226-105000")
        );
        assert_eq!(
            resolve_usb_backup_folder(Path::new("/mnt/usb"), None, "Skyward/backups", "20261226-105000"),
            PathBuf::from("/mnt/usb/Skyward/backups/20261226-105000")
        );

        let parts = usb_parts_for_paths(
            &mount,
            &[
                PathBuf::from("/sdcard/foo.zip"),
                PathBuf::from("/mnt/usb"),
                PathBuf::from("/mnt/usb/sdg10/a.zip"),
                PathBuf::from("/mnt/usb/sdg10/b.zip"),
                PathBuf::from("/mnt/usb/sdg1/c.zip"),
            ],
        );
        assert_eq!(parts, vec![p2, p1], "deduplicates repeated partition and ignores non-USB/container paths");
    }
}
