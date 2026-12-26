#[path = "ui_workers.rs"]
mod workers;

use crate::backup;
use crate::decrypt::{self, Decryptor};
use crate::filework;
use crate::haptics::Haptics;
use crate::input::{monotonic_ms, Event, Inputs};
use crate::merge;
use crate::partwork;
use crate::pty;
use crate::readings::{Reading, Readings};
use crate::runtime_logic::{
    reconcile_usb_drives, resolve_usb_backup_folder, usb_parts_for_paths, UsbWatchAction,
};
use crate::secure;
use crate::services;
use crate::settings;
use crate::systems;
use crate::updates;
use crate::wipe::{self, Eraser, Measurer, Step};
use crate::wlan;
use anyhow::{anyhow, ensure, Context, Result};
use skyward_block::fsck::Fixed;
use skyward_block::{fstab, mount, probe};
use skyward_config::{DeviceConfig, Service};
use skyward_crypto::data::{Closed, Opened};
use skyward_install::asked::{self, Needs};
use skyward_install::{Detach, Installer, Options};
use skyward_sys::bcb::{self, Keeps, Work, REFORMATS};
use skyward_sys::control::{Control, Request};
use skyward_sys::Power;
use skyward_files::Ownership;
use skyward_block::usb::{self, Drive, UsbMount};
use skyward_net::download;
use skyward_net::http::Servers;
use skyward_net::release::{Installed, Release};
use skyward_net::saved::SavedNetworks;
use skyward_net::wlan::{Stage as Joining, Wlan};
use skyward_sys::sleep::{Sleeper, Slept};
use skyward_sys::uevent;
use skyward_systems::Who;
use skyward_ui::app::{
    App, Asked, BackupEnd, BackupEntry, BackupRefusal, ClashChoice, Data, Effect, EraseStop,
    FileKind, FileRow, FolderRefused, FsRow, Have, Held, ItemEnd, JobEnd, Keep, Keys, LeftOut,
    LeftOutWhy, Log, LogSources, Missing, Part, PartKind, PartStop, Place, Screen, Shot, Target,
    UsbDrive, UsbLink, Wipe, DATA_PARTITION, DOWNLOADS, USB_DRIVE,
};
use skyward_ui::fmt::TimeZone;
use skyward_ui::settings::{Keeper, Kept};
use skyward_ui::surface::kms::KmsSurface;
use skyward_ui::{Canvas, Fonts, Lang, Surface};
use skyward_vab::Standing;
use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use workers::{refresh_fstab_ui_state, refresh_ksu_meta};

const USB_TIMEOUT: Duration = Duration::from_secs(5);

const LEAVE_AFTER_MS: u64 = 1500;

const TOUCH_WAIT: Duration = Duration::from_secs(5);

const REST: Duration = Duration::from_secs(5);

const TMP_LOGS: &str = "/metadata/ota/skyward/run/logs";
const STORAGE_LOGS: &str = "Skyward/logs";

const SCREENSHOTS: &str = "DCIM/Screenshots";
const HELD_SCREENSHOTS: &str = "/metadata/ota/skyward/run/screenshots";

struct Backlight {
    path: PathBuf,
    bl_power: Option<PathBuf>,
    top: u32,
    level: u32,
    lit: bool,
}

impl Backlight {
    fn open(marble: bool) -> Result<Self> {
        let mut dirs: Vec<PathBuf> = fs::read_dir("/sys/class/backlight")
            .context("read /sys/class/backlight")?
            .map(|e| e.map(|e| e.path()))
            .collect::<std::io::Result<_>>()?;
        dirs.sort();
        let dir = dirs
            .iter()
            .find(|d| d.file_name().is_some_and(|n| n == "panel0-backlight"))
            .or(dirs.first())
            .ok_or_else(|| anyhow!("no backlight device"))?
            .clone();
        let read = |name: &str| -> Result<u32> {
            fs::read_to_string(dir.join(name))
                .with_context(|| format!("read {}/{name}", dir.display()))?
                .trim()
                .parse()
                .with_context(|| format!("parse {name}"))
        };
        let max = read("max_brightness")?;
        let top = match normal_max(max, marble) {
            Ok(top) => top,
            Err(e) if marble && max > 0 => {
                let _ = skyward_sys::kmsg(&format!("panel DT unavailable, using conservative brightness limit: {e:#}"));
                (max / 2).max(1)
            }
            Err(e) => return Err(e),
        };
        let level = read("brightness")?;
        let bl_power = dir.join("bl_power");
        let bl_power = bl_power.exists().then_some(bl_power);
        Ok(Backlight { path: dir.join("brightness"), bl_power, top, level, lit: level > 0 })
    }

    fn show(&mut self, level: Option<f32>, force_wake: bool) -> Result<()> {
        let raw = level.map_or(0, |v| ((v.clamp(0.0, 1.0) * self.top as f32).round() as u32).max(1));
        let prev = self.level;
        crate::wake::write_backlight_sysfs(
            &self.path,
            self.bl_power.as_deref(),
            raw,
            &mut self.lit,
            &mut self.level,
            force_wake,
        )
        .with_context(|| format!("write {}", self.path.display()))?;
        if force_wake || raw != prev {
            eprintln!("backlight {raw} (wake={force_wake})");
        }
        Ok(())
    }
}

const NORMAL_MAX: [(&str, &str); 3] = [
    ("mi,normal-max-brightness-clone", "mi,max-brightness-clone"),
    ("mi,max-brightness-normal", "qcom,mdss-dsi-bl-max-level"),
    ("mi,mdss-dsi-fac-bl-max-level", "qcom,mdss-dsi-bl-max-level"),
];

fn normal_max(max: u32, marble: bool) -> Result<u32> {
    ensure!(max > 0, "the backlight reports no usable brightness range");
    let param = "/sys/module/msm_drm/parameters/dsi_display0";
    let boot = fs::read_to_string(param).with_context(|| format!("read {param}"))?;
    let (name, _) = boot.trim().split_once(':').with_context(|| format!("{param} names no panel: {boot:?}"))?;
    let soc = Path::new("/proc/device-tree/soc");
    let node = fs::read_dir(soc)
        .with_context(|| format!("read {}", soc.display()))?
        .map(|e| e.map(|e| e.path().join(name)))
        .collect::<std::io::Result<Vec<_>>>()?
        .into_iter()
        .find(|p| p.is_dir())
        .ok_or_else(|| anyhow!("panel {name} is not in the device tree"))?;
    let cell = |prop: &str| -> Result<u32> {
        let path = node.join(prop);
        let bytes = fs::read(&path).with_context(|| format!("read {}", path.display()))?;
        let cell: [u8; 4] = bytes.as_slice().try_into().map_err(|_| anyhow!("{} is not one cell", path.display()))?;
        Ok(u32::from_be_bytes(cell))
    };
    let Some((normal, full)) = NORMAL_MAX.iter().find(|(normal, _)| node.join(normal).exists()) else {
        ensure!(marble, "panel {name} gives no supported normal maximum");
        let normal = cell("qcom,mdss-brightness-max-level")?;
        let hardware = cell("qcom,mdss-dsi-bl-max-level")?;
        ensure!(normal > 0 && hardware > 0, "panel {name} gives an empty brightness range");
        return Ok(max.min(normal).min(hardware));
    };
    let (normal, full) = (cell(normal)?, cell(full)?);
    ensure!(normal > 0 && normal <= full, "panel {name}: normal maximum {normal} out of {full}");
    Ok((f64::from(max) * f64::from(normal) / f64::from(full)).round() as u32)
}

fn power(target: Target) -> Result<()> {
    skyward_sys::power(match target {
        Target::System => Power::System,
        Target::Recovery => Power::Recovery,
        Target::Fastboot => Power::Fastboot,
        Target::Bootloader => Power::Bootloader,
        Target::Edl => Power::Edl,
        Target::PowerOff => Power::Off,
    })
}

struct Transfer {
    service: skyward_mtp::Service,
    offered: bool,
    zone: TimeZone,
}

impl Transfer {
    fn start(cfg: &DeviceConfig, info: &skyward_info::DeviceInfo, zone: &TimeZone) -> Result<Transfer> {
        let device = skyward_mtp::Device {
            manufacturer: cfg.device.brand.clone(),
            model: info.model.clone(),
            version: format!("Skyward {}", skyward_info::VERSION),
            serial: skyward_sys::prop("ro.serialno").unwrap_or_default(),
            name: info.model.clone(),
            battery: Box::new(|| skyward_info::battery_now().ok().flatten().map(|b| b.level)),
        };
        let service = skyward_mtp::Service::start(device, zone.clone())?;
        skyward_sys::usb::set_mtp(true);
        Ok(Transfer { service, offered: false, zone: zone.clone() })
    }

    fn offer(&mut self, offer: bool, lang: Lang) -> Result<()> {
        if offer != self.offered {
            let description = skyward_ui::fmt::storage_name(lang).into();
            let storage = offer.then(|| skyward_mtp::Storage { top: PathBuf::from(skyward_crypto::data::SDCARD), description });
            self.service.offer(storage)?;
            self.offered = offer;
        }
        Ok(())
    }

    fn stop(self, rests: bool) -> Result<()> {
        skyward_sys::usb::set_mtp(false);
        let switched = if rests { skyward_sys::usb::switch(skyward_sys::usb::resting(), USB_TIMEOUT) } else { Ok(()) };
        let stopped = self.service.stop();
        switched.and(stopped)
    }
}

fn withhold(transfer: &mut Option<Transfer>, app: &mut App, now: u64) -> Result<bool> {
    let Some(t) = transfer else { return Ok(true) };
    match t.offer(false, app.state.lang) {
        Ok(()) => Ok(true),
        Err(e) => {
            skyward_sys::kmsg(&format!("file transfer kept internal storage: {e:#}"))?;
            app.report(&skyward_ui::fmt::transfer_kept(app.state.lang, &format!("{e:#}")), now);
            Ok(false)
        }
    }
}

fn fastboot_status() -> Result<(bool, UsbLink)> {
    let running = skyward_sys::prop("init.svc.fastbootd").as_deref() == Some("running");
    Ok((running, usb_link()?))
}

fn plug(app: &mut App, was: &Option<skyward_info::Battery>, is: &Option<skyward_info::Battery>, now: u64) -> Result<()> {
    let plugged = |b: &Option<skyward_info::Battery>| b.as_ref().is_some_and(|b| b.plugged);
    if plugged(was) != plugged(is) {
        skyward_sys::kmsg(if plugged(is) { "a charger or a computer powers the phone" } else { "the phone runs on its battery" })?;
        app.plugged(now, plugged(is));
    }
    Ok(())
}

