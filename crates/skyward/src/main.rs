use anyhow::{anyhow, Context, Result};
use clap::{Parser, Subcommand};
use skyward_config::{ramdisk, DeviceConfig};
#[cfg(target_os = "android")]
use skyward_programs::secure::Started;
use skyward_sys::{bcb, Power};
use skyward_vab::SnapshotState;
use std::path::{Path, PathBuf};

#[cfg(target_os = "android")]
mod backup;
#[cfg(target_os = "android")]
mod decrypt;
#[cfg(target_os = "android")]
mod filework;
#[cfg(target_os = "android")]
mod haptics;
#[cfg(target_os = "android")]
mod input;
#[cfg(target_os = "android")]
mod keys;
#[cfg(any(target_os = "android", test))]
mod merge;
#[cfg(target_os = "android")]
mod partwork;
#[cfg(target_os = "android")]
mod pty;
#[cfg(target_os = "android")]
mod readings;
#[cfg(target_os = "android")]
mod relabel;
#[cfg(any(target_os = "android", test))]
mod reset;
#[cfg(any(target_os = "android", test))]
mod runtime_logic;
#[cfg(any(target_os = "android", test))]
mod apex_fs;
#[cfg(target_os = "android")]
mod secure;
#[cfg(target_os = "android")]
mod services;
#[cfg(target_os = "android")]
mod settings;
#[cfg(target_os = "android")]
mod systems;
#[cfg(target_os = "android")]
mod ui;
#[cfg(target_os = "android")]
mod updates;
#[cfg(any(target_os = "android", test))]
mod wake;
#[cfg(any(target_os = "android", test))]
mod waveform;
#[cfg(target_os = "android")]
mod wipe;
#[cfg(target_os = "android")]
mod wlan;

#[derive(Parser)]
#[command(name = "skyward", version, about = "Skyward recovery")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Print what the About page shows, plus a partition summary.
    Info {
        /// Device configuration, e.g. devices/nezha.toml.
        #[arg(long)]
        config: String,
    },
    /// Print the suffix of the slot the phone runs from and, where the
    /// phone's boot control runs, what it holds of each slot.
    Slot,
    /// List modules in dependency load order from a source directory.
    Modules {
        #[arg(long, default_value = "/vendor/lib/modules")]
        source: String,
    },
    /// Load kernel modules and their dependencies from the configured
    /// sources; with no names, the configuration's own list.
    Load {
        #[arg(long, default_value = "/skyward/device.toml")]
        config: String,
        names: Vec<String>,
    },
    /// Run as the recovery service (what init starts as /system/bin/recovery).
    Recovery,
    /// Reboot through init: system, recovery, fastboot, bootloader, edl, or
    /// off.
    Reboot { target: String },
    /// Print the bootloader control block in misc.
    Bcb,
    /// Print the logical partition metadata in super.
    Lp {
        /// The super partition, or an image of its start.
        #[arg(long = "super", default_value = "/dev/block/by-name/super")]
        super_dev: PathBuf,
        /// Metadata slot: 0 for _a, 1 for _b. Defaults to the booted slot.
        #[arg(long)]
        slot: Option<u32>,
    },
    /// Tell what a package or image is, the way the installer reads it.
    Identify { file: PathBuf },
    /// Discard all a block device holds and write zeros over its start, as
    /// a factory reset erases the data partition.
    #[cfg(target_os = "android")]
    Discard { device: PathBuf },
    /// Make a filesystem on a block device, f2fs or ext4, as a factory
    /// reset makes /metadata afresh.
    #[cfg(target_os = "android")]
    Mkfs { device: PathBuf, filesystem: String },
    /// Map the booted slot's partitions from super and mount them read-only.
    Mount,
    /// Unmount what `mount` mounted and remove its device-mapper devices.
    Umount,
    /// Print where an update stands: its state, the slot it came from, each
    /// snapshot as libsnapshot keeps it and as the kernel maps it, and the
    /// kernel's snapshot targets.
    Update,
    /// Merge the update into the slot the phone runs from, starting the
    /// merge where it has not begun, and follow it to its end.
    #[cfg(target_os = "android")]
    Merge,
    /// Keep the configuration's programs that this phone runs, and those
    /// its partitions name for its keys, going until stopped.
    #[cfg(target_os = "android")]
    Services {
        #[arg(long, default_value = "/skyward/device.toml")]
        config: String,
    },
    /// Print what the installed system's partitions say to do to use the
    /// phone's keys, in order, and do none of it. A build of the hardware
    /// the phone's init names as the phone starts is named first where it
    /// has no name yet.
    #[cfg(target_os = "android")]
    Keys,
    /// List the display connectors, their modes, CRTCs and planes.
    #[cfg(target_os = "android")]
    Kms {
        #[arg(long, default_value = "/dev/dri/card0")]
        card: String,
    },
    /// Play the vibration motor's click once, or the ticks of the screen
    /// going off by the power key, saying how strongly and for how long.
    #[cfg(target_os = "android")]
    Haptic {
        #[arg(long, default_value = "/skyward/device.toml")]
        config: String,
        /// Where on the strength slider, from 0 at its left end to 1 at its
        /// right.
        #[arg(long, default_value_t = skyward_ui::app::SLIDER_START)]
        position: f32,
        /// Play the ticks of the screen going off instead of the click.
        #[arg(long)]
        ticks: bool,
    },
    /// Save what the panel shows, as raw RGBA files cap-000.rgba onwards.
    #[cfg(target_os = "android")]
    Capture {
        out: PathBuf,
        #[arg(long, default_value_t = 1)]
        count: u32,
        /// Pause between captures, in milliseconds.
        #[arg(long, default_value_t = 100)]
        interval: u64,
        #[arg(long, default_value = "/dev/dri/card0")]
        card: String,
    },
    /// Set the system clock from the RTC and the offset Android keeps on
    /// persist, as the recovery does when it starts, and print the time in
    /// China, whose zone the clock keeps until the installed system's is
    /// known or another is chosen.
    #[cfg(target_os = "android")]
    Clock,
    /// Say whether a service has registered with the phone's service
    /// directory, such as android.hardware.security.keymint.IKeyMintDevice/default.
    #[cfg(target_os = "android")]
    Service { name: String },
    /// Report the phone's key service and, given a key directory Android
    /// wrote, unwrap the key it holds and say how long it is.
    #[cfg(target_os = "android")]
    Keymint {
        #[arg(long, default_value = "/metadata/vold/metadata_encryption/key")]
        key: PathBuf,
        /// Report instead what the key service keeps under this name, such
        /// as profile_key_name_decrypt_999.
        #[arg(long)]
        alias: Option<String>,
    },
    /// Say what the phone's credential service answers, which takes no
    /// credential and changes nothing.
    #[cfg(target_os = "android")]
    Gatekeeper,
    /// Say what the phone's weaver says of itself, which reads no slot and
    /// changes nothing.
    #[cfg(target_os = "android")]
    Weaver,
    /// Open the data partition with the key the phone keeps for it, check
    /// it and mount it writable as the phone does, and open each user's
    /// files that open; the owner's shared storage then shows at /sdcard.
    #[cfg(target_os = "android")]
    Data {
        /// What a user would type at their screen lock, where one is set.
        /// A wrong one is counted against that user by the phone's secure
        /// world, the same as a wrong try on the screen itself.
        #[arg(long)]
        credential: Option<String>,
        /// Close the data partition instead, as a factory reset does before
        /// it erases it: every other program holding it ends first.
        #[arg(long, conflicts_with = "credential")]
        close: bool,
    },
    /// Drive the panel and touchscreen with the recovery UI.
    #[cfg(target_os = "android")]
    Ui {
        #[arg(long, default_value = "/skyward/device.toml")]
        config: std::path::PathBuf,
        #[arg(long, default_value = "/skyward/MiSansVF.ttf")]
        font: std::path::PathBuf,
        /// The terminal's monospaced typeface.
        #[arg(long, default_value = "/skyward/KirkMono-Regular.ttf")]
        mono: std::path::PathBuf,
        /// Open on the unlock page instead of the home page.
        #[arg(long)]
        unlock: bool,
        /// After each frame, also write it as raw RGBA to this file.
        #[arg(long)]
        dump: Option<std::path::PathBuf>,
    },
}

fn main() -> Result<()> {
    let started_as = std::env::args_os().next().unwrap_or_default();
    let name = Path::new(&started_as).file_name().unwrap_or_default();
    if name == "recovery" {
        return recovery();
    }
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if let Some(code) = skyward_install::commands::run(name, &args) {
        std::process::exit(code);
    }
    match Cli::parse().cmd {
        Cmd::Info { config } => info(&config),
        Cmd::Slot => slot(),
        Cmd::Modules { source } => modules(&source),
        Cmd::Load { config, names } => {
            let cfg = DeviceConfig::load(&config)?;
            let names = if names.is_empty() { cfg.modules.load.clone() } else { names };
            for path in load_modules(&cfg, &names)? {
                println!("{}", path.display());
            }
            Ok(())
        }
        Cmd::Recovery => recovery(),
        Cmd::Reboot { target } => {
            let p = Power::parse(&target).ok_or_else(|| anyhow!("unknown target {target:?}"))?;
            skyward_sys::power(p)
        }
        Cmd::Bcb => {
            let b = bcb::read(&bcb::misc())?;
            println!("command = {:?}", b.command);
            println!("args    = {:?}", b.args);
            println!("request = {:?}", b.request());
            Ok(())
        }
        #[cfg(target_os = "android")]
        Cmd::Discard { device } => skyward_block::erase::discard(&device),
        #[cfg(target_os = "android")]
        Cmd::Mkfs { device, filesystem } => skyward_block::erase::make(&device, &filesystem, &[], false),
        Cmd::Lp { super_dev, slot } => lp(&super_dev, slot),
        Cmd::Update => update(),
        #[cfg(target_os = "android")]
        Cmd::Merge => {
            let slot = booted_slot()?;
            let start = skyward_vab::standing(slot)? == skyward_vab::Standing::Waiting;
            let end = merge::run(slot, start, &mut |m| println!("{m:?}"))?;
            println!("ended {end:?}");
            Ok(())
        }
        Cmd::Identify { file } => identify(&file),
        Cmd::Mount => {
            let mounts = skyward_vab::mount_partitions(booted_slot()?)?;
            for d in &mounts.damaged {
                println!("damaged: {d}");
            }
            for m in &mounts.partitions {
                println!("{:<14} {:<16} {:<18} {}", m.partition, m.device.display(), m.mount_point.display(), m.filesystem);
            }
            Ok(())
        }
        Cmd::Umount => skyward_vab::unmount_partitions(booted_slot()?),
        #[cfg(target_os = "android")]
        Cmd::Services { config } => {
            let slot = booted_slot()?;
            let props = skyward_info::installed_props(slot)?;
            let cfg = DeviceConfig::load(&config)?;
            let services: Vec<Started> = cfg.services.iter().filter(|s| s.runs_on(&props)).cloned().map(Started::from).collect();
            let libraries = secure::libraries()?;
            services::start(&services, libraries.as_deref())?;
            keys::start(&keys::found(slot, libraries.as_deref())?.steps?, &module_folders(&cfg)?)?;
            loop {
                std::thread::park();
            }
        }
        #[cfg(target_os = "android")]
        Cmd::Keys => {
            for line in keys::describe(&keys::found(booted_slot()?, secure::libraries()?.as_deref())?.steps?) {
                println!("{line}");
            }
            Ok(())
        }
        #[cfg(target_os = "android")]
        Cmd::Kms { card } => {
            print!("{}", skyward_ui::surface::kms::report(&card)?);
            Ok(())
        }
        #[cfg(target_os = "android")]
        Cmd::Haptic { config, position, ticks } => {
            let haptics = DeviceConfig::load(&config)?.haptics.context("the configuration describes no vibration motor")?;
            haptics::probe(&haptics, position, ticks)
        }
        #[cfg(target_os = "android")]
        Cmd::Capture { out, count, interval, card } => {
            std::fs::create_dir_all(&out).with_context(|| format!("create {}", out.display()))?;
            for i in 0..count {
                let t0 = std::time::Instant::now();
                let c = skyward_ui::surface::kms::capture(&card)?;
                let path = out.join(format!("cap-{i:03}.rgba"));
                std::fs::write(&path, &c.data).with_context(|| format!("write {}", path.display()))?;
                println!("{} {}x{} in {} ms", path.display(), c.w, c.h, t0.elapsed().as_millis());
                std::thread::sleep(std::time::Duration::from_millis(interval));
            }
            Ok(())
        }
        #[cfg(target_os = "android")]
        Cmd::Clock => {
            let ms = skyward_sys::clock::set_from_rtc()?;
            let china = skyward_ui::app::listed(skyward_ui::app::FIRST_ZONE).context("the first zone is one listed")?;
            println!("{}", skyward_ui::fmt::datetime(skyward_ui::Lang::En, (ms / 1000) as i64, skyward_ui::fmt::rules(china)));
            Ok(())
        }
        #[cfg(target_os = "android")]
        Cmd::Service { name } => {
            let binder = skyward_binder::driver::Binder::open()?;
            let described = if skyward_binder::service::declared(&binder, &name)? { "described" } else { "not described" };
            let running = match skyward_binder::service::find(&binder, &name)? {
                Some(_) => "registered",
                None => "not registered",
            };
            println!("{name} is {described} and {running}");
            Ok(())
        }
        #[cfg(target_os = "android")]
        Cmd::Keymint { key, alias } => {
            let binder = skyward_binder::driver::Binder::open()?;
            let service = skyward_crypto::keymint::KeyMint::open(&binder)?;
            let hw = service.hardware()?;
            println!("keymint {} version {} at security level {} by {}", hw.name, hw.version, hw.security_level, hw.author);
            if let Some(alias) = alias {
                let held = skyward_crypto::keystore2::key_blob(Path::new(skyward_crypto::keystore2::DATABASE), &alias)?;
                println!("{alias} is a key of {} bytes", held.len());
                for (tag, value) in service.authorizations(&held, &[])? {
                    println!("  tag {tag} = {value} ({value:#x})");
                }
                match service.usable(&held, &[]) {
                    Ok(()) => println!("the key service unwraps it and will use it"),
                    Err(e) => println!("the key service will not use it: {e:#}"),
                }
                return Ok(());
            }
            let stored = skyward_crypto::keystore::StoredKey::load(&key)?;
            for (tag, value) in stored.authorizations(&service)? {
                println!("  tag {tag} = {value}");
            }
            let raw = stored.unwrap(skyward_crypto::keystore::Unwrap::Hardware(&service))?;
            println!("{} holds a key of {} bytes", key.display(), raw.len());
            Ok(())
        }
        #[cfg(target_os = "android")]
        Cmd::Gatekeeper => {
            let (binder, hardware) = (skyward_binder::driver::Binder::open()?, skyward_binder::driver::Binder::hardware()?);
            let gatekeeper = skyward_crypto::gatekeeper::Gatekeeper::open(&binder, &hardware)?;
            println!("the credential service answers for {}", gatekeeper.serves()?);
            match gatekeeper.version() {
                Ok(Some(version)) => println!("it serves version {version} of that interface"),
                Ok(None) => println!("it numbers its version in its own name"),
                Err(e) => println!("it will not say which version it serves: {e:#}"),
            }
            match gatekeeper.verify(NOBODY, &[], &[]) {
                Ok(_) => println!("it took a credential belonging to no one"),
                Err(e) => println!("asked about a credential belonging to no one it says: {e:#}"),
            }
            Ok(())
        }
        #[cfg(target_os = "android")]
        Cmd::Weaver => {
            let binder = skyward_binder::driver::Binder::open()?;
            let c = skyward_crypto::weaver::Weaver::open(&binder)?.config()?;
            println!("the weaver has {} slots, keeps keys of {} bytes and values of {} bytes", c.slots, c.key_bytes, c.value_bytes);
            Ok(())
        }
        #[cfg(target_os = "android")]
        Cmd::Data { close: true, .. } => {
            wipe::release_data()?;
            println!("the data partition is closed");
            Ok(())
        }
        #[cfg(target_os = "android")]
        Cmd::Data { credential, close: false } => {
            use skyward_crypto::data;
            let binder = skyward_binder::driver::Binder::open()?;
            let service = match data::keyed()? {
                true => Some(skyward_crypto::keymint::KeyMint::open(&binder)?),
                false => None,
            };
            let opening = data::open_without_credential(service.as_ref())?;
            match &opening.mounted {
                Some(mounted) => {
                    if let Some(checked) = &mounted.checked {
                        print!("{}", checked.said);
                        println!("the check of {} ended with {}", mounted.mapped.display(), checked.status);
                    }
                    println!("{} holds {} at {}", mounted.mapped.display(), mounted.filesystem, data::MOUNT);
                }
                None => println!("{} is mounted already", data::MOUNT),
            }
            let mut closed = opening.closed;
            let asked = closed.iter().find(|c| !c.made_up).map(|c| c.user);
            if let (Some(credential), Some(user), Some(service)) = (&credential, asked, &service) {
                closed = data::unlock(service, &closed, user, credential.as_bytes())?;
            }
            for c in &closed {
                match &c.why {
                    Some(why) => println!("user {}'s own files stay closed: {why}", c.user),
                    None => println!("user {}'s own files stay closed", c.user),
                }
            }
            if closed.is_empty() {
                println!("every user's own files can be read");
            }
            Ok(())
        }
        #[cfg(target_os = "android")]
        Cmd::Ui { config, font, mono, unlock, dump } => {
            let cfg = DeviceConfig::load(&config)?;
            let start = if unlock { skyward_ui::app::Screen::Decrypt } else { skyward_ui::app::Screen::Home };
            let mut programs = cfg.services.clone();
            match booted_slot().and_then(|slot| keys::found(slot, secure::libraries()?.as_deref())?.steps) {
                Ok(steps) => programs.extend(keys::programs(&steps)),
                Err(e) => eprintln!("the programs of the phone's keys are not known: {e:#}"),
            }
            let kept = settings::read()?;
            skyward_sys::usb::set_adb(kept.adb());
            ui::run(&cfg, &programs, &font, &mono, kept, bcb::Request::default(), start, dump.as_deref())
        }
    }
}

fn booted_slot() -> Result<skyward_vab::Slot> {
    skyward_vab::current_slot()?.context("not an A/B device")
}

fn lp(super_dev: &Path, slot: Option<u32>) -> Result<()> {
    let slot = match slot {
        Some(n) => n,
        None => booted_slot()?.number(),
    };
    let md = skyward_lp::read(super_dev, slot)?;
    let g = md.geometry;
    println!("slot {slot}: version {}.{}, flags {:#x}", md.major_version, md.minor_version, md.header_flags);
    println!(
        "geometry: {} metadata slots of {} bytes, logical block {} bytes",
        g.metadata_slot_count, g.metadata_max_size, g.logical_block_size
    );
    for d in &md.damaged {
        println!("damaged: {d}");
    }
    for d in &md.block_devices {
        println!(
            "device {}: first sector {}, {} bytes, alignment {} offset {}",
            d.partition_name, d.first_logical_sector, d.size, d.alignment, d.alignment_offset
        );
    }
    for gr in &md.groups {
        println!("group {}: max {} bytes", gr.name, gr.maximum_size);
    }
    for p in &md.partitions {
        println!(
            "partition {} group {} attributes {:#x}, {} bytes",
            p.name, md.groups[p.group].name, p.attributes, p.bytes()
        );
        let mut start = 0;
        for e in &p.extents {
            let end = start + e.sectors() - 1;
            match *e {
                skyward_lp::Extent::Linear { device, sector, .. } => {
                    println!("  {start} .. {end} linear {} {sector}", md.block_devices[device].partition_name)
                }
                skyward_lp::Extent::Zero { .. } => println!("  {start} .. {end} zero"),
            }
            start = end + 1;
        }
    }
    Ok(())
}

/// The folders of the module sources the configuration lists, in the
/// order a module is looked for in them.
fn module_folders(cfg: &DeviceConfig) -> Result<Vec<PathBuf>> {
    let mut dirs: Vec<PathBuf> = cfg.modules.sources.iter().map(|s| skyward_modules::source_dir(s)).collect::<Result<_>>()?;
    if cfg.device.codename != "marble" { return Ok(dirs); }
    dirs.retain(|p| p != Path::new("/lib/modules"));
    for base in ["vendor_dlkm", "vendor", "system_dlkm"] {
        add_module_dirs(&mut dirs, &skyward_vab::mount_point(base));
    }
    Ok(marble_module_folders(cfg, dirs)?.0)
}

fn add_module_dirs(dirs: &mut Vec<PathBuf>, root: &Path) {
    for path in [root.join("lib/modules"), root.join("flatten/lib/modules")] {
        if !dirs.contains(&path) { dirs.push(path); }
    }
}

fn matches_embedded_release(dir: &Path, release: &str) -> bool {
    std::fs::read(dir.join("dwc3-msm.ko")).is_ok_and(|bytes| {
        bytes.split(|&b| b == 0).filter_map(|field| field.strip_prefix(b"vermagic="))
            .any(|v| v.split(|&b| b == b' ').next() == Some(release.as_bytes()))
    })
}