#[derive(Default)]
struct Untaken {
    battery: skyward_sys::ToldOnce,
    details: skyward_sys::ToldOnce,
}

fn untaken(told: &mut skyward_sys::ToldOnce, what: &str, why: Option<&anyhow::Error>) -> Result<()> {
    let why = why.map(|e| format!("{e:#}"));
    if told.untold(why.as_deref()) {
        skyward_sys::kmsg(&format!("{what} could not be read, and the pages keep what they have: {}", why.unwrap_or_default()))?;
    }
    Ok(())
}

fn read_details(cfg: &DeviceConfig, info: &mut skyward_info::DeviceInfo, told: &mut skyward_sys::ToldOnce, app: &mut App) -> Result<()> {
    let read = skyward_info::collect(cfg);
    untaken(told, "the phone's details", read.as_ref().err())?;
    if let Ok(read) = read {
        *info = read;
        app.came(Missing::Details);
    }
    Ok(())
}

fn usb_link() -> Result<UsbLink> {
    let controller = skyward_sys::prop("sys.usb.controller").context("init names no USB controller")?;
    let path = Path::new("/sys/class/udc").join(controller).join("state");
    let state = fs::read_to_string(&path).unwrap_or_default();
    Ok(match state.trim() {
        "configured" => UsbLink::Connected,
        "not attached" => UsbLink::Unplugged,
        "" => UsbLink::Unplugged,
        _ => UsbLink::Connecting,
    })
}

fn asked(request: &bcb::Request) -> Asked {
    Asked {
        reason: request.reason.clone(),
        shutdown_after: request.shutdown_after,
        unhandled: match &request.work {
            Work::Unsupported(what) => Some(what.clone()),
            _ => None,
        },
    }
}

fn list(app: &mut App, folder: String) -> Result<()> {
    let files = read_folder(Path::new(&folder)).map_err(|e| format!("{e:#}"));
    app.set_files(folder, files, unix_now()?);
    Ok(())
}

fn list_place(app: &mut App, place: Place, folder: String) -> Result<()> {
    let files = read_folder(&in_place(place, &folder)).map_err(|e| format!("{e:#}"));
    app.set_place(place, folder, files, unix_now()?);
    Ok(())
}

fn in_place(place: Place, path: &str) -> PathBuf {
    let top = match place {
        Place::Storage => Path::new(skyward_crypto::data::SDCARD),
        Place::UsbDrive => Path::new(USB_DRIVE),
    };
    if path.is_empty() {
        top.to_path_buf()
    } else {
        top.join(path)
    }
}

const LOGCAT: &str = "/system/bin/logcat";

const KEPT_RECORDS: &str = "pstore";

fn log_sources() -> Result<LogSources> {
    let system = skyward_sys::prop("init.svc.logd").as_deref() == Some("running") && Path::new(LOGCAT).exists();
    Ok(LogSources { system, kept: kept_records()?.len() })
}

fn kept_records() -> Result<Vec<PathBuf>> {
    let at = Path::new(skyward_info::PSTORE);
    if !at.is_dir() {
        return Ok(Vec::new());
    }
    if !mount::is_mount_point(at)? {
        mount::mount(Path::new("pstore"), at, "pstore", &["ro", "nodev", "noexec", "nosuid"].map(String::from))?;
    }
    skyward_info::kept_records(at)
}

fn logcat() -> Result<Vec<u8>> {
    let out = std::process::Command::new(LOGCAT)
        .args(["-d", "-b", "main,system,crash", "-v", "threadtime", "-v", "year", "-v", "zone"])
        .output()
        .with_context(|| format!("run {LOGCAT}"))?;
    ensure!(out.status.success(), "{LOGCAT} ended with {}: {}", out.status, String::from_utf8_lossy(&out.stderr).trim());
    Ok(out.stdout)
}

fn export_logs(logs: &[Log], device: &str, into: &Path, zone: &TimeZone) -> Result<PathBuf> {
    let there = into.ancestors().find(|p| p.exists()).context("the root is always there")?;
    let ownership = ownership(there)?;
    let folder = into.join(skyward_ui::fmt::stamp(unix_now()?, zone));
    skyward_files::make_folders(&folder, ownership)?;
    let save = |name: &Path, contents: &[u8]| -> Result<()> {
        let path = folder.join(name);
        let mut file = skyward_files::make_file(&path, ownership)?;
        file.write_all(contents).with_context(|| format!("write {}", path.display()))?;
        file.sync_all().with_context(|| format!("write {}", path.display()))
    };
    save(Path::new("device.txt"), device.as_bytes())?;
    for log in logs {
        match log {
            Log::Recovery => {
                save(Path::new("recovery.log"), &skyward_sys::recovery_log().context("read the Recovery log")?)?;
                for (name, path) in [("update_engine.log", skyward_install::ENGINE_LOG), ("install-script.log", skyward_install::SCRIPT_LOG)] {
                    match fs::read(path) {
                        Ok(log) => save(Path::new(name), &log)?,
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => return Err(e).with_context(|| format!("read {path}")),
                    }
                }
            }
            Log::Kernel => save(Path::new("kernel.log"), skyward_sys::kernel_log()?.as_bytes())?,
            Log::System => save(Path::new("logcat.log"), &logcat()?)?,
            Log::LastStart => {
                let records = kept_records()?;
                if !records.is_empty() {
                    skyward_files::make_folders(&folder.join(KEPT_RECORDS), ownership)?;
                }
                for record in records {
                    let name = record.file_name().context("a record has a name")?;
                    let kept = fs::read(&record).with_context(|| format!("read {}", record.display()))?;
                    save(&Path::new(KEPT_RECORDS).join(name), &kept)?;
                }
            }
        }
    }
    Ok(folder)
}

fn save_screenshot(frame: &Canvas, storage: bool, zone: &TimeZone) -> Result<Shot> {
    let (folder, shot) = match storage {
        true => (Path::new(skyward_crypto::data::SDCARD).join(SCREENSHOTS), Shot::Album),
        false => (PathBuf::from(HELD_SCREENSHOTS), Shot::Held),
    };
    let there = folder.ancestors().find(|p| p.exists()).context("the root is always there")?;
    let ownership = ownership(there)?;
    skyward_files::make_folders(&folder, ownership)?;
    let path = folder.join(skyward_ui::fmt::screenshot_name(unix_ms_now()?, zone));
    let file = skyward_files::make_file(&path, ownership)?;
    let mut out = std::io::BufWriter::new(&file);
    frame.write_png(&mut out).with_context(|| format!("write {}", path.display()))?;
    out.flush().with_context(|| format!("write {}", path.display()))?;
    drop(out);
    file.sync_all().with_context(|| format!("write {}", path.display()))?;
    skyward_sys::kmsg(&format!("screenshot saved as {}", path.display()))?;
    Ok(shot)
}

fn keep_held_screenshots() -> Result<()> {
    let held = Path::new(HELD_SCREENSHOTS);
    let shots = match fs::read_dir(held) {
        Ok(entries) => entries.map(|e| e.map(|e| e.path())).collect::<std::io::Result<Vec<_>>>().with_context(|| format!("read {}", held.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("read {}", held.display())),
    };
    if shots.is_empty() {
        return Ok(());
    }
    let album = Path::new(skyward_crypto::data::SDCARD).join(SCREENSHOTS);
    let there = album.ancestors().find(|p| p.exists()).context("the root is always there")?;
    let ownership = ownership(there)?;
    skyward_files::make_folders(&album, ownership)?;
    let stop = std::sync::atomic::AtomicBool::new(false);
    skyward_files::move_into(&shots, &album, skyward_files::Clash::KeepBoth, ownership, &stop, &mut |_| {})?;
    skyward_sys::kmsg(&format!("{} screenshots held in {} moved into {}", shots.len(), held.display(), album.display()))
}

fn backups_in(place: Place) -> PathBuf {
    in_place(place, skyward_backup::FOLDER)
}

fn backups_in_folder(place: Place, folder: &Path, prefix: Option<&str>) -> Result<Vec<BackupEntry>> {
    let entries = match fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("read {}", folder.display())),
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry.with_context(|| format!("read {}", folder.display()))?;
        let stamp = entry.file_name().to_string_lossy().into_owned();
        if stamp.starts_with('.') || !entry.file_type().with_context(|| format!("look at {}", entry.path().display()))?.is_dir() {
            continue;
        }
        let name = match prefix {
            Some(part) => format!("{part}/{stamp}"),
            None => stamp,
        };
        let held = skyward_backup::Manifest::read(&entry.path()).map(|m| held(&m)).map_err(|e| format!("{e:#}"));
        found.push(BackupEntry { place, name, held });
    }
    Ok(found)
}

fn backups_at(place: Place, usb_mount: Option<&UsbMount>) -> Result<Vec<BackupEntry>> {
    if place == Place::Storage {
        return backups_in_folder(Place::Storage, &backups_in(Place::Storage), None);
    }
    let mut found = Vec::new();
    if let Some(mount) = usb_mount {
        if mount.container_tmpfs {
            for part in &mount.parts {
                let folder = part.mountpoint.join(skyward_backup::FOLDER);
                found.extend(backups_in_folder(Place::UsbDrive, &folder, Some(&part.part))?);
            }
        } else {
            let folder = mount.root.join(skyward_backup::FOLDER);
            found.extend(backups_in_folder(Place::UsbDrive, &folder, None)?);
        }
        return Ok(found);
    }
    // Defensive fallback if /mnt/usb was mounted outside UsbMount: scan both
    // /mnt/usb/Skyward/backups and /mnt/usb/*/Skyward/backups.
    found.extend(backups_in_folder(Place::UsbDrive, &backups_in(Place::UsbDrive), None)?);
    if let Ok(entries) = fs::read_dir(USB_DRIVE) {
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                let part = entry.file_name().to_string_lossy().into_owned();
                if !part.starts_with('.') && part != "Skyward" {
                    let folder = entry.path().join(skyward_backup::FOLDER);
                    found.extend(backups_in_folder(Place::UsbDrive, &folder, Some(&part))?);
                }
            }
        }
    }
    Ok(found)
}

fn held(m: &skyward_backup::Manifest) -> Held {
    Held {
        made: m.made,
        name: m.name.as_deref().and_then(skyward_backup::label),
        note: m.note.as_deref().and_then(skyward_backup::label),
        size: m.size(),
        parts: m.parts(),
        device: m.device.clone(),
        system: m.system.clone(),
        slot: skyward_vab::Slot::from_suffix(&m.slot),
        left_out: left_out(backup::unread(m)),
    }
}

fn find_backups(app: &mut App, usb_mount: Option<&UsbMount>, storage: bool, usb: bool, now: u64) {
    let mut found = Vec::new();
    for (place, look) in [(Place::Storage, storage), (Place::UsbDrive, usb)] {
        if look {
            match backups_at(place, usb_mount) {
                Ok(mut there) => found.append(&mut there),
                Err(e) => app.report(&format!("{e:#}"), now),
            }
        }
    }
    app.set_backups(found);
}

fn with_usb_writable<T>(usb_mount: Option<&UsbMount>, target: &Path, work: impl FnOnce() -> Result<T>) -> Result<T> {
    let Some(part) = usb_mount.and_then(|m| m.part_for_path(target)) else {
        return work();
    };
    part.set_writable(true)?;
    let done = work();
    unsafe { libc::sync() };
    let read_only = part.set_writable(false);
    let value = done?;
    read_only?;
    Ok(value)
}

fn change_backups(place: Place, usb_mount: Option<&UsbMount>, folder: &Path, change: impl FnOnce() -> Result<()>) -> Result<()> {
    if place == Place::UsbDrive {
        with_usb_writable(usb_mount, folder, change)
    } else {
        change()
    }
}

fn delete_backup(place: Place, usb_mount: Option<&UsbMount>, folder: &Path) -> Result<()> {
    change_backups(place, usb_mount, folder, || fs::remove_dir_all(folder).with_context(|| format!("delete {}", folder.display())))
}

fn name_backup(place: Place, usb_mount: Option<&UsbMount>, folder: &Path, name: Option<&str>, note: Option<&str>) -> Result<()> {
    change_backups(place, usb_mount, folder, || {
        let manifest = skyward_backup::Manifest::call(folder, name, note)?;
        skyward_sys::kmsg(&format!("the backup in {} is called {:?}, with the note {:?}", folder.display(), manifest.name, manifest.note))
    })
}

fn left_out(unread: Vec<skyward_backup::archive::Unread>) -> Vec<LeftOut> {
    use skyward_backup::archive::Why;
    let why = |u: &skyward_backup::archive::Unread| match u.why {
        Why::NoKey => LeftOutWhy::NoKey,
        Why::Changed => LeftOutWhy::Changed,
        Why::Failed => LeftOutWhy::Failed(u.said.clone().unwrap_or_default()),
    };
    unread.iter().map(|u| LeftOut { path: u.path.clone(), why: why(u) }).collect()
}

fn backup_end(end: backup::End) -> BackupEnd {
    match end {
        backup::End::Saved { folder, unread } => BackupEnd::Saved {
            name: folder.file_name().expect("a backup's folder has a name").to_string_lossy().into_owned(),
            left_out: left_out(unread),
        },
        backup::End::Restored { unmade } => BackupEnd::Restored { unmade: unmade.iter().map(|p| p.display().to_string()).collect() },
        backup::End::Stopped => BackupEnd::Stopped,
        backup::End::Refused(refusal) => BackupEnd::Refused(match refusal {
            backup::Refusal::Room { needed, free } => BackupRefusal::Room { needed, free },
            backup::Refusal::Update(state) => BackupRefusal::Update(state),
            backup::Refusal::OtherPhone(device) => BackupRefusal::OtherPhone(device),
            backup::Refusal::Resized(name) => BackupRefusal::Resized(name),
            backup::Refusal::OlderAndroid { was, now } => BackupRefusal::OlderAndroid { was, now },
            backup::Refusal::LowCharge(low) => BackupRefusal::LowCharge { level: low.level, charging: low.charging },
        }),
        backup::End::Failed(why) => BackupEnd::Failed(why),
    }
}

fn unix_now() -> Result<i64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH).context("the clock is before 1970")?.as_secs() as i64)
}

fn unix_ms_now() -> Result<i64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH).context("the clock is before 1970")?.as_millis() as i64)
}

struct Plugged {
    drives: Vec<Drive>,
    shown: Result<UsbMount, String>,
}

enum DriveEvent {
    Changed(Option<UsbDrive>),
    Remounted(UsbDrive),
}

fn look_for_drive(
    plugged: &mut Option<Plugged>,
    seen: &mut Option<Vec<Drive>>,
    busy: bool,
) -> Result<Option<DriveEvent>> {
    let ready: Vec<Drive> = usb::drives()?.into_iter().filter(Drive::ready).collect();
    let active = plugged.as_ref().map(|p| p.drives.as_slice());
    match reconcile_usb_drives(active, seen, ready, busy) {
        UsbWatchAction::NoChange => Ok(None),
        UsbWatchAction::Unplug => {
            if let Some(old) = plugged.take() {
                let disks: Vec<&str> = old.drives.iter().map(|d| d.disk.as_str()).collect();
                if let Ok(mount) = old.shown {
                    for (point, err) in mount.unmount() {
                        let _ = skyward_sys::kmsg(&format!("unmount USB {}: {err:#}", point.display()));
                    }
                }
                let _ = skyward_sys::kmsg(&format!("USB drive {} is gone", disks.join(", ")));
            }
            Ok(Some(DriveEvent::Changed(None)))
        }
        UsbWatchAction::Mount(drives) => {
            let was_plugged = plugged.is_some();
            if let Some(old) = plugged.take()
                && let Ok(mount) = old.shown
            {
                for (point, err) in mount.unmount() {
                    let _ = skyward_sys::kmsg(&format!("unmount previous USB {}: {err:#}", point.display()));
                }
            }
            let disks: Vec<&str> = drives.iter().map(|d| d.disk.as_str()).collect();
            let shown = match usb::mount_all(&drives, Path::new(USB_DRIVE)) {
                Ok(mount) => {
                    let summary: Vec<String> = mount
                        .parts
                        .iter()
                        .map(|p| format!("{} at {} as {}", p.part, p.mountpoint.display(), p.fs.name()))
                        .collect();
                    let space_note = mount
                        .total_space()
                        .map(|s| format!(" ({} free / {} total)", s.available, s.total))
                        .unwrap_or_default();
                    let _ = skyward_sys::kmsg(&format!("USB shown: {}{space_note}", summary.join(", ")));
                    if !mount.skipped.is_empty() {
                        let _ = skyward_sys::kmsg(&format!("USB skipped partitions: {}", mount.skipped.join("; ")));
                    }
                    Ok(mount)
                }
                Err(e) => {
                    let _ = skyward_sys::kmsg(&format!("USB drive {} not shown: {e:#}", disks.join(", ")));
                    Err(format!("{e:#}"))
                }
            };
            let told = match &shown {
                Ok(_) => UsbDrive::Shown,
                Err(why) => UsbDrive::Unreadable(why.clone()),
            };
            *plugged = Some(Plugged { drives, shown });
            Ok(Some(if was_plugged {
                DriveEvent::Remounted(told)
            } else {
                DriveEvent::Changed(Some(told))
            }))
        }
    }
}

fn clash_rule(choice: ClashChoice) -> skyward_files::Clash {
    match choice {
        ClashChoice::Replace => skyward_files::Clash::Replace,
        ClashChoice::Merge => skyward_files::Clash::Merge,
        ClashChoice::Skip => skyward_files::Clash::Skip,
        ClashChoice::KeepBoth => skyward_files::Clash::KeepBoth,
    }
}

fn ownership(into: &Path) -> Result<Ownership> {
    use skyward_crypto::data;
    let at = Path::new(data::MOUNT);
    if !skyward_block::mount::is_mount_point(at)? {
        return Ok(Ownership::Kept);
    }
    let here = fs::metadata(into).with_context(|| format!("look at {}", into.display()))?;
    if here.dev() != fs::metadata(at).with_context(|| format!("look at {}", at.display()))?.dev() {
        return Ok(Ownership::Kept);
    }
    let real = fs::canonicalize(into).with_context(|| format!("find {}", into.display()))?;
    let shared = [data::SHARED_STORAGE, data::SDCARD].iter().any(|s| real.starts_with(s));
    Ok(if shared { Ownership::Shared } else { Ownership::Folder })
}

fn folder_refused(e: &anyhow::Error) -> FolderRefused {
    if e.is::<skyward_files::Taken>() {
        FolderRefused::Taken
    } else if skyward_files::read_only(e) {
        FolderRefused::ReadOnly
    } else {
        FolderRefused::Failed(format!("{e:#}"))
    }
}

fn part(step: Step) -> Part {
    match step {
        Step::Data => Part::Data,
        Step::Cache => Part::Cache,
        Step::Metadata => Part::Metadata,
        Step::AppData => Part::AppData,
        Step::Media => Part::Media,
        Step::AppCaches => Part::AppCaches,
        Step::SystemCaches => Part::SystemCaches,
        Step::Art => Part::Art,
        Step::Logs => Part::Logs,
        Step::Updates => Part::Updates,
        Step::Modules => Part::Modules,
        Step::Systems => Part::Systems,
        Step::Apps => Part::Apps,
        Step::Settings => Part::Settings,
        Step::Storage => Part::Storage,
    }
}

fn step(choice: Wipe) -> Step {
    match choice {
        Wipe::AppData => Step::AppData,
        Wipe::Media => Step::Media,
        Wipe::Modules => Step::Modules,
        Wipe::AppCaches => Step::AppCaches,
        Wipe::SystemCaches => Step::SystemCaches,
        Wipe::Art => Step::Art,
        Wipe::Cache => Step::Cache,
        Wipe::Logs => Step::Logs,
        Wipe::Updates => Step::Updates,
    }
}

fn keeps(keep: Keep) -> Keeps {
    match keep {
        Keep::Storage => Keeps::Storage,
        Keep::Backups => Keeps::Backups,
        Keep::Nothing => unreachable!("a reset that keeps nothing erases the data partition whole"),
    }
}

fn keeping_reset(app: &mut App, keep: Keep, systems: bool, asked: bool) -> Result<Eraser> {
    match wipe::reset(keeps(keep), systems) {
        Ok(reset) => {
            app.reset_started(keep, systems, asked, reset.steps().into_iter().map(part).collect());
            Eraser::start(move |tell| reset.carry_out(tell))
        }
        Err(stop) => {
            app.reset_started(keep, systems, asked, Vec::new());
            Eraser::stopped(stop)
        }
    }
}