fn marble_module_folders(cfg: &DeviceConfig, dirs: Vec<PathBuf>) -> Result<(Vec<PathBuf>, usize)> {
    use std::os::unix::fs::MetadataExt;
    let running = std::fs::read_to_string("/proc/sys/kernel/osrelease")?;
    let release = running.trim();
    anyhow::ensure!(cfg.modules.supports_kernel(release), "wrong module profile");
    let root = Path::new("/tmp/vendor_modules");
    let mut first = Vec::new();
    if let Ok(slot) = booted_slot()
        && std::fs::symlink_metadata(root).is_ok_and(|m| m.is_dir() && m.uid() == 0 && m.mode() & 0o077 == 0)
        && std::fs::read_to_string(root.join("ready")).is_ok_and(|s| s.trim() == format!("{} {release}", slot.suffix()))
    {
        first.push(root.join("lib/modules").join(release));
    }
    first.push(PathBuf::from("/lib/modules"));
    first.extend(dirs);
    let live = first.len();
    let legacy = Path::new("/").join(ramdisk::MARBLE_FASTBOOT_MODULES);
    if release.starts_with("6.6.") && matches_embedded_release(&legacy, release) {
        first.push(legacy);
    }
    first.push(PathBuf::from(if release.starts_with("5.10.") { "/lib/modules/5.10" } else { "/lib/modules/6.6" }));
    Ok((first, live))
}

#[cfg(target_os = "android")]
fn marble_motor(cfg: &DeviceConfig) {
    if cfg.haptics.is_some() && !Path::new("/sys/module/qcom_hv_haptics").exists()
        && let Err(e) = load_modules(cfg, &["qcom-hv-haptics".into()])
    {
        let _ = skyward_sys::kmsg(&format!("Marble haptics driver unavailable: {e:#}"));
    }
}

#[cfg(any(target_os = "android", test))]
fn motor_retry(attempt: usize, elapsed_ms: u64) -> bool {
    [1000, 2000, 4000, 8000, 16000].get(attempt).is_some_and(|delay| elapsed_ms >= *delay)
}

#[test]
fn motor_probe_is_bounded() {
    for (i, delay) in [1000, 2000, 4000, 8000, 16000].into_iter().enumerate() {
        assert!(!motor_retry(i, delay - 1));
        assert!(motor_retry(i, delay));
    }
    assert!(!motor_retry(5, u64::MAX));
}

/// Load `names` from the module sources the configuration lists.
fn load_modules(cfg: &DeviceConfig, names: &[String]) -> Result<Vec<PathBuf>> {
    load_configured_modules(cfg, &module_folders(cfg)?, names)
}

fn load_configured_modules(cfg: &DeviceConfig, dirs: &[PathBuf], names: &[String]) -> Result<Vec<PathBuf>> {
    if cfg.modules.kernel_release.is_some() || cfg.modules.kernel_series.is_some() {
        let running = std::fs::read_to_string("/proc/sys/kernel/osrelease")
            .context("read kernel release before loading modules")?;
        anyhow::ensure!(cfg.modules.supports_kernel(&running), "kernel release does not match the configured module ABI");
    }
    skyward_modules::load(dirs, names)
}

/// Expose vendor/odm firmware blobs (such as Goodix touch firmware & gesture
/// configs `goodix_firmware_TM_Second.bin` / `goodix_cfg_group_TM_Second.bin`)
/// under `/system/etc/firmware` (`/etc/firmware`), which recovery `ueventd`
/// searches first when kernel drivers request firmware.
#[cfg(target_os = "android")]
fn stage_touch_firmware() {
    let dst = Path::new("/system/etc/firmware");
    if std::fs::create_dir_all(dst).is_err() {
        return;
    }
    let mut linked = 0usize;
    for src_dir in [
        "/odm/etc/firmware",
        "/vendor/etc/firmware",
        "/odm/firmware",
        "/vendor/firmware",
        "/vendor/firmware_mnt/image",
    ] {
        let Ok(entries) = std::fs::read_dir(src_dir) else { continue };
        for entry in entries.flatten() {
            let target = dst.join(entry.file_name());
            if std::fs::symlink_metadata(&target).is_err()
                && std::os::unix::fs::symlink(entry.path(), &target).is_ok()
            {
                linked += 1;
            }
        }
    }
    if linked > 0 {
        let _ = skyward_sys::kmsg(&format!(
            "staged {linked} vendor/odm firmware entries into {}",
            dst.display()
        ));
    }
}

#[cfg(target_os = "android")]
fn setup_binderfs() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::io::AsRawFd;
    skyward_sys::kmsg("setup_binderfs: start")?;
    let at = Path::new("/dev/binderfs");
    if !at.exists() {
        std::fs::create_dir_all(at).with_context(|| format!("make {}", at.display()))?;
    }
    let mounted = std::fs::read_to_string("/proc/self/mounts")
        .map(|m| m.lines().any(|l| l.contains(" /dev/binderfs ")))
        .unwrap_or(false);
    if !mounted {
        let src = std::ffi::CString::new("binder").unwrap();
        let tgt = std::ffi::CString::new("/dev/binderfs").unwrap();
        let fstype = std::ffi::CString::new("binder").unwrap();
        let flags: libc::c_ulong = 0;
        let data = std::ptr::null::<libc::c_void>();
        let rc = unsafe { libc::mount(src.as_ptr(), tgt.as_ptr(), fstype.as_ptr(), flags, data) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EBUSY) {
                return Err(err).context("mount binderfs on /dev/binderfs");
            }
        }
        skyward_sys::kmsg("binderfs mounted on /dev/binderfs")?;
    }
    skyward_sys::kmsg("setup_binderfs: opening binder-control")?;
    let control = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/binderfs/binder-control")
        .context("open /dev/binderfs/binder-control")?;
    #[repr(C)]
    struct BinderFsDevice {
        name: [u8; 256],
        major: u32,
        minor: u32,
    }
    const BINDER_CTL_ADD: libc::c_int = 0xC108_6201u32 as libc::c_int;
    for name in ["binder", "hwbinder", "vndbinder"] {
        let node = at.join(name);
        let exists = node.exists();
        skyward_sys::kmsg(&format!("setup_binderfs: {} exists={}", node.display(), exists))?;
        if exists {
            continue;
        }
        let mut dev = BinderFsDevice {
            name: [0u8; 256],
            major: 0,
            minor: 0,
        };
        let bytes = name.as_bytes();
        dev.name[..bytes.len()].copy_from_slice(bytes);
        let rc = unsafe {
            libc::ioctl(control.as_raw_fd(), BINDER_CTL_ADD, &mut dev as *mut BinderFsDevice)
        };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            skyward_sys::kmsg(&format!("setup_binderfs: BINDER_CTL_ADD {name} failed: {err}"))?;
            continue;
        }
        skyward_sys::kmsg(&format!("binderfs made /dev/binderfs/{name}"))?;
    }
    for name in ["binder", "hwbinder", "vndbinder"] {
        let node = at.join(name);
        if node.exists() {
            std::fs::set_permissions(&node, std::fs::Permissions::from_mode(0o666))
                .with_context(|| format!("open {} to every program", node.display()))?;
        }
        let classic = Path::new("/dev").join(name);
        if std::fs::read_link(&classic).ok().as_ref() != Some(&node) {
            if let Ok(meta) = classic.symlink_metadata()
                && meta.file_type().is_symlink()
            {
                std::fs::remove_file(&classic).with_context(|| format!("remove stale {} symlink", classic.display()))?;
            }
            if classic.symlink_metadata().is_err() {
                std::os::unix::fs::symlink(&node, &classic)
                    .with_context(|| format!("point {} at {}", classic.display(), node.display()))?;
                skyward_sys::kmsg(&format!("{} -> {}", classic.display(), node.display()))?;
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "android")]
fn bring_up(cfg: &DeviceConfig, slot: skyward_vab::Slot, found: Result<keys::Found>, start_usb: bool) -> Result<()> {
    let nodes = skyward_sys::ueventd::apply()?;
    skyward_sys::kmsg(&format!("{nodes} device nodes given the owner their phone describes"))?;
    let props = skyward_info::installed_props(slot)?;
    adopt_installed_version(&props)?;
    if let Some(logd) = cfg.logd.clone() {
        let _ = std::thread::Builder::new().name("logd-init".into()).spawn(move || {
            if let Err(e) = start_logd(&logd) {
                let _ = skyward_sys::kmsg(&format!("logd not started: {e:#}"));
            }
        });
    }
    let services: Vec<Started> = cfg.services.iter().filter(|s| s.runs_on(&props)).cloned().map(Started::from).collect();
    std::fs::write(FIRMWARE_FALLBACK, "1").with_context(|| format!("write 1 to {FIRMWARE_FALLBACK}"))?;
    stage_touch_firmware();
    if let Some(firmware) = &cfg.firmware {
        mount_firmware(&firmware.partition)?;
    }
    stage_touch_firmware();
    for name in &cfg.partitions.mounted {
        let at = skyward_block::fstab::mount(name)?;
        skyward_sys::kmsg(&format!("{name} is mounted on {}", at.display()))?;
    }
    for path in load_modules(cfg, &cfg.modules.load)? {
        skyward_sys::kmsg(&format!("loaded {}", path.display()))?;
    }
    if cfg.device.codename == "marble" {
        boot_marble_adsp(cfg, false);
        if !marble_usb_in_host_mode() {
            match ensure_marble_peripheral_udc(std::time::Duration::from_secs(2)) {
                Ok(ctrl) => {
                    let _ = skyward_sys::kmsg(&format!("Marble peripheral UDC ready: {ctrl}"));
                }
                Err(e) => {
                    let _ = skyward_sys::kmsg(&format!("Marble early peripheral UDC deferred: {e:#}"));
                }
            }
        }
        let bg_cfg = cfg.clone();
        let _ = std::thread::Builder::new().name("marble-peripherals".into()).spawn(move || {
            boot_marble_adsp(&bg_cfg, true);
            if !Path::new("/sys/module/qti_battery_charger_main").exists()
                && let Err(e) = load_modules(&bg_cfg, &["qti_battery_charger_main".into()])
            {
                let _ = skyward_sys::kmsg(&format!("battery module: {e:#}"));
            }
            marble_motor(&bg_cfg);
            let _ = skyward_sys::ueventd::apply();
            if start_usb {
                let result = start_marble_usb();
                let _ = skyward_sys::kmsg(&format!("Marble USB after controller load: {result:#?}"));
            }
        });
    }
    #[cfg(target_os = "android")]
    if Path::new("/skyward-diag").exists() {
        let _ = std::thread::Builder::new().name("diag-klog".into()).spawn(|| {
            if let Ok(text) = skyward_sys::kernel_log() {
                let kernel = Path::new("/metadata/skyward-kernel.log");
                let _ = std::fs::write(kernel, &text);
                let _ = skyward_sys::kmsg(&format!("the kernel's log after the modules loaded kept in {}", kernel.display()));
            }
        });
    }
    if cfg.device.codename == "marble" {
        match std::fs::read_link("/sys/bus/spi/devices/spi4.0/driver") {
            Ok(target) => skyward_sys::kmsg(&format!("spi4.0 driver -> {}", target.display()))?,
            Err(e) => skyward_sys::kmsg(&format!("spi4.0 has no driver: {e}"))?,
        }
        match std::fs::read_to_string("/sys/bus/spi/devices/spi4.0/modalias") {
            Ok(m) => skyward_sys::kmsg(&format!("spi4.0 modalias: {}", m.trim()))?,
            Err(e) => skyward_sys::kmsg(&format!("spi4.0 modalias not readable: {e}"))?,
        }
        match std::fs::read_dir("/sys/bus/spi/drivers/gtx8_spi") {
            Ok(entries) => {
                let names: Vec<String> = entries.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
                skyward_sys::kmsg(&format!("gtx8_spi driver holds: {}", names.join(", ")))?
            }
            Err(e) => skyward_sys::kmsg(&format!("gtx8_spi driver not there: {e}"))?,
        }
    }
    if let Ok(dir) = std::fs::read_dir("/dev/input") {
        let names: Vec<String> = dir.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        skyward_sys::kmsg(&format!("/dev/input holds: {}", names.join(", ")))?;
    }
    match skyward_sys::ueventd::apply() {
        Ok(nodes) => skyward_sys::kmsg(&format!("{nodes} device nodes given their owner once the modules loaded"))?,
        Err(e) => skyward_sys::kmsg(&format!("device nodes not given their owner after the modules loaded: {e:#}"))?,
    }
    for node in ["/dev/dri/card0", "/dev/graphics/fb0"] {
        match std::fs::metadata(node) {
            Ok(m) => {
                use std::os::unix::fs::MetadataExt;
                skyward_sys::kmsg(&format!("{node} is there, {} bytes, mode {:o}", m.size(), m.mode()))?
            }
            Err(e) => skyward_sys::kmsg(&format!("{node} is not there: {e}"))?,
        }
    }
    if !cfg.owners.is_empty() {
        let handed = hand_over(&cfg.owners)?;
        skyward_sys::kmsg(&format!("{handed} of the phone's own files handed to the accounts its init gives them"))?;
    }
    if let Some(libraries) = &cfg.libraries {
        place_libraries(libraries)?;
    }
    let (described, found) = match found {
        Ok(found) => (found.described, found.steps),
        Err(e) => (Vec::new(), Err(e)),
    };
    let key_programs = found.as_deref().map(keys::programs).unwrap_or_default();
    let programs = || services.iter().map(|p| &p.service).chain(&key_programs);
    let hardware: Vec<String> = programs().filter_map(|s| s.ready_hardware_service.clone()).collect();
    skyward_sys::kmsg(&format!("bring_up: {} hardware services to prepare", hardware.len()))?;
    if !hardware.is_empty() {
        setup_binderfs().context("set up binderfs for the phone's hardware services")?;
        secure::prepare_hardware_directory(&hardware)?;
        skyward_sys::kmsg("the directory for the phone's hardware services can run")?;
    }
    let mut registering: Vec<String> = programs().flat_map(|s| s.ready_service.iter().chain(&s.registers).cloned()).collect();
    if found.as_deref().is_ok_and(keys::serves_elements) {
        registering.push(skyward_omapi::SERVICE.to_string());
    }
    registering.extend(cfg.wlan.iter().map(|w| w.service.clone()));
    let mut told = registering.clone();
    told.extend(described.into_iter().filter(|name| !registering.contains(name)));
    if !told.is_empty() {
        if cfg.device.codename == "marble" {
            setup_binderfs().context("set up binderfs before starting servicemanager")?;
            secure::prepare_runtime()?;
        }
        secure::publish_descriptions(&told, cfg.device.codename == "marble")?;
        skyward_sys::kmsg(&format!("the service directory is told of {} of the phone's own services", told.len()))?;
    }
    let libraries = secure::libraries()?;
    if let Some(dir) = &libraries {
        skyward_sys::kmsg(&format!("the phone's own libraries are at {}", dir.display()))?;
    }
    services::start(&services, libraries.as_deref())?;
    let steps = found.context("make out from the phone's partitions how its keys are used")?;
    for line in keys::describe(&steps) {
        skyward_sys::kmsg(&format!("for the phone's keys: {}", line.replace("\n  ", ", ")))?;
    }
    keys::start(&steps, &module_folders(cfg)?)?;
    agree_on_the_notes_key(&registering)
}

#[cfg(target_os = "android")]
const FILES_MADE: std::time::Duration = std::time::Duration::from_secs(5);

#[cfg(target_os = "android")]
fn hand_over(owners: &[skyward_config::Owners]) -> Result<usize> {
    use skyward_sys::ueventd;
    use std::os::unix::fs::PermissionsExt;
    let known = ueventd::accounts(&ueventd::PASSWD_FILES.iter().chain(&ueventd::GROUP_FILES).copied().collect::<Vec<_>>());
    let id = |name: &str| ueventd::account(&known, name).with_context(|| format!("the phone has no account named {name}"));
    let mut handed = 0;
    for run in owners {
        let (uid, gid) = (id(&run.user)?, id(&run.group)?);
        for path in &run.paths {
            skyward_sys::wait_file(Path::new(path), FILES_MADE).context("wait for a file the modules just loaded make")?;
            std::os::unix::fs::chown(path, Some(uid), Some(gid)).with_context(|| format!("give {path} to {}:{}", run.user, run.group))?;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(run.mode))
                .with_context(|| format!("give {path} the mode {:o}", run.mode))?;
            handed += 1;
        }
    }
    Ok(handed)
}