fn erase_stop(stop: wipe::Stop) -> EraseStop {
    match stop {
        wipe::Stop::Refused(wipe::Refusal::Update(hold)) => EraseStop::Update(hold),
        wipe::Stop::Refused(wipe::Refusal::NotRebuilt) => EraseStop::NotRebuilt,
        wipe::Stop::Refused(wipe::Refusal::NoCache) => EraseStop::NoCache,
        wipe::Stop::Closed(why) => EraseStop::Closed(why),
        wipe::Stop::Locked(users) => EraseStop::Locked(users),
        wipe::Stop::Failed(step, e) => EraseStop::Failed(part(step), format!("{e:#}")),
    }
}

fn factory_reset(app: &mut App, keep_memtag_mode: bool, asked: bool, reformat: Option<String>) -> Result<Eraser> {
    match wipe::factory_reset(reformat) {
        Ok(plan) => {
            app.erase_started(true, asked, plan.steps().into_iter().map(part).collect());
            Eraser::start(move |tell| plan.carry_out(keep_memtag_mode, tell))
        }
        Err(stop) => {
            app.erase_started(true, asked, Vec::new());
            Eraser::stopped(stop)
        }
    }
}

fn rescue_wipe(app: &mut App) -> Result<Eraser> {
    app.rescue_wiping();
    match wipe::factory_reset(None) {
        Ok(plan) => Eraser::start(move |tell| plan.carry_out(false, tell)),
        Err(stop) => Eraser::stopped(stop),
    }
}

fn parts_wipe(app: &mut App, steps: Vec<Step>, logs: &[String], asked: bool, reformat: Option<String>, keep_backups: bool) -> Result<Eraser> {
    match wipe::parts(steps, logs, reformat, keep_backups) {
        Ok(parts) => {
            app.erase_started(false, asked, parts.steps().into_iter().map(part).collect());
            Eraser::start(move |tell| parts.carry_out(tell))
        }
        Err(stop) => {
            app.erase_started(false, asked, Vec::new());
            Eraser::stopped(stop)
        }
    }
}

const PANICS: [&str; 2] = ["kernel_panic", "Panic"];

pub fn panicked() -> bool {
    skyward_sys::prop("ro.boot.bootreason").is_some_and(|reason| PANICS.iter().any(|p| p.eq_ignore_ascii_case(&reason)))
}

struct Pending {
    package: asked::Asked,
    needs: Needs,
    retry: bool,
}

fn install_asked(programs: &[Service], app: &App, pending: Pending) -> Result<Installer> {
    if pending.needs == Needs::Cache {
        let cache = wipe::cache()?.context("the phone has no cache partition")?;
        let at = Path::new(&cache.mount_point);
        if !mount::is_mount_point(at)? {
            fs::create_dir_all(at).with_context(|| format!("make {}", at.display()))?;
            mount::mount_ro(Path::new(&fstab::device(&cache)?), at)?;
        }
    }
    Installer::asked(pending.package, pending.retry, detach(programs.to_vec()), install_options(app))
}

fn rescue_target(target: &str) -> (Target, bool) {
    match target {
        "bootloader" => (Target::Bootloader, false),
        "fastboot" => (Target::Fastboot, false),
        "recovery" => (Target::Recovery, false),
        "rescue" => (Target::Recovery, true),
        _ => (Target::System, false),
    }
}

fn item_end(item: partwork::Item) -> ItemEnd {
    match item {
        partwork::Item::Erased => ItemEnd::Erased,
        partwork::Item::Unshared => ItemEnd::Unshared,
        partwork::Item::NotShared(filesystem) => ItemEnd::NotShared(filesystem),
        partwork::Item::Fixed(Fixed::Clean) => ItemEnd::Clean,
        partwork::Item::Fixed(Fixed::Fixed) => ItemEnd::Fixed,
        partwork::Item::Made => ItemEnd::Made,
        partwork::Item::Fixed(Fixed::Failed) => ItemEnd::Failed(None),
        partwork::Item::Failed(why) => ItemEnd::Failed(Some(why)),
    }
}

fn part_stop(stop: partwork::Stop) -> PartStop {
    match stop {
        partwork::Stop::Refused(refusal) => PartStop::Refused(refusal),
        partwork::Stop::Unmounted(base) => PartStop::Unmounted(base),
        partwork::Stop::Failed(why) => PartStop::Failed(why),
    }
}

fn read_filesystems() -> Result<Vec<FsRow>> {
    let mut rows = Vec::new();
    for (name, point) in [(DATA_PARTITION, "/data"), ("metadata", "/metadata"), ("cache", "/cache")] {
        let entries = fstab::read(point)?;
        let Some(entry) = entries.first() else { continue };
        let device = fstab::device(entry)?;
        let size = skyward_block::size_bytes(&device)?;
        let mut listed: Vec<String> = Vec::new();
        for e in &entries {
            if REFORMATS.contains(&e.filesystem.as_str()) && !listed.contains(&e.filesystem) {
                listed.push(e.filesystem.clone());
            }
        }
        let filesystem = match name {
            DATA_PARTITION => mount::visible(Path::new(point))?.map(|v| v.filesystem),
            _ => probe::filesystem(Path::new(&device))?,
        };
        let others = match (name, &filesystem) {
            ("metadata", _) => Vec::new(),
            (_, Some(held)) => listed.into_iter().filter(|fs| fs != held).collect(),
            (_, None) if listed.len() > 1 => listed,
            (_, None) => Vec::new(),
        };
        rows.push(FsRow { name: name.to_string(), mount_point: point.to_string(), filesystem, size, others });
    }
    Ok(rows)
}

fn fs_part(name: &str) -> Result<partwork::Part> {
    if name == DATA_PARTITION {
        return Ok(partwork::Part::Data);
    }
    let point = format!("/{name}");
    let entry = fstab::read(&point)?.into_iter().next().with_context(|| format!("the phone's table has no {point}"))?;
    Ok(partwork::Part::Entry(entry))
}

enum Incoming {
    Arrived,
    Input(Event),
    Asked(Request),
    Drive(DriveEvent),
}

fn answer(request: Request, fastboot: bool) -> Vec<Effect> {
    match (request, fastboot) {
        (Request::Fastboot, false) => vec![Effect::Reboot(Target::Fastboot)],
        (Request::Recovery, true) => vec![Effect::EnterRecovery],
        _ => Vec::new(),
    }
}

fn follow_system_zone(app: &mut App, kept: Option<&str>, info: &skyward_info::DeviceInfo) -> Result<()> {
    let Some(name) = kept.or(info.time_zone.as_deref()) else { return Ok(()) };
    match app.set_system_zone(name) {
        Ok(()) => skyward_sys::kmsg(&format!("the installed system keeps the time zone {name}")),
        Err(e) => skyward_sys::kmsg(&format!("the installed system's time zone is not followed: {e:#}")),
    }
}

fn kept_time_zone() -> Result<Option<String>> {
    match skyward_info::kept_time_zone(Path::new(skyward_crypto::data::MOUNT)) {
        Ok(zone) => Ok(zone),
        Err(e) => {
            skyward_sys::kmsg(&format!("the time zone the installed system keeps was not read: {e:#}"))?;
            Ok(None)
        }
    }
}

fn log_mounted(mounted: &Opened) -> Result<()> {
    if let Some(checked) = &mounted.checked {
        skyward_sys::kmsg(&format!("the check of {} ended with {}", mounted.mapped.display(), checked.status))?;
        if checked.status != 0 {
            for line in checked.said.lines() {
                skyward_sys::kmsg(line)?;
            }
        }
    }
    skyward_sys::kmsg(&format!("{} holds {} at {}", mounted.mapped.display(), mounted.filesystem, skyward_crypto::data::MOUNT))
}

fn show_closed(app: &mut App, closed: &[Closed], now: u64) -> Result<()> {
    use skyward_crypto::user::Lock;
    skyward_sys::kmsg(&format!("the users whose own files are still closed: {:?}", closed.iter().map(|c| c.user).collect::<Vec<_>>()))?;
    for c in closed {
        if let Some(why) = &c.why {
            skyward_sys::kmsg(&format!("the files of user {} stay closed: {why}", c.user))?;
        }
    }
    let waiting = closed.iter().find(|c| !c.made_up).map(|c| {
        let keys = match c.lock {
            Lock::PATTERN => Keys::Pattern,
            Lock::PIN => Keys::Digits,
            _ => Keys::Letters,
        };
        (c.user, keys)
    });
    app.data_waiting(waiting);
    if let Some((user, _)) = waiting {
        match decrypt::held_off(user) {
            Ok(Some(left)) => app.held_off(left, now),
            Ok(None) => {}
            Err(e) => {
                let _ = skyward_sys::kmsg(&format!("throttle read for user {user} failed: {e:#}"));
            }
        }
    }
    Ok(())
}

fn read_folder(path: &Path) -> Result<Vec<FileRow>> {
    let gone = |e: &std::io::Error| e.kind() == std::io::ErrorKind::NotFound;
    let mut rows = Vec::new();
    for entry in fs::read_dir(path).with_context(|| format!("read {}", path.display()))? {
        let full = entry.with_context(|| format!("read {}", path.display()))?.path();
        let meta = match fs::symlink_metadata(&full) {
            Ok(meta) => meta,
            Err(e) if gone(&e) => continue,
            Err(e) => return Err(e).with_context(|| format!("stat {}", full.display())),
        };
        let kind = if meta.file_type().is_symlink() {
            let target = fs::read_link(&full).with_context(|| format!("read the link {}", full.display()))?;
            let folder = fs::metadata(&full).is_ok_and(|to| to.is_dir());
            FileKind::Link { target: target.to_string_lossy().into_owned(), folder }
        } else if meta.is_dir() {
            let items = match fs::read_dir(&full) {
                Ok(inside) => Some(inside.count()),
                Err(e) if gone(&e) => continue,
                Err(_) => None,
            };
            FileKind::Folder { items }
        } else if meta.is_file() {
            FileKind::File
        } else {
            FileKind::Special
        };
        let name = full.file_name().with_context(|| format!("{} has no name", full.display()))?.to_string_lossy().into_owned();
        rows.push(FileRow { name, kind, size: meta.len(), modified: meta.mtime(), mode: meta.mode(), uid: meta.uid(), gid: meta.gid() });
    }
    rows.sort_by_key(|r| (!matches!(r.kind, FileKind::Folder { .. } | FileKind::Link { folder: true, .. }), r.name.to_lowercase()));
    Ok(rows)
}

fn read_mounts(services: &[Service]) -> Result<Vec<skyward_ui::app::MountRow>> {
    use skyward_ui::app::MountRow;
    let slot = skyward_vab::current_slot()?.context("not an A/B phone")?;
    let shown = skyward_vab::mounted_partitions(slot)?;
    let holders = skyward_block::mount::holders()?;
    let props = skyward_info::installed_props(slot)?;
    let services: Vec<&Service> = services.iter().filter(|s| s.runs_on(&props)).collect();
    let mut rows = Vec::new();
    for base in skyward_vab::slot_bases(slot)? {
        let point = skyward_vab::mount_point(&base);
        let name = format!("{base}{}", slot.suffix());
        let mounted = shown.iter().find(|m| m.partition == name);
        let mut using = BTreeSet::new();
        if let Some(m) = mounted {
            using.extend(holders.get(&skyward_block::devnum(&m.device)?).into_iter().flatten().cloned());
            for s in services.iter().filter(|s| !s.oneshot && s.uses(&point)) {
                let program = Path::new(&s.path).file_name().with_context(|| format!("{} names no program", s.path))?;
                using.insert(program.to_string_lossy().into_owned());
            }
        }
        rows.push(MountRow {
            base,
            point: point.display().to_string(),
            mounted: mounted.is_some(),
            holders: using.into_iter().collect(),
        });
    }
    Ok(rows)
}

fn display_update(slot: skyward_vab::Slot) -> (Standing, Option<skyward_vab::Slot>) {
    let read = || -> Result<_> {
        let (standing, source) = skyward_vab::standing_with_source(slot)?;
        let shown = match standing {
            Standing::Waiting if !skyward_vab::snapshots_mapped(slot)? => Standing::SystemOnly,
            Standing::Merging(_) if !skyward_vab::snapshots_mapped(slot)? => Standing::SystemMerging,
            other => other,
        };
        Ok((shown, source))
    };
    read().unwrap_or_else(|err| {
        let _ = skyward_sys::kmsg(&format!("cannot inspect OTA records: {err:#}"));
        (Standing::Unknown, None)
    })
}

fn read_slots() -> Result<skyward_vab::BootSlots, String> {
    let read = || -> Result<skyward_vab::BootSlots> {
        let (binder, hardware) = (skyward_binder::driver::Binder::open()?, skyward_binder::driver::Binder::hardware()?);
        let control = skyward_vab::boot::BootControl::open(&binder, &hardware)?;
        control.slots()
    };
    read().map_err(|e| format!("{e:#}"))
}

fn set_slot(slot: skyward_vab::Slot) -> Result<skyward_vab::BootSlots, String> {
    let set = || -> Result<skyward_vab::BootSlots> {
        let state = skyward_vab::snapshot_state()?;
        ensure!(state == skyward_vab::SnapshotState::None, "an update is in flight ({state:?}), and it set the slot it needs");
        skyward_systems::install::ensure_installed()?;
        let (binder, hardware) = (skyward_binder::driver::Binder::open()?, skyward_binder::driver::Binder::hardware()?);
        let control = skyward_vab::boot::BootControl::open(&binder, &hardware)?;
        control.set_active(slot)?;
        skyward_sys::kmsg(&format!("slot {} starts next", slot.letter()))?;
        control.slots()
    };
    set().map_err(|e| format!("{e:#}"))
}

fn detach(services: Vec<Service>) -> Detach {
    Box::new(move || {
        let slot = skyward_vab::current_slot()?.context("not an A/B phone")?;
        let mounted = skyward_vab::mounted_partitions(slot)?;
        let busy = services::pin(&services, &mounted)?;
        skyward_vab::release_partitions(slot, &busy)
    })
}

fn install_options(app: &App) -> Options {
    Options { keep: app.state.keep_recovery && app.state.recovery_partitions, signed: app.state.check_signature }
}

const SCAN_EVERY: Duration = Duration::from_secs(10);

fn wlan_worker(w: &Option<wlan::Worker>) -> Result<&wlan::Worker> {
    w.as_ref().context("the phone's WLAN is not brought up")
}

fn installed(cfg: &DeviceConfig, info: &skyward_info::DeviceInfo) -> Result<Installed> {
    let slot = info.slot.context("only an A/B phone is updated")?;
    let props = skyward_info::installed_props(slot)?;
    let prop = |name: &str| props.get(name).cloned().with_context(|| format!("the installed system says no {name}"));
    Ok(Installed {
        device: prop("ro.product.mod_device")?,
        version: prop(&cfg.device.os_version_prop)?,
        android: prop("ro.build.version.release")?,
        unlocked: skyward_block::boot_param("androidboot.flash.locked")?.as_deref() == Some("0"),
    })
}

fn downloaded(release: &Release) -> PathBuf {
    Path::new(skyward_crypto::data::SDCARD).join(DOWNLOADS).join(&release.name)
}

fn have(app: &App, release: &Release) -> Have {
    if !app.state.data.storage_open() {
        return Have::Nothing;
    }
    let path = downloaded(release);
    let size = |p: &Path| match fs::metadata(p) {
        Ok(m) => Some(m.len()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            let _ = skyward_sys::kmsg(&format!("read {}: {e}", p.display()));
            None
        }
    };
    match (size(&path), size(&download::partial(&path))) {
        (Some(whole), _) => Have::Whole(whole),
        (None, Some(part)) => Have::Part(part),
        (None, None) => Have::Nothing,
    }
}

fn wait(fds: &[i32], timeout_ms: i32) -> Result<()> {
    let mut polls: Vec<libc::pollfd> = fds.iter().map(|&fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 }).collect();
    let n = unsafe { libc::poll(polls.as_mut_ptr(), polls.len() as libc::nfds_t, timeout_ms) };
    if n < 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::Interrupted {
            return Err(err).context("poll input devices");
        }
    }
    Ok(())
}