#[cfg(target_os = "android")]
const RECOVERY_LIBRARIES: &str = "/system/lib64";

#[cfg(target_os = "android")]
const LOGD_READY: std::time::Duration = std::time::Duration::from_secs(5);

#[cfg(target_os = "android")]
fn start_logd(logd: &skyward_config::Logd) -> Result<()> {
    for library in &logd.libraries {
        services::place(Path::new(library), Path::new(RECOVERY_LIBRARIES))?;
    }
    skyward_sys::set_prop("ctl.start", "logd")?;
    skyward_sys::wait_prop("logd.ready", "true", LOGD_READY)?;
    skyward_sys::kmsg(&format!("logd runs with {} libraries of the installed system", logd.libraries.len()))
}

#[cfg(target_os = "android")]
fn place_libraries(libraries: &skyward_config::Libraries) -> Result<()> {
    for library in &libraries.paths {
        services::place(Path::new(library), Path::new(RECOVERY_LIBRARIES))?;
    }
    skyward_sys::kmsg(&format!("{} of the phone's own libraries put beside the recovery's", libraries.paths.len()))
}

#[cfg(target_os = "android")]
fn agree_on_the_notes_key(registered: &[String]) -> Result<()> {
    let interface = format!("{}/", skyward_crypto::sharedsecret::INTERFACE);
    let names: Vec<String> = registered.iter().filter(|n| n.starts_with(&interface)).cloned().collect();
    if names.is_empty() {
        return Ok(());
    }
    let binder = skyward_binder::driver::Binder::open()?;
    let agreed = skyward_crypto::sharedsecret::agree(&binder, &names)?;
    skyward_sys::kmsg(&format!("{agreed} of the secure world agreed on the key it signs its notes with"))
}

#[cfg(target_os = "android")]
const NOBODY: u32 = u32::MAX;

#[cfg(target_os = "android")]
const FIRMWARE_FALLBACK: &str = "/proc/sys/kernel/firmware_config/force_sysfs_fallback";

#[cfg(target_os = "android")]
const FIRMWARE_CLASS_PATH: &str = "/sys/module/firmware_class/parameters/path";

#[cfg(target_os = "android")]
const FIRMWARE_SHOWN: &str = "/firmware";

#[cfg(target_os = "android")]
fn mount_firmware(partition: &str) -> Result<()> {
    let at = skyward_block::fstab::mount(partition)?;
    let shown = Path::new(FIRMWARE_SHOWN);
    if !skyward_block::mount::is_mount_point(shown)? {
        std::fs::create_dir_all(shown).with_context(|| format!("make {}", shown.display()))?;
        skyward_block::mount::bind(&at, shown)?;
    }
    skyward_sys::kmsg(&format!("{partition} is mounted on {}, shown at {}", at.display(), shown.display()))
}

#[cfg(target_os = "android")]
const BUILD_VERSION: [&str; 3] = ["ro.build.version.release", "ro.build.version.security_patch", "ro.vendor.build.security_patch"];

#[cfg(target_os = "android")]
fn adopt_installed_version(props: &std::collections::HashMap<String, String>) -> Result<()> {
    for name in BUILD_VERSION {
        let value = props.get(name).with_context(|| format!("the installed system says no {name}"))?;
        if skyward_sys::prop(name).as_ref() != Some(value) {
            skyward_sys::set_prop(name, value)?;
        }
        anyhow::ensure!(
            skyward_sys::prop(name).as_ref() == Some(value),
            "{name} does not match the installed system after setting it"
        );
        skyward_sys::kmsg(&format!("{name} is the installed system's {value}"))?;
    }
    Ok(())
}

fn keep_diagnostic_log() -> Result<()> {
    let at = skyward_block::fstab::mount("metadata").context("mount the metadata partition")?;
    let kept = at.join("skyward-diag.log");
    skyward_sys::keep_log_also(&kept).with_context(|| format!("keep the log in {}", kept.display()))?;
    skyward_sys::kmsg(&format!("diagnostic log kept in {}", kept.display()))?;
    #[cfg(target_os = "android")]
    {
        let kernel = at.join("skyward-kernel.log");
        if let Ok(text) = skyward_sys::kernel_log() {
            std::fs::write(&kernel, text).with_context(|| format!("write {}", kernel.display()))?;
            skyward_sys::kmsg(&format!("the kernel's log kept in {}", kernel.display()))?;
        }
    }
    #[cfg(not(target_os = "android"))]
    let _ = &at;
    Ok(())
}