fn job_end(end: filework::End) -> JobEnd {
    match end {
        filework::End::Done => JobEnd::Done,
        filework::End::Stopped => JobEnd::Stopped,
        filework::End::Failed(why) => JobEnd::Failed(why),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn run(cfg: &DeviceConfig, programs: &[Service], font: &Path, mono: &Path, kept: Kept, request: bcb::Request, start: Screen, dump: Option<&Path>) -> Result<()> {
    let mut pages = Pages::open(cfg, programs, font, mono, kept, request, start, dump)?;
    pages.begin()?;
    let sleeper = Sleeper::start()?;
    let uevents = uevent::Listener::open()?;
    loop {
        pages.turn(&sleeper, &uevents)?;
    }
}

struct Pages<'a> {
    cfg: &'a DeviceConfig,
    programs: &'a [Service],
    request: bcb::Request,
    dump: Option<&'a Path>,
    app: App,
    info: skyward_info::DeviceInfo,
    unread: Untaken,
    fonts: Fonts,
    surface: KmsSurface,
    screen: Canvas,
    inputs: Inputs,
    started: Instant,
    touch_known: bool,
    control: Option<Control>,
    haptics: Option<Haptics>,
    motor_attempt: usize,
    motor_last: u64,
    backlight: Option<Backlight>,
    keeper: Keeper,
    networks: Keeper<SavedNetworks>,
    shown_clock: String,
    arriving: Option<Incoming>,
    readings: Readings,
    read_at: Instant,
    asked: Option<Instant>,
    blanked: bool,
    rested_at: Option<Instant>,
    present_failed_at: Option<Instant>,
    rest_failed: bool,
    fastboot: bool,
    port_at: Instant,
    transfer: Option<Transfer>,
    sideloading: bool,
    was_usb_host: bool,
    usb_rebind_at: Option<u64>,
    misc: PathBuf,
    kept: bool,
    leave: Target,
    leave_at: Option<u64>,
    installer: Option<Installer>,
    pending: Option<Pending>,
    rescue_leaves: Option<(Target, bool)>,
    eraser: Option<Eraser>,
    measurer: Option<Measurer>,
    erase_leaves: bool,
    rescue_erasing: bool,
    decryptor: Option<Decryptor>,
    auto_decrypt_boot: bool,
    closed: Vec<Closed>,
    ksu_worker: Option<skyward_sys::worker::Worker<workers::KsuOutcome>>,
    ksu_probe: Option<skyward_sys::worker::Worker<(Option<bool>, Option<bool>)>>,
    part_worker: Option<partwork::Worker>,
    worker: Option<filework::Worker>,
    relabeler: Option<filework::Worker>,
    backuper: Option<backup::Worker>,
    merger: Option<merge::Merger>,
    systems_worker: Option<systems::Worker>,
    switch_asked: bool,
    switched: bool,
    servers: Servers,
    wlan: Option<wlan::Worker>,
    named: Vec<Vec<u8>>,
    scanned_at: Instant,
    checker: Option<updates::Worker>,
    downloader: Option<updates::Worker>,
    skyward_checker: Option<updates::Worker>,
    skyward_updater: Option<updates::Worker>,
    shell: Option<pty::Shell>,
    plugged: Option<Plugged>,
    seen: Option<Vec<Drive>>,
    drive_at: Instant,
}

impl<'a> Pages<'a> {
    #[allow(clippy::too_many_arguments)]
    fn open(cfg: &'a DeviceConfig, programs: &'a [Service], font: &Path, mono: &Path, kept: Kept, request: bcb::Request, start: Screen, dump: Option<&'a Path>) -> Result<Pages<'a>> {
        if cfg.display.density == 0 {
            return Err(anyhow!("{}: [display] density is required to lay out the UI", cfg.device.codename));
        }
        let mut unread = Untaken::default();
        let battery = skyward_info::battery_now();
        untaken(&mut unread.battery, "the battery", battery.as_ref().err())?;
        let battery = battery.unwrap_or_default();
        let mut missing = Vec::new();
        let details = skyward_info::collect_with(cfg, battery.clone());
        untaken(&mut unread.details, "the phone's details", details.as_ref().err())?;
        let info = details.unwrap_or_else(|_| {
            missing.push(Missing::Details);
            skyward_info::DeviceInfo::of_config(cfg, battery)
        });
        let fonts = Fonts::load(font, 0, mono)?;
        for node in ["/dev/dri/card0", "/dev/dri"] {
            match std::fs::metadata(node) {
                Ok(m) => {
                    skyward_sys::kmsg(&format!("{node}: mode {:o}, uid {}, gid {}", m.mode(), m.uid(), m.gid()))?;
                }
                Err(e) => skyward_sys::kmsg(&format!("{node} cannot be read: {e}"))?,
            }
        }
        let mut surface = KmsSurface::open("/dev/dri/card0").inspect_err(|e| {
            let _ = skyward_sys::kmsg(&format!("the panel did not open: {e:#}"));
        })?;
        let (w, h) = surface.size();
        if skyward_sys::runs_again() {
            let _ = surface.rest();
            surface.present(&Canvas::new(w, h))?;
            surface.settle()?;
        }
        eprintln!("display {}", surface.describe());
        let mut inputs = Inputs::open(w, h, cfg.touch.writes.clone())?;
        let started = Instant::now();
        let control = Control::open()?;
        let haptics = match cfg.haptics.as_ref().map(Haptics::open).transpose() {
            Ok(haptics) => haptics,
            Err(e) => {
                skyward_sys::kmsg(&format!("the vibration motor did not open, and the pages come up without it: {e:#}"))?;
                missing.push(Missing::Vibration);
                None
            }
        };
        let backlight = match Backlight::open(cfg.device.codename == "marble") {
            Ok(backlight) => Some(backlight),
            Err(e) => {
                skyward_sys::kmsg(&format!("the backlight did not open, and the panel stays as bright as it is: {e:#}"))?;
                missing.push(Missing::Brightness);
                None
            }
        };
        let first = match &request.work {
            Work::Fastboot => Screen::Fastboot,
            Work::PromptWipeData => Screen::CantStart,
            Work::Unsupported(_) => Screen::Unhandled,
            Work::Reset { .. } => Screen::Home,
            Work::Menu
            | Work::Exit
            | Work::Update(_)
            | Work::WipeData { .. }
            | Work::WipeCache { .. }
            | Work::WipeAb { .. }
            | Work::Sideload { .. }
            | Work::Rescue
            | Work::UnshareBlocks
            | Work::SwitchSystem { .. }
            | Work::SystemStopped => start,
        };
        let mut app = App::new(first, w, h, cfg.display.density as f32 / 160.0);
        app.set_screen_corners(cfg.display.corner_radius as f32);
        if kept == Kept::Unreadable {
            missing.push(Missing::Settings);
        }
        let locale = request.locale.as_deref().or(info.locale.as_deref());
        let named = match locale.map(Lang::for_locale).transpose() {
            Ok(named) => named,
            Err(e) => {
                skyward_sys::kmsg(&format!("the locale named tells no language: {e:#}"))?;
                None
            }
        };
        app.take_settings(kept.held(), named);
        app.state.ksu_slot_b = info.slot == Some(skyward_vab::Slot::B);
        inputs.set_wake_gestures(app.state.double_tap_wake);
        refresh_ksu_meta(&mut app);
        refresh_fstab_ui_state(&mut app, info.slot);
        for what in missing {
            app.started_without(what);
        }
        let keeper = Keeper::new(&kept);
        let kept_networks = settings::read_networks()?;
        app.set_saved(kept_networks.held().cloned().unwrap_or_default());
        let networks = Keeper::new(&kept_networks);
        skyward_sys::kmsg(&format!(
            "the pages speak {:?}, {}, and the locale named is {}",
            app.state.lang,
            if app.state.language_chosen { "the language chosen" } else { "with none chosen" },
            locale.unwrap_or("none")
        ))?;
        if app.state.system_zone.is_none() {
            follow_system_zone(&mut app, None, &info)?;
        }
        app.set_now(unix_now()?);
        if info.slot.is_some() {
            app.set_boot_slots(read_slots());
        }
        app.set_asked(asked(&request));
        let screen = Canvas::new(w, h);
        Canvas::keep_ready(w, h, 3);
        let readings = Readings::start(cfg)?;
        let read_at = Instant::now();
        let fastboot = first == Screen::Fastboot;
        let sideload_work = matches!(request.work, Work::Sideload { .. } | Work::Rescue);
        let port_at = Instant::now();
        let mut transfer: Option<Transfer> = None;
        if app.state.file_transfer && !fastboot && !sideload_work {
            match Transfer::start(cfg, &info, app.state.zone()) {
                Ok(t) => transfer = Some(t),
                Err(e) => {
                    skyward_sys::kmsg(&format!("file transfer did not start: {e:#}"))?;
                    app.file_transfer_failed(false, &skyward_ui::fmt::transfer_failed(app.state.lang, &format!("{e:#}")), monotonic_ms());
                }
            }
        }
        if fastboot {
            if let Err(e) = skyward_sys::usb::switch("fastboot", USB_TIMEOUT) {
                skyward_sys::kmsg(&format!("fastbootd has not taken the port: {e:#}"))?;
                app.report(&format!("{e:#}"), monotonic_ms());
            }
            let (running, link) = fastboot_status()?;
            app.set_fastboot(running, link);
        }
        app.state.cache_partition = match wipe::cache() {
            Ok(cache) => cache.is_some(),
            Err(e) => {
                skyward_sys::kmsg(&format!("whether the phone has a cache partition is not known: {e:#}"))?;
                false
            }
        };
        app.state.phone_logs = cfg.wipe.logs.len();
        let by_name = Path::new(skyward_block::BY_NAME);
        let both = |base: &str| -> Result<bool> { Ok(by_name.join(format!("{base}_a")).try_exists()? && by_name.join(format!("{base}_b")).try_exists()?) };
        app.state.recovery_partitions = both("recovery")?;
        let unified = cfg.device.codename == "marble"
            && !by_name.join("init_boot_a").try_exists()? && !by_name.join("init_boot_b").try_exists()?
            && skyward_block::boot_param("androidboot.vbmeta.device_state")?.as_deref() == Some("unlocked");
        app.state.dual_boot = app.state.recovery_partitions && both("boot")? && (both("init_boot")? || unified);
        let systems_worker = match app.state.dual_boot {
            true => Some(systems::Worker::start(cfg.device.os_version_prop.clone())?),
            false => None,
        };
        if fastboot && app.state.dual_boot {
            let metadata = Path::new("/metadata");
            let mounted = mount::is_mount_point(metadata)?;
            let put_back = skyward_systems::install::ensure_installed();
            if !mounted && mount::is_mount_point(metadata)? {
                mount::umount(metadata)?;
            }
            if let Err(e) = put_back {
                skyward_sys::kmsg(&format!("the installed system's boot set did not go back before fastboot: {e:#}"))?;
                app.report(&format!("{e:#}"), monotonic_ms());
            }
        }
        Ok(Pages {
            cfg,
            programs,
            dump,
            app,
            info,
            unread,
            fonts,
            surface,
            screen,
            inputs,
            started,
            touch_known: false,
            control,
            haptics,
            motor_attempt: 0,
            motor_last: monotonic_ms(),
            backlight,
            keeper,
            networks,
            shown_clock: String::new(),
            arriving: Some(Incoming::Arrived),
            readings,
            read_at,
            asked: None,
            blanked: false,
            rested_at: None,
            present_failed_at: None,
            rest_failed: false,
            fastboot,
            port_at,
            transfer,
            sideloading: false,
            was_usb_host: false,
            usb_rebind_at: None,
            misc: bcb::misc(),
            kept: request.work.lasts(),
            leave: if request.shutdown_after { Target::PowerOff } else { Target::System },
            leave_at: None,
            request,
            installer: None,
            pending: None,
            rescue_leaves: None,
            eraser: None,
            measurer: None,
            erase_leaves: false,
            rescue_erasing: false,
            decryptor: None,
            auto_decrypt_boot: false,
            closed: Vec::new(),
            ksu_worker: None,
            ksu_probe: None,
            part_worker: None,
            worker: None,
            relabeler: None,
            backuper: None,
            merger: None,
            systems_worker,
            switch_asked: false,
            switched: false,
            servers: Arc::new(Mutex::new(Vec::new())),
            wlan: None,
            named: Vec::new(),
            scanned_at: Instant::now(),
            checker: None,
            downloader: None,
            skyward_checker: None,
            skyward_updater: None,
            shell: None,
            plugged: None,
            seen: None,
            drive_at: Instant::now(),
        })
    }

    fn begin(&mut self) -> Result<()> {
        let cfg = self.cfg;
        match &self.request.work {
            Work::WipeData { reformat } => {
                self.eraser = Some(factory_reset(&mut self.app, self.request.keep_memtag_mode, true, reformat.clone())?);
                self.erase_leaves = true;
            }
            Work::WipeCache { reformat } => {
                self.eraser = Some(parts_wipe(&mut self.app, vec![Step::Cache], &cfg.wipe.logs, true, reformat.clone(), false)?);
                self.erase_leaves = true;
            }
            Work::Sideload { .. } => {
                self.app.start_sideload();
                self.installer = Some(Installer::start(detach(self.programs.to_vec()), install_options(&self.app))?);
                self.sideloading = true;
            }
            Work::Rescue => {
                self.app.start_rescue();
                self.installer = Some(Installer::rescue(detach(self.programs.to_vec()), install_options(&self.app))?);
                self.sideloading = true;
            }
            Work::Update(update) => {
                self.app.start_asked(update.security, update.package.clone());
                let retry = update.retry > 0;
                if !retry && panicked() {
                    skyward_sys::kmsg("the phone came here after its kernel stopped, so the update asked for is not installed")?;
                    self.app.install(skyward_install::Event::Finished(skyward_install::Outcome::Refused(skyward_install::Refusal::Panicked)), monotonic_ms());
                    bcb::clear(&self.misc)?;
                    self.kept = false;
                } else {
                    let (package, needs) = asked::locate(&update.package, self.app.state.cache_partition);
                    skyward_sys::kmsg(&format!("the update asked for is {package:?}, which needs {needs:?}"))?;
                    let wanted = Pending { package, needs, retry };
                    match needs {
                        Needs::Data | Needs::User(_) => {
                            self.app.asked_opening();
                            self.decryptor = Some(Decryptor::start(decrypt::Job::Open)?);
                            self.pending = Some(wanted);
                        }
                        Needs::Nothing | Needs::Cache => self.installer = Some(install_asked(self.programs, &self.app, wanted)?),
                    }
                }
            }
            Work::WipeAb { package_size } => {
                self.app.part_work_started(PartKind::Disable, true);
                self.part_worker = Some(partwork::Worker::start(partwork::Task::Disable { package_size: *package_size })?);
            }
            Work::UnshareBlocks => {
                let slot = skyward_vab::current_slot()?.context("not an A/B phone")?;
                self.app.part_work_started(PartKind::Unshare, true);
                self.part_worker = Some(partwork::Worker::start(partwork::Task::Unshare { slot })?);
            }
            Work::SwitchSystem { to } => match self.systems_worker.as_mut() {
                Some(worker) => {
                    self.app.switch_asked(if to == "installed" { Who::Installed } else { Who::Other });
                    worker.send(systems::Task::SwitchNamed(to.clone()));
                    self.switch_asked = true;
                }
                None => {
                    skyward_sys::kmsg(&format!("asked to switch to the system {to:?}, which this phone cannot hold"))?;
                    bcb::clear(&self.misc)?;
                    self.kept = false;
                }
            },
            Work::SystemStopped => {
                let why = self.request.reason.clone().unwrap_or_default();
                skyward_sys::kmsg(&format!("the second system's start stopped: {why}"))?;
                if self.app.state.dual_boot {
                    self.app.system_stopped(why);
                }
            }
            Work::Reset { keeps, systems } => {
                let keep = match keeps {
                    Keeps::Storage => Keep::Storage,
                    Keeps::Backups => Keep::Backups,
                };
                let systems = *systems;
                skyward_sys::kmsg(&format!("a factory reset keeping {keeps:?} was cut off, and its page shows to go on with it"))?;
                let asked = self.app.reset_cut_off(keep, systems);
                self.carry_out(asked, monotonic_ms())?;
            }
            Work::Menu | Work::Exit | Work::Fastboot | Work::PromptWipeData | Work::Unsupported(_) => {}
        }
        if let (Some(worker), false, false) = (self.systems_worker.as_mut(), self.switch_asked, self.fastboot) {
            worker.send(systems::Task::Resume);
        }
        // Seed USB drive detection once so any pre-connected drive settles
        // through the 1s debounce in `turn()` and captures all partitions/LUNs.
        if let Some(drive_told) = look_for_drive(&mut self.plugged, &mut self.seen, false)? {
            let fx = self.apply_drive_event(drive_told);
            self.carry_out(fx, monotonic_ms())?;
        }
        self.was_usb_host = self.usb_host_active();
        if !self.fastboot && !self.sideloading {
            skyward_sys::usb::set_adb(self.app.state.adb);
            skyward_sys::usb::set_mtp(self.transfer.is_some() && self.app.state.file_transfer);
            if self.was_usb_host {
                let _ = skyward_sys::kmsg("USB host/OTG active at UI startup; deferring peripheral gadget switch");
            } else {
                let resting = skyward_sys::usb::resting();
                if self.cfg.device.codename == "marble" && resting != "none" {
                    let _ = crate::ensure_marble_peripheral_udc(Duration::from_secs(2));
                }
                if !self.usb_host_active()
                    && let Err(e) = skyward_sys::usb::switch(resting, USB_TIMEOUT)
                {
                    skyward_sys::kmsg(&format!("the port did not switch to {resting}: {e:#}"))?;
                    self.app.report(&format!("{e:#}"), monotonic_ms());
                }
            }
        }
        if !self.fastboot {
            self.start_ksu_probe();
        }
        if !self.fastboot
            && matches!(self.request.work, Work::Menu)
            && self.decryptor.is_none()
            && self.eraser.is_none()
            && matches!(self.app.state.data, Data::Closed)
        {
            match fstab::read(skyward_crypto::data::MOUNT) {
                Ok(entries) if !entries.is_empty() => {
                    let fbev2 = entries.iter().any(|e| {
                        e.extra("fileencryption").is_some() || e.extra("metadata_encryption").is_some()
                    });
                    let _ = skyward_sys::kmsg(&format!(
                        "startup auto-decrypt probing {} (FBEv2={fbev2}) with default_password",
                        skyward_crypto::data::MOUNT
                    ));
                    match Decryptor::start(decrypt::Job::Open) {
                        Ok(dec) => {
                            self.app.state.data = Data::Opening;
                            self.auto_decrypt_boot = true;
                            self.decryptor = Some(dec);
                        }
                        Err(e) => {
                            let _ = skyward_sys::kmsg(&format!("startup auto-decrypt did not start: {e:#}"));
                        }
                    }
                }
                _ => {}
            }
        }
        self.refresh_merge(true)?;
        if let Some(w) = &cfg.wlan {
            self.app.state.wlan = Some(Wlan::default());
            let modules = crate::module_folders(cfg)?;
            let libraries = secure::libraries().unwrap_or_else(|e| {
                let _ = skyward_sys::kmsg(&format!("the vendor interface's libraries are not open: {e:#}"));
                None
            });
            self.wlan = Some(wlan::Worker::start(w.clone(), modules, libraries, self.servers.clone())?);
            if !self.fastboot && !self.request.work.lasts() {
                self.resume_wlan()?;
            }
        }
        self.scanned_at = Instant::now();
        self.app.state.update_server = cfg.update.is_some() && cfg.wlan.is_some();
        self.drive_at = Instant::now();
        Ok(())
    }

    fn turn(&mut self, sleeper: &Sleeper, uevents: &uevent::Listener) -> Result<()> {
        let now = monotonic_ms();
        if self.leave_at.is_some_and(|at| now >= at) {
            self.leave_at = None;
            power(self.leave)?;
        }
        if !self.touch_known && self.started.elapsed() >= TOUCH_WAIT {
            self.touch_known = true;
            if !self.inputs.has_panel() {
                skyward_sys::kmsg("no touch panel came up; the pages are worked with the keys")?;
                self.app.touchscreen_missing();
            }
        }
        self.tick(now)?;
        self.take_readings(now)?;
        if self.haptics.is_none() && self.cfg.device.codename == "marble"
            && !self.metadata_busy() && let Some(cfg) = &self.cfg.haptics
            && crate::motor_retry(self.motor_attempt, now.saturating_sub(self.motor_last))
        {
            self.motor_last = now;
            self.motor_attempt += 1;
            if self.motor_attempt == 2 { crate::marble_motor(self.cfg); }
            match Haptics::open(cfg) {
                Ok(h) => {
                    self.haptics = Some(h);
                    self.app.came(Missing::Vibration);
                    let _ = skyward_sys::kmsg("Marble haptics input opened on retry");
                }
                Err(e) => { let _ = skyward_sys::kmsg(&format!("motor probe {}: {e:#}", self.motor_attempt)); }
            }
        }
        if self.fastboot && self.port_at.elapsed().as_secs() >= 1 {
            let (running, link) = fastboot_status()?;
            self.app.set_fastboot(running, link);
            self.port_at = Instant::now();
        }
        let (lit, shown) = self.show(now)?;
        self.wait(sleeper, uevents, now, lit, shown)?;
        let now = monotonic_ms();
        for slept in sleeper.slept() {
            match slept {
                Slept::Woke => {
                    skyward_sys::kmsg("the phone slept and woke")?;
                    if let Data::Locked { user, .. } = self.app.state.data {
                        let left = match decrypt::held_off(user) {
                            Ok(left) => left.unwrap_or(0),
                            Err(e) => {
                                let _ = skyward_sys::kmsg(&format!("throttle read after wake failed: {e:#}"));
                                0
                            }
                        };
                        self.app.held_off(left, now);
                    }
                }
                Slept::Refused(why) => skyward_sys::kmsg(&format!("the phone did not sleep: {why}"))?,
            }
        }
        let mut check_usb_edge = false;
        if uevents.heard()? {
            let _ = skyward_sys::ueventd::apply();
            self.readings.ask();
            self.asked = Some(Instant::now());
            check_usb_edge = true;
        }
        let mut drive_told = None;
        if self.drive_at.elapsed().as_secs() >= 1 {
            let usb_busy = self.usb_busy();
            drive_told = look_for_drive(&mut self.plugged, &mut self.seen, usb_busy)?;
            self.drive_at = Instant::now();
            check_usb_edge = true;
        }
        if check_usb_edge {
            self.check_usb_host_edge(now);
        }
        self.installer_told(now)?;
        self.eraser_told(now)?;
        self.measurer_told();
        self.files_told(now)?;
        self.relabel_told(now);
        self.parts_told(now)?;
        self.backup_told(now);
        self.merge_told(now)?;
        self.systems_told(now)?;
        self.wlan_told(now)?;
        self.keep_settings(now)?;
        self.updates_told(now)?;
        self.skyward_told(now)?;
        self.decrypt_told(now)?;
        self.ksu_told(now)?;
        self.ksu_probe_told();
        self.shell_told()?;
        self.take_in(drive_told, now)?;
        self.offer_storage(now)
    }

    fn tick(&mut self, now: u64) -> Result<()> {
        let effects = self.app.tick(now);
        self.carry_out(effects, now)?;
        self.read_clock()
    }

    fn read_clock(&mut self) -> Result<()> {
        let unix = unix_now()?;
        self.app.set_now(unix);
        let time = skyward_ui::fmt::clock(unix, self.app.state.zone());
        if time != self.shown_clock {
            self.shown_clock = time;
            self.app.redraw();
        }
        Ok(())
    }

    fn click(&mut self) -> Result<()> {
        if let Some(h) = &mut self.haptics
            && let Err(e) = h.click(self.app.state.vibration)
        {
            let _ = skyward_sys::kmsg(&format!("haptics click failed: {e:#}"));
            self.haptics = None;
            self.motor_last = monotonic_ms();
            self.app.started_without(Missing::Vibration);
        }
        Ok(())
    }

    fn ticks(&mut self) -> Result<()> {
        if let Some(h) = &mut self.haptics
            && let Err(e) = h.ticks()
        {
            let _ = skyward_sys::kmsg(&format!("haptics ticks failed: {e:#}"));
            self.haptics = None;
            self.motor_last = monotonic_ms();
            self.app.started_without(Missing::Vibration);
        }
        Ok(())
    }

    fn take_readings(&mut self, now: u64) -> Result<()> {
        for reading in self.readings.taken() {
            match reading {
                Reading::Battery(battery, at) => {
                    if self.asked.is_some_and(|asked| at >= asked) {
                        self.asked = None;
                    }
                    untaken(&mut self.unread.battery, "the battery", battery.as_ref().err())?;
                    if let Ok(battery) = battery
                        && battery != self.info.battery
                    {
                        plug(&mut self.app, &self.info.battery, &battery, now)?;
                        self.info.battery = battery;
                        self.app.refresh();
                    }
                }
                Reading::All(all, at) => {
                    if self.asked.is_some_and(|asked| at >= asked) {
                        self.asked = None;
                    }
                    untaken(&mut self.unread.details, "the phone's details", all.as_ref().as_ref().err())?;
                    if all.is_ok() {
                        self.app.came(Missing::Details);
                    }
                    if let Ok(all) = *all
                        && at >= self.read_at
                        && all != self.info
                    {
                        plug(&mut self.app, &self.info.battery, &all.battery, now)?;
                        self.info = all;
                        self.app.refresh();
                    }
                }
            }
        }
        Ok(())
    }

    fn show(&mut self, now: u64) -> Result<(bool, bool)> {
        const PRESENT_RETRY_BACKOFF: Duration = Duration::from_millis(500);
        let panel = self.app.panel(now);
        let waking = panel.is_some()
            && (!self.surface.is_on()
                || self.blanked
                || self.backlight.as_ref().is_some_and(|b| !b.lit));
        let mut shown = false;
        if panel.is_some() {
            if waking
                && self.present_failed_at.is_some_and(|at| at.elapsed() < PRESENT_RETRY_BACKOFF)
            {
                return Ok((true, false));
            }
            let mut present_ok = true;
            if waking || self.app.take_dirty() {
                let _ = self.app.take_dirty();
                let t0 = Instant::now();
                self.app.compose(&mut self.screen, &self.fonts, &self.info, &self.shown_clock, now);
                if let Err(e) = self.surface.present(&self.screen) {
                    present_ok = false;
                    self.present_failed_at = Some(Instant::now());
                    let _ = skyward_sys::kmsg(&format!("display present failed (waking={waking}): {e:#}"));
                } else {
                    self.present_failed_at = None;
                    eprintln!("frame {:?} in {} ms", self.app.screen(), t0.elapsed().as_millis());
                    if let Some(path) = self.dump {
                        fs::write(path, &self.screen.data).with_context(|| format!("write {}", path.display()))?;
                    }
                    shown = true;
                }
            }
            if !present_ok && waking {
                return Ok((true, false));
            }
            self.blanked = false;
            self.rested_at = None;
            self.rest_failed = false;
            if let Some(backlight) = &mut self.backlight {
                if waking {
                    let _ = self.surface.settle();
                }
                if let Err(e) = backlight.show(panel, waking) {
                    let _ = skyward_sys::kmsg(&format!("backlight wake update failed: {e:#}"));
                }
            }
            if waking {
                self.inputs.set_wake_gestures(self.app.state.double_tap_wake);
                self.app.redraw();
            }
            if let Err(e) = self.surface.speed_up() {
                let _ = skyward_sys::kmsg(&format!("display speed_up failed: {e:#}"));
            }
        } else {
            self.present_failed_at = None;
            let tap_wake = self.app.state.double_tap_wake;
            if !self.blanked {
                self.screen.data.fill(0);
                if let Err(e) = self.surface.present(&self.screen).and_then(|()| self.surface.settle()) {
                    let _ = skyward_sys::kmsg(&format!("display blank frame failed: {e:#}"));
                }
                self.blanked = true;
            }
            if self.surface.is_on() && !self.rest_failed {
                // Program /proc/touchpanel/double_tap_enable_indep BEFORE resting the
                // DRM panel so goodix_ts_suspend enters gesture mode with the right mask.
                self.inputs.set_wake_gestures(self.app.state.double_tap_wake);
                if let Err(e) = self.surface.rest() {
                    let _ = skyward_sys::kmsg(&format!("display rest failed: {e:#}"));
                    self.rest_failed = true;
                    if !tap_wake
                        && let Err(off_err) = self.surface.turn_off()
                    {
                        let _ = skyward_sys::kmsg(&format!("display fallback turn_off failed: {off_err:#}"));
                    }
                    self.rested_at = None;
                } else {
                    // Keep the panel in Power::Resting (LP2) while DT2W is enabled so
                    // Goodix_gsx_gesture stays powered and wakes instantaneously.
                    self.rested_at = (!tap_wake).then(Instant::now);
                }
            } else if !tap_wake && self.rested_at.is_some_and(|at| at.elapsed() >= REST) {
                self.inputs.set_wake_gestures(false);
                if let Err(e) = self.surface.turn_off() {
                    let _ = skyward_sys::kmsg(&format!("display turn_off failed: {e:#}"));
                }
                self.rested_at = None;
            }
            // Zero panel0-backlight AFTER surface.rest() so dsi_panel_mi_apply_doze's
            // default doze DBV (229) is immediately forced to 0.
            if let Some(backlight) = &mut self.backlight
                && backlight.lit
                && let Err(e) = backlight.show(None, true)
            {
                let _ = skyward_sys::kmsg(&format!("backlight blank failed: {e:#}"));
            }
        }
        Ok((panel.is_some(), shown))
    }

    fn wait(&mut self, sleeper: &Sleeper, uevents: &uevent::Listener, now: u64, lit: bool, shown: bool) -> Result<()> {
        let ahead = lit && !shown && self.app.draw_ahead(&self.fonts, &self.info);
        let rest_left = self.rested_at.map(|at| REST.saturating_sub(at.elapsed()).as_millis());
        let timeout = crate::runtime_logic::poll_timeout_ms(ahead, shown, self.app.deadline(now), now, rest_left);
        sleeper.allow(self.may_sleep()?);
        let mut fds = vec![self.inputs.fd(), uevents.fd(), sleeper.fd()];
        if let Some(i) = &self.installer {
            fds.push(i.fd());
        }
        if let Some(c) = &self.control {
            fds.push(c.fd());
        }
        if let Some(e) = &self.eraser {
            fds.push(e.fd());
        }
        if let Some(m) = &self.measurer {
            fds.push(m.fd());
        }
        if let Some(sh) = &self.shell {
            fds.extend(sh.fds());
        }
        if let Some(w) = &self.worker {
            fds.push(w.fd());
        }
        if let Some(r) = &self.relabeler {
            fds.push(r.fd());
        }
        if let Some(b) = &self.backuper {
            fds.push(b.fd());
        }
        if let Some(kw) = &self.ksu_worker {
            fds.push(kw.fd());
        }
        if let Some(kp) = &self.ksu_probe {
            fds.push(kp.fd());
        }
        if let Some(m) = &self.merger {
            fds.push(m.fd());
        }
        if let Some(d) = &self.decryptor {
            fds.push(d.fd());
        }
        if let Some(p) = &self.part_worker {
            fds.push(p.fd());
        }
        if let Some(w) = &self.wlan {
            fds.push(w.fd());
        }
        if let Some(c) = &self.checker {
            fds.push(c.fd());
        }
        if let Some(d) = &self.downloader {
            fds.push(d.fd());
        }
        if let Some(c) = &self.skyward_checker {
            fds.push(c.fd());
        }
        if let Some(u) = &self.skyward_updater {
            fds.push(u.fd());
        }
        if let Some(s) = &self.systems_worker {
            fds.push(s.fd());
        }
        fds.push(self.readings.fd());
        wait(&fds, timeout)
    }

    fn may_sleep(&self) -> Result<bool> {
        if self.cfg.device.codename == "marble" {
            return Ok(false);
        }
        let systems_busy = self.systems_worker.as_ref().is_some_and(systems::Worker::busy);
        let busy = self.installer.is_some()
            || self.eraser.is_some()
            || self.worker.is_some()
            || self.relabeler.is_some()
            || self.backuper.is_some()
            || self.merger.is_some()
            || self.decryptor.is_some()
            || self.part_worker.is_some()
            || self.ksu_worker.is_some()
            || self.ksu_probe.is_some()
            || self.checker.is_some()
            || self.downloader.is_some()
            || self.skyward_checker.is_some()
            || self.skyward_updater.is_some()
            || systems_busy;
        let joining = self.app.state.wlan.as_ref().and_then(|w| w.joined.as_ref()).is_some_and(|j| matches!(j.stage, Joining::Joining | Joining::Addressing));
        let running = match &self.shell {
            Some(sh) => !sh.waiting().unwrap_or(true),
            None => false,
        };
        Ok(self.surface.is_off()
            && !busy
            && !self.fastboot
            && !self.sideloading
            && self.leave_at.is_none()
            && !joining
            && !running
            && self.asked.is_none()
            && usb_link().unwrap_or(UsbLink::Unplugged) != UsbLink::Connected)
    }

    fn done_with_request(&mut self) -> Result<()> {
        if self.kept && !self.app.state.reset_unfinished {
            bcb::clear(&self.misc)?;
            self.kept = false;
        }
        Ok(())
    }

    pub(super) fn usb_mount(&self) -> Option<&UsbMount> {
        self.plugged.as_ref().and_then(|p| p.shown.as_ref().ok())
    }

    pub(super) fn usb_busy(&self) -> bool {
        self.installer.is_some() || self.backuper.is_some() || self.worker.is_some()
    }

    pub(super) fn resolve_backup_folder(&self, place: Place, name: &str) -> PathBuf {
        if place == Place::UsbDrive {
            resolve_usb_backup_folder(Path::new(USB_DRIVE), self.usb_mount(), skyward_backup::FOLDER, name)
        } else {
            backups_in(place).join(name)
        }
    }

    pub(super) fn apply_drive_event(&mut self, event: DriveEvent) -> Vec<Effect> {
        match event {
            DriveEvent::Changed(drive) => self.app.set_usb_drive(drive),
            DriveEvent::Remounted(told) => {
                let mut fx = self.app.set_usb_drive(None);
                fx.extend(self.app.set_usb_drive(Some(told)));
                if self.app.screen() == Screen::Files
                    && Path::new(&self.app.state.files.path).starts_with(USB_DRIVE)
                {
                    fx.push(Effect::ReadDir(USB_DRIVE.into()));
                }
                fx
            }
        }
    }

    pub(super) fn usb_host_active(&self) -> bool {
        self.plugged.is_some()
            || self.seen.is_some()
            || (self.cfg.device.codename == "marble" && crate::marble_usb_in_host_mode())
    }

    fn mounts(&self) -> Result<Vec<skyward_ui::app::MountRow>, String> {
        read_mounts(self.programs).map_err(|e| format!("{e:#}"))
    }
}