fn recovery() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    skyward_sys::keep_log(Path::new(skyward_sys::LIVE_LOG))?;
    let diag = Path::new("/skyward-diag").exists();
    if diag && let Err(e) = keep_diagnostic_log() {
        let _ = skyward_sys::kmsg(&format!("the diagnostic log was not kept: {e:#}"));
    }
    let run = || -> Result<()> {
        skyward_block::fstab::mount("metadata").context("mount the metadata partition for the recovery's own folder")?;
        std::fs::create_dir_all(skyward_sys::RUN).with_context(|| format!("make {}", skyward_sys::RUN))?;
        std::fs::set_permissions(skyward_sys::RUN, std::fs::Permissions::from_mode(0o755))
            .with_context(|| format!("open {} to the recovery's other users", skyward_sys::RUN))?;
        let mut cfg = DeviceConfig::load(Path::new("/").join(ramdisk::CONFIG))?;
        if cfg.device.codename == "marble" {
            let release = std::fs::read_to_string("/proc/sys/kernel/osrelease")?;
            if release.starts_with("5.10.") {
                cfg = DeviceConfig::load("/skyward/marble-510.toml")?;
                anyhow::ensure!(cfg.device.codename == "marble" && cfg.modules.supports_kernel(&release),
                                "wrong Marble 5.10 driver profile");
            }
        }
        if cfg.device.codename == "marble" {
            if !Path::new("/tmp/vendor_modules").exists() {
                let rc = std::process::Command::new("/system/bin/sh").arg("/skyward/load-marble.sh").status();
                let _ = skyward_sys::kmsg(&format!("vendor_boot staging retry {rc:?}"));
            }
            let _ = skyward_sys::kmsg(&format!("Marble module order {:?}", module_folders(&cfg)));
        }
        #[cfg(target_os = "android")]
        let kept = settings::read()?;
        #[cfg(target_os = "android")]
        skyward_sys::usb::set_adb(kept.adb());
        let rest = skyward_sys::usb::resting();
        if cfg.device.codename != "marble" {
            if skyward_sys::prop("sys.usb.state").is_some_and(|s| s != rest) {
                skyward_sys::usb::set("none", std::time::Duration::from_secs(5))?;
            }
            if rest != "none" {
                skyward_sys::set_prop("sys.usb.config", rest)?;
            }
        }
        let misc = bcb::misc();
        let message = bcb::read(&misc)?;
        let request = message.request();
        if !request.work.lasts() {
            bcb::clear(&misc)?;
        }
        skyward_sys::kmsg(&format!(
            "{} {} recovery up, misc command {:?} args {:?}, asking for {:?}",
            cfg.device.codename,
            skyward_info::VERSION,
            message.command,
            message.args,
            request.work
        ))?;
        if !request.unknown.is_empty() {
            skyward_sys::kmsg(&format!("misc arguments this recovery does not know: {:?}", request.unknown))?;
        }
        if request.work == bcb::Work::Exit {
            return skyward_sys::power(if request.shutdown_after { Power::Off } else { Power::System });
        }
        #[cfg(target_os = "android")]
        if let bcb::Work::Update(update) = &request.work
            && update.retry == 0
            && !ui::panicked()
        {
            bcb::write(&misc, &message.with_retry(1))?;
        }
        #[cfg(target_os = "android")]
        match skyward_sys::cpu::boost_performance() {
            Ok(done) => skyward_sys::kmsg(&format!("performance & I/O boost active: {}", done.join(", ")))?,
            Err(e) => skyward_sys::kmsg(&format!("performance & I/O boost incomplete: {e:#}"))?,
        }
        #[cfg(target_os = "android")]
        {
            use skyward_ui::app::Screen;
            let mut programs = cfg.services.clone();
            let allow_usb_bind = !matches!(request.work, bcb::Work::Fastboot | bcb::Work::Sideload { .. } | bcb::Work::Rescue);
            if cfg.device.codename == "marble" && request.work == bcb::Work::Fastboot {
                prepare_marble_fastboot(&cfg)?;
            } else if !matches!(request.work, bcb::Work::Fastboot | bcb::Work::WipeAb { .. } | bcb::Work::UnshareBlocks) {
                programs.extend(prepare(&cfg, booted_slot()?, allow_usb_bind)?);
            }
            // Spawn RTC clock sync after prepare() so `persist` is already
            // mounted RW by bring_up() rather than racing RO vs RW (`EBUSY`).
            let _ = std::thread::Builder::new().name("rtc-clock".into()).spawn(|| {
                match skyward_sys::clock::set_from_rtc() {
                    Ok(ms) => { let _ = skyward_sys::kmsg(&format!("clock set to {} ms from the RTC and persist", ms)); }
                    Err(e) => { let _ = skyward_sys::kmsg(&format!("clock not set: {e:#}")); }
                }
            });
            if cfg.device.codename != "marble" && kept.adb() && allow_usb_bind {
                let _ = skyward_sys::set_prop("sys.usb.ffs.ready", "1");
                let rest = skyward_sys::usb::resting();
                if rest != "none"
                    && let Err(e) = skyward_sys::set_prop("sys.usb.config", rest)
                {
                    skyward_sys::kmsg(&format!("the USB port was not asked for {rest} again: {e:#}"))?;
                }
            }
            let is_marble = cfg.device.codename == "marble";
            let _ = std::thread::Builder::new().name("boot-logs".into()).spawn(move || {
                if is_marble {
                    keep_marble_boot_log();
                }
                skyward_install::save_run_logs_best_effort();
            });
            let root = Path::new("/");
            ui::run(&cfg, &programs, &root.join(ramdisk::FONT), &root.join(ramdisk::MONO), kept, request, Screen::Home, None)
        }
        #[cfg(not(target_os = "android"))]
        {
            anyhow::bail!("the recovery service runs only on Android")
        }
    };
    run().inspect_err(|e| {
        let _ = skyward_sys::kmsg(&format!("recovery failed: {e:#}"));
    })
}

#[cfg(target_os = "android")]
fn prepare(cfg: &DeviceConfig, slot: skyward_vab::Slot, start_usb: bool) -> Result<Vec<skyward_config::Service>> {
    match skyward_vab::mount_partitions(slot) {
        Ok(mounts) => {
            for d in &mounts.damaged {
                skyward_sys::kmsg(&format!("super: {d}"))?;
            }
            for m in &mounts.partitions {
                skyward_sys::kmsg(&format!("mounted {} on {} ({})", m.partition, m.mount_point.display(), m.filesystem))?;
            }
            let found = secure::libraries().and_then(|libraries| keys::found(slot, libraries.as_deref()));
            let steps = found.as_ref().ok().and_then(|found| found.steps.as_deref().ok());
            let programs = steps.map(keys::programs).unwrap_or_default();
            if let Err(e) = bring_up(cfg, slot, found, start_usb) {
                skyward_sys::kmsg(&format!("devices not brought up: {e:#}"))?;
            }
            Ok(programs)
        }
        Err(e) => {
            skyward_sys::kmsg(&format!("partitions not mounted: {e:#}"))?;
            if cfg.device.codename == "marble" {
                if let Some(firmware) = &cfg.firmware { let _ = mount_firmware(&firmware.partition); }
                stage_touch_firmware();
                let _ = std::fs::write(FIRMWARE_FALLBACK, "1");
                if let Err(e) = load_modules(cfg, &cfg.modules.load) { let _ = skyward_sys::kmsg(&format!("driver fallback: {e:#}")); }
                let _ = skyward_sys::ueventd::apply();
                boot_marble_adsp(cfg, false);
                if !marble_usb_in_host_mode() {
                    let _ = ensure_marble_peripheral_udc(std::time::Duration::from_secs(2));
                }
                let bg_cfg = cfg.clone();
                let _ = std::thread::Builder::new().name("marble-fallback-peripherals".into()).spawn(move || {
                    boot_marble_adsp(&bg_cfg, true);
                    marble_motor(&bg_cfg);
                    let _ = skyward_sys::ueventd::apply();
                    if start_usb {
                        let _ = start_marble_usb();
                    }
                });
            }
            Ok(Vec::new())
        }
    }
}

#[cfg(any(target_os = "android", test))]
fn fastboot_driver_partitions(state: &Result<SnapshotState>) -> &'static [&'static str] {
    match state {
        Ok(SnapshotState::None) => &["vendor_dlkm", "vendor", "system_dlkm"],
        _ => &[],
    }
}

#[cfg(target_os = "android")]
fn fastboot_drivers(cfg: &DeviceConfig, slot: skyward_vab::Slot, parts: &[&str], mut dirs: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
    use skyward_block::{dm, mount};

    let (search, live) = marble_module_folders(cfg, dirs.clone())?;
    if parts.is_empty() || skyward_modules::priority_plan(&search[..live], &cfg.modules.load, &Default::default()).is_ok() {
        let _ = skyward_sys::kmsg(&format!("Marble Fastbootd module search: {search:?}"));
        return load_configured_modules(cfg, &search, &cfg.modules.load);
    }
    let (part, more) = (parts[0], &parts[1..]);
    let source = format!("{part}{}", slot.suffix());
    let name = format!("skyward-fb-{source}");
    if dm::status(&source)?.is_some() {
        let _ = skyward_sys::kmsg(&format!("Marble Fastbootd skipping existing mapping {source}"));
        return fastboot_drivers(cfg, slot, more, dirs);
    }
    anyhow::ensure!(dm::status(&name)?.is_none(), "stale Fastbootd driver mapping {name}");
    let point = tempfile::Builder::new().prefix("skyward-fb-").tempdir_in("/tmp")?;
    let whole = match skyward_vab::map_whole(slot, part, &name, true) {
        Ok(whole) => whole,
        Err(e) => {
            let _ = skyward_sys::kmsg(&format!("Marble Fastbootd {source} unavailable: {e:#}"));
            anyhow::ensure!(dm::status(&name)?.is_none(), "{name} left mapped after {e:#}");
            return fastboot_drivers(cfg, slot, more, dirs);
        }
    };
    let result = match mount::mount_ro(&whole.device, point.path()) {
        Ok(fs) => {
            let point = point.keep();
            let _ = skyward_sys::kmsg(&format!("Marble Fastbootd {source} read-only at {} ({fs})", point.display()));
            add_module_dirs(&mut dirs, &point);
            let loaded = fastboot_drivers(cfg, slot, more, dirs.clone());
            if let Err(e) = mount::umount(&point) {
                let _ = skyward_sys::kmsg(&format!("Marble Fastbootd driver load: {loaded:?}"));
                return Err(e).with_context(|| format!("refusing Fastbootd while {name} remains mounted"));
            }
            let _ = std::fs::remove_dir(&point);
            Some(loaded)
        }
        Err(e) => {
            let _ = skyward_sys::kmsg(&format!("Marble Fastbootd cannot mount {source}: {e:#}"));
            None
        }
    };
    if let Some(Err(e)) = &result {
        let _ = skyward_sys::kmsg(&format!("Marble Fastbootd driver load: {e:#}"));
    }
    skyward_vab::unmap_whole(&whole)?;
    anyhow::ensure!(dm::status(&name)?.is_none(), "temporary driver mapping {name} is still busy");
    match result {
        Some(loaded) => loaded,
        None => fastboot_drivers(cfg, slot, more, dirs),
    }
}

#[cfg(target_os = "android")]
fn prepare_marble_fastboot(cfg: &DeviceConfig) -> Result<()> {
    std::fs::write(FIRMWARE_FALLBACK, "1").with_context(|| format!("write 1 to {FIRMWARE_FALLBACK}"))?;
    if let Some(firmware) = &cfg.firmware { mount_firmware(&firmware.partition)?; }
    stage_touch_firmware();
    let slot = booted_slot()?;
    let state = skyward_vab::snapshot_state();
    let parts = fastboot_driver_partitions(&state);
    let _ = skyward_sys::kmsg(&format!("Marble Fastbootd slot {slot:?}, snapshot {state:?}, allowed sources {parts:?}"));
    for path in fastboot_drivers(cfg, slot, parts, Vec::new())? {
        skyward_sys::kmsg(&format!("Marble Fastbootd loaded {}", path.display()))?;
    }
    skyward_sys::ueventd::apply()?;
    let timeout = std::time::Duration::from_secs(5);
    skyward_sys::wait_file(Path::new("/dev/dri/card0"), timeout).context("wait for the Marble Fastbootd display")?;
    wait_marble_udc(timeout, true, true)?;
    anyhow::ensure!(
        Path::new("/config/usb_gadget/g1/functions/ffs.fastboot").is_dir(),
        "init did not create the Fastboot function"
    );
    skyward_sys::kmsg("Marble Fastbootd display and USB controller are ready")
}

#[cfg(any(target_os = "android", test))]
fn sanitize_adsp_fw_name(raw: &[u8]) -> Option<String> {
    let trimmed = std::str::from_utf8(raw).ok()?.trim_end_matches('\0').trim();
    if trimmed.is_empty()
        || trimmed.contains('/')
        || trimmed.contains('\0')
        || trimmed.contains("..")
    {
        return None;
    }
    Some(trimmed.to_string())
}

#[cfg(any(target_os = "android", test))]
fn find_dt_property(dir: &Path, prop_name: &str, max_depth: usize) -> Option<Vec<u8>> {
    let candidate = dir.join(prop_name);
    if candidate.is_file()
        && let Ok(bytes) = std::fs::read(&candidate)
    {
        return Some(bytes);
    }
    if max_depth == 0 {
        return None;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return None;
    };
    let mut subdirs: Vec<PathBuf> = entries
        .flatten()
        .filter_map(|e| {
            let ft = e.file_type().ok()?;
            (ft.is_dir() && !ft.is_symlink()).then(|| e.path())
        })
        .collect();
    subdirs.sort();
    for sub in subdirs {
        if let Some(found) = find_dt_property(&sub, prop_name, max_depth - 1) {
            return Some(found);
        }
    }
    None
}

/// Discover Marble's ADSP firmware filename from Device Tree `adsp-fw-name`
/// (Marble's `DTBO[2]` sets `adsp-fw-name = "adsp2.mdt"` on `adsp_loader`),
/// falling back to `"adsp2.mdt"` when present in the mounted firmware dirs.
#[cfg(any(target_os = "android", test))]
fn discover_marble_adsp_fw_name(dt_root: &Path, fw_dirs: &[&Path]) -> Option<String> {
    for rel in [
        "soc/qcom,msm-adsp-loader/adsp-fw-name",
        "soc/qcom,adsp-loader/adsp-fw-name",
        "soc/adsp_loader/adsp-fw-name",
        "soc/adsp-loader/adsp-fw-name",
    ] {
        let p = dt_root.join(rel);
        if let Ok(bytes) = std::fs::read(&p)
            && let Some(name) = sanitize_adsp_fw_name(&bytes)
        {
            return Some(name);
        }
    }
    let soc = dt_root.join("soc");
    if soc.is_dir()
        && let Some(bytes) = find_dt_property(&soc, "adsp-fw-name", 3)
        && let Some(name) = sanitize_adsp_fw_name(&bytes)
    {
        return Some(name);
    }
    if let Some(bytes) = find_dt_property(dt_root, "adsp-fw-name", 3)
        && let Some(name) = sanitize_adsp_fw_name(&bytes)
    {
        return Some(name);
    }
    for dir in fw_dirs {
        if dir.join("adsp2.mdt").is_file() {
            return Some("adsp2.mdt".to_string());
        }
    }
    None
}

#[cfg(target_os = "android")]
fn ensure_marble_firmware_search_path(cfg: &DeviceConfig) {
    let _ = std::fs::write(FIRMWARE_FALLBACK, "1");
    let has_image = Path::new("/vendor/firmware_mnt/image").is_dir()
        || Path::new("/firmware/image").is_dir();
    if !has_image
        && let Some(firmware) = &cfg.firmware
        && let Err(e) = mount_firmware(&firmware.partition)
    {
        let _ = skyward_sys::kmsg(&format!(
            "Marble firmware mount ({}) deferred: {e:#}",
            firmware.partition
        ));
    }
    stage_touch_firmware();
    let preferred = [
        "/vendor/firmware_mnt/image",
        "/firmware/image",
        "/vendor/firmware",
    ]
    .into_iter()
    .find(|dir| Path::new(dir).is_dir());
    if let Some(dir) = preferred
        && Path::new(FIRMWARE_CLASS_PATH).exists()
    {
        let current = std::fs::read_to_string(FIRMWARE_CLASS_PATH).unwrap_or_default();
        if current.trim() != dir {
            match std::fs::write(FIRMWARE_CLASS_PATH, dir) {
                Ok(()) => {
                    let _ = skyward_sys::kmsg(&format!("firmware_class.path set to {dir}"));
                }
                Err(e) => {
                    let _ = skyward_sys::kmsg(&format!("firmware_class.path not set to {dir}: {e}"));
                }
            }
        }
    }
}

/// Start Marble's ADSP PAS remoteproc so `qti_pmic_glink`, `ucsi_qti_glink`,
/// and `qti_battery_charger_main` come online to negotiate Type-C CC OTG host
/// role and supply 5V VBUS boost to USB OTG drives.
#[cfg(target_os = "android")]
fn boot_marble_adsp(cfg: &DeviceConfig, retry_only_offline: bool) {
    let mut fw_search_ready = false;
    if !retry_only_offline {
        ensure_marble_firmware_search_path(cfg);
        fw_search_ready = true;
        let legacy_boot = Path::new("/sys/kernel/boot_adsp/boot");
        if legacy_boot.exists() {
            let _ = std::fs::write(legacy_boot, "1");
        }
    }
    let Ok(entries) = std::fs::read_dir("/sys/class/remoteproc") else {
        return;
    };
    let fw_dirs = [
        Path::new("/vendor/firmware_mnt/image"),
        Path::new("/firmware/image"),
        Path::new("/vendor/firmware"),
        Path::new("/system/etc/firmware"),
    ];
    let mut desired_fw: Option<Option<String>> = None;
    for entry in entries.flatten() {
        let rproc = entry.path();
        let name = std::fs::read_to_string(rproc.join("name")).unwrap_or_default();
        let fw_path = rproc.join("firmware");
        let mut fw = std::fs::read_to_string(&fw_path).unwrap_or_default();
        if !name.to_ascii_lowercase().contains("adsp") && !fw.to_ascii_lowercase().contains("adsp") {
            continue;
        }
        let state_path = rproc.join("state");
        let state = std::fs::read_to_string(&state_path).unwrap_or_default();
        let trimmed = state.trim();
        if matches!(trimmed, "running" | "attached") {
            if !retry_only_offline {
                let _ = skyward_sys::kmsg(&format!(
                    "Marble ADSP remoteproc {} ({}, fw={}) already {trimmed}",
                    rproc.display(),
                    name.trim(),
                    fw.trim()
                ));
            }
            continue;
        }
        if retry_only_offline && trimmed != "offline" {
            continue;
        }
        if !fw_search_ready {
            ensure_marble_firmware_search_path(cfg);
            fw_search_ready = true;
        }
        let target_fw = desired_fw
            .get_or_insert_with(|| discover_marble_adsp_fw_name(Path::new("/proc/device-tree"), &fw_dirs))
            .as_deref();
        if let Some(target_fw) = target_fw
            && fw.trim() != target_fw
        {
            match std::fs::write(&fw_path, target_fw) {
                Ok(()) => {
                    let _ = skyward_sys::kmsg(&format!(
                        "Marble ADSP remoteproc {} ({}) firmware {} -> {target_fw}",
                        rproc.display(),
                        name.trim(),
                        fw.trim()
                    ));
                    fw = std::fs::read_to_string(&fw_path).unwrap_or_else(|_| target_fw.to_string());
                }
                Err(e) => {
                    let _ = skyward_sys::kmsg(&format!(
                        "Marble ADSP remoteproc {} ({}) firmware set to {target_fw} failed (was {}): {e}",
                        rproc.display(),
                        name.trim(),
                        fw.trim()
                    ));
                }
            }
        }
        match std::fs::write(&state_path, "start") {
            Ok(()) => {
                let after = std::fs::read_to_string(&state_path).unwrap_or_default();
                let _ = skyward_sys::kmsg(&format!(
                    "Marble ADSP remoteproc {} ({}, fw={}) started -> {}",
                    rproc.display(),
                    name.trim(),
                    fw.trim(),
                    after.trim()
                ));
            }
            Err(e) => {
                let _ = skyward_sys::kmsg(&format!(
                    "Marble ADSP remoteproc {} ({}, fw={}) start failed (was {trimmed}): {e}",
                    rproc.display(),
                    name.trim(),
                    fw.trim()
                ));
            }
        }
    }
}

#[cfg(any(target_os = "android", test))]
fn usb_host_indicated(
    dwc3_mode: Option<&str>,
    usb_roles: &[&str],
    typec_data_roles: &[&str],
    usb_bus_entries: &[&str],
) -> bool {
    if dwc3_mode.is_some_and(|m| m.trim() == "host") {
        return true;
    }
    if usb_roles.iter().any(|r| r.trim() == "host") {
        return true;
    }
    if typec_data_roles.iter().any(|r| {
        let t = r.trim();
        t == "host" || t.contains("[host]")
    }) {
        return true;
    }
    // Non-root-hub USB devices enumerated on xHCI appear as `<bus>-<port>`
    // (e.g. `1-1`, `2-1`) without `:` interface suffixes.
    usb_bus_entries.iter().any(|name| {
        let b = name.as_bytes();
        !b.is_empty() && b[0].is_ascii_digit() && name.contains('-') && !name.contains(':')
    })
}

#[cfg(any(target_os = "android", test))]
fn read_usb_host_mode(sys: &Path, dwc3_platform: &str) -> bool {
    let mode_path = sys.join("bus/platform/devices").join(dwc3_platform).join("mode");
    let dwc3_mode = std::fs::read_to_string(mode_path).ok();

    let mut usb_roles = Vec::new();
    if let Ok(entries) = std::fs::read_dir(sys.join("class/usb_role")) {
        for e in entries.flatten() {
            if let Ok(role) = std::fs::read_to_string(e.path().join("role")) {
                usb_roles.push(role);
            }
        }
    }

    // Only treat `/sys/class/typec/portN/data_role` as active host mode when a
    // Type-C partner (`portN-partner`) is actually attached; disconnected DRP
    // ports can keep showing `[host] device`.
    let mut typec_roles = Vec::new();
    let typec_dir = sys.join("class/typec");
    if let Ok(entries) = std::fs::read_dir(&typec_dir) {
        for e in entries.flatten() {
            let name = e.file_name();
            let name = name.to_string_lossy();
            if !name.starts_with("port") || name.contains('-') {
                continue;
            }
            if !typec_dir.join(format!("{name}-partner")).exists() {
                continue;
            }
            if let Ok(role) = std::fs::read_to_string(e.path().join("data_role")) {
                typec_roles.push(role);
            }
        }
    }

    let mut bus_entries = Vec::new();
    if let Ok(entries) = std::fs::read_dir(sys.join("bus/usb/devices")) {
        for e in entries.flatten() {
            bus_entries.push(e.file_name().to_string_lossy().into_owned());
        }
    }

    let role_refs: Vec<&str> = usb_roles.iter().map(String::as_str).collect();
    let typec_refs: Vec<&str> = typec_roles.iter().map(String::as_str).collect();
    let bus_refs: Vec<&str> = bus_entries.iter().map(String::as_str).collect();
    usb_host_indicated(dwc3_mode.as_deref(), &role_refs, &typec_refs, &bus_refs)
}

/// Returns `true` when Marble's Type-C / DWC3 controller is currently acting
/// in USB OTG host role (either via UCSI role switch or an enumerated xHCI
/// child device), in which case gadget rebinds must yield to host mode.
#[cfg(target_os = "android")]
pub(crate) fn marble_usb_in_host_mode() -> bool {
    let platform = skyward_sys::prop("ro.boot.usb.dwc3_msm").unwrap_or_else(|| "a600000.ssusb".into());
    read_usb_host_mode(Path::new("/sys"), &platform)
}

#[cfg(target_os = "android")]
fn wait_marble_udc(
    timeout: std::time::Duration,
    force_peripheral: bool,
    allow_host_override: bool,
) -> Result<String> {
    let controller = skyward_sys::prop("sys.usb.controller")
        .map(|c| c.trim().to_string())
        .filter(|c| !c.is_empty())
        .context("init set no USB controller")?;
    let udc = Path::new("/sys/class/udc").join(&controller);
    // On Marble 6.6, `dwc3-msm` registers a `usb-role-switch` for UCSI and
    // therefore probes in `DRD_STATE_IDLE` without creating `/sys/class/udc`.
    // Its `mode` sysfs store calls `dwc3_msm_set_role()` directly with no
    // sticky `override_mode`, so switching out of idle into `peripheral`
    // exposes the UDC for ADB/MTP while still allowing UCSI `USB_ROLE_HOST`
    // transitions for OTG drives.
    if !udc.exists() && force_peripheral {
        if !allow_host_override && marble_usb_in_host_mode() {
            anyhow::bail!("USB port is in OTG host role; skipping peripheral mode switch");
        }
        let platform = skyward_sys::prop("ro.boot.usb.dwc3_msm").unwrap_or_else(|| "a600000.ssusb".into());
        let mode = Path::new("/sys/bus/platform/devices").join(platform).join("mode");
        skyward_sys::wait_file(&mode, timeout).context("wait for the Qualcomm USB role switch")?;
        if !udc.exists() {
            if !allow_host_override && marble_usb_in_host_mode() {
                anyhow::bail!("USB port entered OTG host role before peripheral mode switch");
            }
            std::fs::write(&mode, "idle").context("take the USB controller out of its early boot role")?;
            std::fs::write(&mode, "peripheral").context("switch the USB controller to peripheral mode")?;
        }
    }
    skyward_sys::wait_file(&udc, timeout)?;
    Ok(controller)
}

/// Ensure Marble's peripheral UDC (`/sys/class/udc/${sys.usb.controller}`)
/// exists when the port is not currently in OTG host role.
#[cfg(target_os = "android")]
pub(crate) fn ensure_marble_peripheral_udc(timeout: std::time::Duration) -> Result<String> {
    anyhow::ensure!(!marble_usb_in_host_mode(), "USB port is in OTG host role");
    wait_marble_udc(timeout, true, false)
}

#[cfg(target_os = "android")]
fn start_marble_usb() -> Result<()> {
    let timeout = std::time::Duration::from_secs(5);
    let resting = skyward_sys::usb::resting();
    if resting == "none" {
        return Ok(());
    }
    if matches!(skyward_sys::prop("sys.usb.config").as_deref(), Some("sideload" | "fastboot")) {
        return Ok(());
    }
    if marble_usb_in_host_mode() {
        skyward_sys::kmsg("Marble USB port is in OTG host role; skipping peripheral gadget bind")?;
        return Ok(());
    }
    let controller = wait_marble_udc(timeout, true, false)?;
    if marble_usb_in_host_mode() {
        skyward_sys::kmsg("Marble USB port entered OTG host role during UDC wait; leaving host active")?;
        return Ok(());
    }
    if matches!(skyward_sys::prop("sys.usb.config").as_deref(), Some("sideload" | "fastboot")) {
        return Ok(());
    }
    let gadget = Path::new("/config/usb_gadget/g1");
    anyhow::ensure!(gadget.join("functions/ffs.adb").is_dir(), "init did not create the ADB function");
    // Avoid bouncing USB if Pages::begin() already bound the resting gadget;
    // require a non-empty `g1/UDC` matching `controller` because `init` sets
    // `sys.usb.state` even when writing `UDC` failed with `-ENODEV`.
    let resting = skyward_sys::usb::resting();
    if resting == "none" {
        return Ok(());
    }
    let bound_udc = std::fs::read_to_string(gadget.join("UDC"))
        .ok()
        .map(|u| u.trim().to_string())
        .filter(|u| !u.is_empty());
    let already_bound = bound_udc.as_deref() == Some(controller.as_str())
        && skyward_sys::prop("sys.usb.state").as_deref() == Some(resting);
    if already_bound {
        return Ok(());
    }
    skyward_sys::usb::switch(resting, timeout)?;
    let binding = std::fs::read_to_string(gadget.join("UDC")).context("read the USB gadget's UDC binding")?;
    anyhow::ensure!(binding.trim() == controller, "USB gadget bound to {:?}, expected {controller}", binding.trim());
    Ok(())
}

#[cfg(target_os = "android")]
fn keep_marble_boot_log() {
    let saved = (|| -> Result<()> {
        let log = skyward_sys::kernel_log()?;
        let mut report = String::new();
        for line in log.lines().filter(|line| {
            ["init:", "servicemanager", "skyward-service:", "Marble active linker", "CANNOT LINK EXECUTABLE", "cannot locate symbol", "keymint-service-qti", "ssgtzd",
             "dwc3", "xhci", "ucsi", "pmic_glink", "glink", "qrtr", "pd_mapper", "pdr", "remoteproc", "adsp", "battery_charger", "nb7vpq", "eusb", "hsphy", "994000.i2c", "rpmh-regulator", "spmi-gpio",
             "configfs-gadget", "functionfs", "adbd"]
                .iter().any(|needle| line.contains(needle))
        }) {
            report.push_str(line);
            report.push('\n');
        }
        let path = Path::new(skyward_sys::RUN).join("marble-boot.log");
        std::fs::write(&path, report).with_context(|| format!("write {}", path.display()))
    })();
    if let Err(e) = saved {
        let _ = skyward_sys::kmsg(&format!("Marble boot log could not be saved: {e:#}"));
    }
}

fn info(config: &str) -> Result<()> {
    let cfg = DeviceConfig::load(config)?;
    let i = skyward_info::collect(&cfg)?;
    println!("model         = {} ({})", i.model, i.codename);
    println!("soc           = {:?}", i.soc);
    println!("cpu           = {:?}", i.cpu);
    println!("ram           = {:?} KiB", i.ram_kib);
    println!("panel         = {:?}", i.panel);
    println!("screen        = {:?} in", i.screen);
    println!("os_version    = {:?}", i.os_version);
    println!("android       = {:?}", i.android);
    println!("patch         = {:?}", i.security_patch);
    println!("kernel        = {:?}", i.kernel);
    println!("storage       = {:?}", i.storage);
    println!("battery       = {:?}", i.battery);
    println!("boot          = {:?}", i.boot);
    println!("recovery      = {}", skyward_info::VERSION);
    match i.slot {
        Some(s) => println!("current_slot  = {}", s.suffix()),
        None => println!("current_slot  = (not A/B)"),
    }
    let snap = i.snapshot;
    println!("snapshot      = {snap:?}");
    match snap {
        SnapshotState::None => {}
        SnapshotState::Unknown => println!("  -> /metadata is not mounted; dynamic-partition writes stay refused"),
        _ => println!("  -> dynamic-partition writes are refused while a snapshot is outstanding"),
    }
    let parts = skyward_block::list_by_name(skyward_block::BY_NAME)?;
    println!("partitions    = {} under {}", parts.len(), skyward_block::BY_NAME);
    Ok(())
}

fn identify(path: &Path) -> Result<()> {
    use skyward_install::package::{self, Package};
    let file = std::fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    match package::identify(std::io::BufReader::new(file))? {
        Package::Update(u) => {
            println!("an A/B update to {}", u.version().unwrap_or("an unnamed version"));
            println!("payload.bin at byte {}, {} bytes", u.payload_offset, u.payload_size);
            for key in ["ota-type", "pre-device", "post-build", "post-timestamp", "post-security-patch-level", "pre-build"] {
                if let Some(v) = u.metadata.get(key) {
                    println!("{key:<26} {v}");
                }
            }
            if u.wipes() {
                println!("all user data is erased once it is in, after the user agrees");
            }
        }
        Package::Image(image) => {
            let how = if image.layout.sparse { ", in the sparse format" } else { "" };
            println!("an image of {:?}, {} bytes in its partition{how}", image.kind, image.layout.size);
            #[cfg(target_os = "android")]
            {
                use skyward_install::image::{named, targets};
                let name = path.file_name().and_then(|name| name.to_str()).map(named);
                let logical = skyward_vab::slot_names(booted_slot()?)?;
                for target in targets(image.kind, name, Path::new(skyward_block::BY_NAME), &logical)? {
                    println!("for {}, {:?}", target.name, target.place);
                }
            }
        }
        Package::Script => println!("a zip that installs itself with a script"),
        Package::System(c) => {
            println!("the system {} {} ({}), to install beside the installed one", c.manifest.name, c.manifest.version, c.manifest.id);
            println!("a boot image of {} bytes, a root image of {} bytes ({}), starting {}", c.boot, c.root, c.manifest.filesystem, c.manifest.init);
            println!("its root takes at least {} bytes", c.least());
            if c.init_boot {
                println!("it brings its own init_boot image");
            }
        }
        Package::Unknown => println!("nothing this recovery installs"),
    }
    Ok(())
}

fn slot() -> Result<()> {
    match skyward_vab::current_slot()? {
        Some(s) => println!("{}", s.suffix()),
        None => println!("(not A/B)"),
    }
    #[cfg(target_os = "android")]
    {
        use skyward_vab::boot::BootControl;
        let (binder, hardware) = (skyward_binder::driver::Binder::open()?, skyward_binder::driver::Binder::hardware()?);
        let opened = BootControl::open(&binder, &hardware);
        match opened {
            Ok(control) => {
                let slots = control.slots()?;
                println!("next {}", slots.active.suffix());
                for slot in [skyward_vab::Slot::A, skyward_vab::Slot::B] {
                    let k = slot.number() as usize;
                    println!("{} bootable {} successful {}", slot.suffix(), slots.bootable[k], slots.successful[k]);
                }
                println!("update {:?}", control.merge_status()?);
            }
            Err(e) => println!("{e:#}"),
        }
    }
    Ok(())
}

fn update() -> Result<()> {
    let slot = booted_slot()?;
    println!("standing {:?}", skyward_vab::standing(slot)?);
    for kind in ["snapshot", "snapshot-merge", "user"] {
        println!("target {kind} {:?}", skyward_block::dm::target_version(kind)?);
    }
    let Some(snaps) = skyward_vab::snapshots::Snapshots::lock(false)? else {
        println!("no update was ever applied");
        return Ok(());
    };
    let u = snaps.update()?;
    println!("state {:?} phase {:?} failure {:?}", snaps.state()?, u.merge_phase, u.merge_failure_code);
    println!("snapuserd {} userspace {} allocated {} total {} metadata {}", u.using_snapuserd, u.userspace_snapshots, u.sectors_allocated, u.total_sectors, u.metadata_sectors);
    println!("from {:?}, {:?} for {}, built {:?}", snaps.source()?, snaps.side(slot)?, slot.suffix(), u.source_build_fingerprint);
    println!("needed {}", snaps.needed(slot)?);
    for name in snaps.list()? {
        let s = snaps.status(&name)?;
        println!(
            "{name}: {:?} device {} snapshot {} cow {} + {} allocated {} metadata {} snapuserd {} old {}",
            s.part_state()?,
            s.device_size,
            s.snapshot_size,
            s.cow_partition_size,
            s.cow_file_size,
            s.sectors_allocated,
            s.metadata_sectors,
            s.using_snapuserd,
            s.old_partition_size
        );
        for dev in [name.clone(), format!("{name}-base"), format!("{name}-cow"), format!("{name}-cow-img")] {
            if skyward_block::dm::status(&dev)?.is_some() {
                for line in skyward_block::dm::table_status(&dev)? {
                    println!("  {dev}: {} {}+{} {}", line.kind, line.start, line.sectors, line.text);
                }
            }
        }
    }
    Ok(())
}

fn modules(source: &str) -> Result<()> {
    let graph = skyward_modules::parse_dep(source)?;
    let order = graph.load_order(&[]);
    println!("{} modules in dependency order", order.len());
    for m in &order {
        println!("  {m}");
    }
    Ok(())
}

#[cfg(test)]
mod marble_fastboot_tests {
    use super::*;

    #[test]
    fn usb_host_detection_matches_dwc3_usb_role_typec_and_xhci_devices() {
        assert!(!usb_host_indicated(Some("peripheral"), &["device"], &["host [device]"], &["usb1", "usb2", "1-0:1.0"]));
        assert!(usb_host_indicated(Some("host
"), &[], &[], &[]));
        assert!(usb_host_indicated(Some("none"), &["host
"], &[], &[]));
        assert!(usb_host_indicated(None, &[], &["[host] device
"], &[]));
        assert!(usb_host_indicated(None, &[], &["host"], &[]));
        assert!(usb_host_indicated(None, &[], &["host [device]"], &["usb1", "1-1", "1-1:1.0"]));
    }

    #[test]
    fn typec_data_role_requires_partner_to_indicate_host_mode() {
        let dir = tempfile::tempdir().unwrap();
        let sys = dir.path();
        let port0 = sys.join("class/typec/port0");
        std::fs::create_dir_all(&port0).unwrap();
        std::fs::write(port0.join("data_role"), "[host] device\n").unwrap();
        assert!(!read_usb_host_mode(sys, "a600000.ssusb"), "disconnected Type-C DRP port must not trigger host mode");

        std::fs::create_dir_all(sys.join("class/typec/port0-partner")).unwrap();
        assert!(read_usb_host_mode(sys, "a600000.ssusb"), "attached Type-C partner with [host] triggers host mode");
    }

    #[test]
    fn adsp_fw_name_discovery_prefers_dt_trims_nul_and_falls_back_to_adsp2() {
        let dir = tempfile::tempdir().unwrap();
        let dt = dir.path().join("dt");
        let fw = dir.path().join("fw");
        std::fs::create_dir_all(&dt).unwrap();
        std::fs::create_dir_all(&fw).unwrap();

        // Empty DT + empty firmware dir yields None.
        assert_eq!(discover_marble_adsp_fw_name(&dt, &[fw.as_path()]), None);

        // Fallback to adsp2.mdt when present under firmware dirs.
        std::fs::write(fw.join("adsp2.mdt"), b"mdt").unwrap();
        assert_eq!(discover_marble_adsp_fw_name(&dt, &[fw.as_path()]), Some("adsp2.mdt".into()));

        // Nested DT property under /proc/device-tree/soc/... overrides fallback and strips trailing NULs.
        let nested = dt.join("soc/qcom,custom-adsp-loader");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("adsp-fw-name"), b"adsp_custom.mdt\0\0").unwrap();
        assert_eq!(discover_marble_adsp_fw_name(&dt, &[fw.as_path()]), Some("adsp_custom.mdt".into()));

        // Direct DT path takes priority and rejects traversal/slash values.
        let direct = dt.join("soc/qcom,msm-adsp-loader");
        std::fs::create_dir_all(&direct).unwrap();
        std::fs::write(direct.join("adsp-fw-name"), b"../evil.mdt\0").unwrap();
        assert_eq!(discover_marble_adsp_fw_name(&dt, &[fw.as_path()]), Some("adsp_custom.mdt".into()));
        std::fs::write(direct.join("adsp-fw-name"), b"adsp2.mdt\0").unwrap();
        assert_eq!(discover_marble_adsp_fw_name(&dt, &[fw.as_path()]), Some("adsp2.mdt".into()));
    }

    #[test]
    fn marble_66_loads_qrtr_and_pd_mapper_before_adsp_and_pmic_glink() {
        let cfg = DeviceConfig::parse(include_str!("../../../devices/marble.toml")).unwrap();
        let run6_load: Vec<&str> = include_str!("../../../profiles/run6/modules.load")
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .collect();
        assert_eq!(cfg.modules.load, run6_load, "devices/marble.toml and profiles/run6/modules.load must stay in sync");

        let pos = |name: &str| {
            cfg.modules
                .load
                .iter()
                .position(|m| m == name)
                .unwrap_or_else(|| panic!("missing {name} in Marble 6.6 load list"))
        };
        assert!(pos("qrtr") < pos("qrtr-smd"));
        for required in ["qrtr", "qrtr-smd", "qcom_pd_mapper"] {
            assert!(pos(required) < pos("pdr_interface"), "{required} must load before pdr_interface");
            assert!(pos(required) < pos("qcom_q6v5_pas"), "{required} must load before qcom_q6v5_pas");
            assert!(pos(required) < pos("qti_pmic_glink"), "{required} must load before qti_pmic_glink");
        }
        for wlan in ["qrtr-mhi", "cnss2", "qca_cld3_kiwi_v2"] {
            assert!(!cfg.modules.load.iter().any(|m| m == wlan), "WLAN module {wlan} must stay excluded");
        }
    }

    #[test]
    fn only_confirmed_idle_allows_read_only_driver_maps() {
        assert_eq!(fastboot_driver_partitions(&Ok(SnapshotState::None)), ["vendor_dlkm", "vendor", "system_dlkm"]);
        for state in [
            SnapshotState::Writing, SnapshotState::Snapshotted, SnapshotState::Merging,
            SnapshotState::NeedsReboot, SnapshotState::MergeFailed, SnapshotState::Unknown,
        ] {
            assert!(fastboot_driver_partitions(&Ok(state)).is_empty());
        }
        assert!(fastboot_driver_partitions(&Err(anyhow!("unreadable"))).is_empty());
    }

    #[test]
    fn embedded_driver_release_is_exact_not_a_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("dwc3-msm.ko");
        for release in ["6.6.144-4k-marble-r1", "6.6.165-4k-marble-r1"] {
            std::fs::write(&marker, format!("\0vermagic={release} SMP preempt modversions\0")).unwrap();
            assert!(matches_embedded_release(dir.path(), release));
            assert!(!matches_embedded_release(dir.path(), "6.6"));
            assert!(!matches_embedded_release(dir.path(), &format!("{release}-other")));
        }
        std::fs::write(&marker, b"badmodule").unwrap();
        assert!(!matches_embedded_release(dir.path(), "6.6"));
    }

    #[test]
    fn both_driver_profiles_resolve_without_super_and_prefer_dynamic_files() {
        for (config, graph) in [
            (include_str!("../../../profiles/marble-510.toml"), include_str!("../../../profiles/stock/modules.dep")),
            (include_str!("../../../devices/marble.toml"), include_str!("../../../profiles/run6/modules.dep")),
        ] {
            let cfg = DeviceConfig::parse(config).unwrap();
            let root = tempfile::tempdir().unwrap();
            let files = root.path().join("static");
            std::fs::create_dir(&files).unwrap();
            std::fs::write(files.join("modules.dep"), graph).unwrap();
            for name in skyward_modules::parse_dep(&files).unwrap().deps.keys() {
                std::fs::write(files.join(name), []).unwrap();
            }
            let plan = |dirs: &[PathBuf]| skyward_modules::priority_plan(dirs, &cfg.modules.load, &Default::default()).unwrap();
            let standalone = plan(std::slice::from_ref(&files));
            let mut dirs = Vec::new();
            add_module_dirs(&mut dirs, root.path());
            std::fs::create_dir_all(&dirs[1]).unwrap();
            std::fs::write(dirs[1].join("modules.dep"), graph).unwrap();
            for name in ["dwc3-msm.ko", "msm_drm.ko"] {
                assert!(standalone.contains(&files.join(name)));
                std::fs::write(dirs[1].join(name), []).unwrap();
            }
            dirs.push(files.clone());
            let selected = plan(&dirs);
            assert_eq!(selected.len(), standalone.len());
            for name in ["dwc3-msm.ko", "msm_drm.ko"] {
                assert!(selected.contains(&dirs[1].join(name)));
                assert!(!selected.contains(&files.join(name)));
            }
        }
    }
}
