use anyhow::{ensure, Context, Result};
use clap::{Parser, Subcommand};
use sha2::{Digest, Sha256};
use skyward_config::ramdisk as paths;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

mod avb;
mod described;

use skyward_bootimg::{BootImage, Ramdisk};

/// Default Marble recovery partition size (100 MiB).
const MARBLE_RECOVERY_PARTITION_BYTES: usize = 104_857_600;
const NTFS_3G_RAMDISK_PATH: &str = "system/bin/ntfs-3g";
const S_IFMT: u32 = 0o170000;
const S_IFREG: u32 = 0o100000;
const QCOM_TUNING_BEGIN: &str = "# BEGIN SKYWARD QCOM TUNING";
const QCOM_TUNING_END: &str = "# END SKYWARD QCOM TUNING";

/// Pinned official `tiann/KernelSU` v3.3.2 (`32767`) prebuilt Linux 6.6 `android15-6.6` LKM & `ksuinit`
/// bundled inside the Marble 6.6 recovery ramdisk when not overridden on the CLI.
const BUILTIN_KSU_LKM_URL: &str =
    "https://github.com/tiann/KernelSU/releases/download/v3.3.2/lkm-aarch64-android15-6.6_kernelsu.ko";
const BUILTIN_KSU_LKM_SHA256: &str =
    "37f33047c4574ecf376757897a1abc043bc1525344c259b5b865d37c7e2accb3";
const BUILTIN_KSU_INIT_URL: &str =
    "https://github.com/tiann/KernelSU/releases/download/v3.3.2/ksuinit-aarch64";
const BUILTIN_KSU_INIT_SHA256: &str =
    "3136bb33b578d4629fa7473052479935d245f8b0117ae2a98afbb3708eba07eb";

/// Builds Skyward recovery images from a device's own stock images.
#[derive(Parser)]
#[command(name = "skyward-pack")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Print an image's header and the files in its ramdisk.
    List { image: PathBuf },
    /// Write one ramdisk file to stdout.
    Cat { image: PathBuf, path: String },
    /// Unpack and pack an image's ramdisk unchanged, to check that a rebuilt
    /// archive keeps every entry.
    Repack { image: PathBuf, out: PathBuf },
    /// Legacy dual-series Marble r2 refresher (requires `.ko` modules pre-staged
    /// inside `profiles/stock` and `profiles/run6`). Prefer `marble-66`.
    MarbleRefresh {
        base: PathBuf,
        binary: PathBuf,
        system_init: PathBuf,
        tools: PathBuf,
        config: PathBuf,
        profiles: PathBuf,
        out: PathBuf,
    },
    /// Package a 100 MiB 6.6-only Marble recovery partition image from a
    /// kernel-less Marble recovery base and signed 6.6 modules compiled from
    /// LazyBonesLZY/Marble-6.6-Porting.
    #[command(name = "marble-66", visible_alias = "marble66")]
    Marble66 {
        /// Kernel-less Marble recovery base image (r2, ota3, or stock Marble
        /// recovery; pass `--font`, `--mono`, and `--mono-license` when the base
        /// image does not already carry Skyward's fonts).
        #[arg(long)]
        base: PathBuf,
        /// Skyward recovery binary built for aarch64-linux-android.
        #[arg(long)]
        binary: PathBuf,
        /// Statically linked skyward-system-init binary.
        #[arg(long)]
        system_init: PathBuf,
        /// Statically linked skyward-tools binary (unpackbootimg + depmod + commands).
        #[arg(long)]
        tools: PathBuf,
        /// Marble 6.6 device configuration (`devices/marble.toml`).
        #[arg(long)]
        config: PathBuf,
        /// Profiles directory (`profiles/`).
        #[arg(long)]
        profiles: PathBuf,
        /// Flat directory holding staged 6.6 `.ko` modules, `modules.dep`, and `modules.load`.
        #[arg(long)]
        modules_66: PathBuf,
        /// Optional UI typeface (`resources/fonts/MiSansVF.ttf`); required when the base lacks it.
        #[arg(long)]
        font: Option<PathBuf>,
        /// Optional terminal monospaced typeface (`resources/fonts/KirkMono-Regular.ttf`); required when the base lacks it.
        #[arg(long)]
        mono: Option<PathBuf>,
        /// Optional monospaced typeface licence (`resources/fonts/KirkMono-OFL.txt`).
        #[arg(long)]
        mono_license: Option<PathBuf>,
        /// Optional pre-staged Linux 6.6 `kernelsu.ko` to bundle at `/skyward/lkm/kernelsu.ko`.
        #[arg(long)]
        ksu_lkm: Option<PathBuf>,
        /// Optional pre-staged `ksuinit` aarch64 binary to bundle at `/skyward/lkm/ksuinit`.
        #[arg(long)]
        ksu_init: Option<PathBuf>,
        /// Optional static/Android aarch64 `ntfs-3g` binary to bundle at `/system/bin/ntfs-3g`.
        #[arg(long = "ntfs-3g")]
        ntfs_3g: Option<PathBuf>,
        /// Skip bundling built-in 6.6 KernelSU LKM assets into the recovery ramdisk.
        #[arg(long)]
        no_builtin_ksu: bool,
        /// Full partition size in bytes (defaults to 100 MiB = 104,857,600).
        #[arg(long, default_value_t = MARBLE_RECOVERY_PARTITION_BYTES)]
        partition_size: usize,
        /// AVB rollback index override (defaults to base image rollback index or 1).
        #[arg(long)]
        rollback_index: Option<u64>,
        /// Enable persistent diagnostic log on `/metadata`.
        #[arg(long)]
        diag: bool,
        /// Output recovery.img path.
        #[arg(long)]
        out: PathBuf,
    },
    /// Join a kernel and another image's ramdisk into one boot image.
    Boot {
        /// Image holding the kernel (the device's boot partition).
        #[arg(long)]
        kernel: PathBuf,
        /// Image holding the ramdisk.
        #[arg(long)]
        ramdisk: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
    /// Build a Skyward recovery image on top of the device's stock recovery:
    /// its init, adbd, SELinux policy and libraries stay, the recovery
    /// service becomes Skyward. The image fills the whole partition and ends
    /// in an unsigned AVB footer of its own.
    Recovery {
        /// The device's stock recovery image: the whole partition, as the
        /// phone or a full update package holds it, ending in its AVB footer.
        #[arg(long)]
        stock: PathBuf,
        /// Skyward built for the device (aarch64-linux-android).
        #[arg(long)]
        binary: PathBuf,
        /// The first program of a system installed beside the installed
        /// one, skyward-system-init built for the device and linked
        /// statically.
        #[arg(long)]
        system_init: PathBuf,
        /// The device configuration, devices/<codename>.toml.
        #[arg(long)]
        config: PathBuf,
        /// The UI typeface.
        #[arg(long)]
        font: PathBuf,
        /// The terminal's monospaced typeface.
        #[arg(long)]
        mono: PathBuf,
        /// The monospaced typeface's licence, which goes with it.
        #[arg(long)]
        mono_license: PathBuf,
        /// Keep the recovery's own log on the metadata partition as well, so
        /// that what it said before it stopped responding can be read out
        /// from the booted system. Diagnostic builds only.
        #[arg(long)]
        diag: bool,
        /// Marble's staged Fastbootd drivers, dependencies and load list.
        #[arg(long)]
        marble_fastboot_modules: Option<PathBuf>,
        /// Optional static/Android aarch64 `ntfs-3g` binary to bundle at `/system/bin/ntfs-3g`.
        #[arg(long = "ntfs-3g")]
        ntfs_3g: Option<PathBuf>,
        #[arg(long)]
        out: PathBuf,
    },
    /// Print the stock build a device's recovery is made on, as lines of
    /// name=value: its version, where its full update package is, and the
    /// SHA-256 of the recovery partition in that package. Given somewhere
    /// to write it, also take that partition out of the package on its
    /// server, reading only what the partition takes, and write it there
    /// once its SHA-256 is that one.
    Stock {
        /// The device configuration, devices/<codename>.toml.
        #[arg(long)]
        config: PathBuf,
        /// Where to write the stock recovery image.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Take what a device's own partitions say of the programs they carry
    /// out of its stock build's full update package on its server: the
    /// init scripts, the service descriptions, the accounts and the build
    /// properties of each partition that carries such programs, written
    /// under `out` as the partition and then the path in it. Only the
    /// parts of the package that hold these files are downloaded, each
    /// checked against the package's own sum of it.
    Described {
        /// The device configuration, devices/<codename>.toml.
        #[arg(long)]
        config: PathBuf,
        /// A partition to take them out of; vendor, odm and system_ext
        /// when none is named.
        #[arg(long = "partition")]
        partitions: Vec<String>,
        /// The folder to write the files under, which is not there yet.
        #[arg(long)]
        out: PathBuf,
    },
}

fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::List { image } => list(&image),
        Cmd::Cat { image, path } => {
            let rd = Ramdisk::decode(&BootImage::read(&image)?.ramdisk)?;
            let e = rd.find(&path).with_context(|| format!("{path} is not in the ramdisk"))?;
            std::io::stdout().write_all(&e.data)?;
            Ok(())
        }
        Cmd::MarbleRefresh { base, binary, system_init, tools, config, profiles, out } => {
            let original = std::fs::read(&base)?;
            ensure!(
                format!("{:x}", Sha256::digest(&original))
                    == "da43d6881d586c4e8898844ae68d4a8a3a481c07204623c724ac79bbd3e89634",
                "unexpected Marble base"
            );
            let mut img = BootImage::read(&base)?;
            ensure!(img.kernel.is_empty(), "expected kernel-less recovery");
            let mut rd = Ramdisk::decode(&img.ramdisk)?;
            let stock_cfg = profiles.join("marble-510.toml");
            for (file, series) in [(&config, "6.6"), (&stock_cfg, "5.10")] {
                let profile = skyward_config::DeviceConfig::load(file)?;
                ensure!(
                    profile.device.codename == "marble" && profile.modules.kernel_series.as_deref() == Some(series),
                    "wrong module profile"
                );
            }
            rd.replace(paths::RECOVERY, std::fs::read(binary)?)?;
            rd.replace(paths::SYSTEM_INIT, std::fs::read(system_init)?)?;
            rd.replace(paths::CONFIG, std::fs::read(config)?)?;
            upsert_file(&mut rd, "skyward/marble-510.toml", 0o644, std::fs::read(stock_cfg)?)?;
            rd.link("skyward/map", "system-init")?;
            upsert_file(&mut rd, "system/bin/skyward-tools", 0o755, std::fs::read(tools)?)?;
            for command in paths::COMMANDS {
                rd.link(command, "skyward-tools")?;
            }
            rd.link("system/bin/unpackbootimg", "skyward-tools")?;
            rd.link("system/bin/depmod", "skyward-tools")?;
            upsert_file(&mut rd, "skyward/load-marble.sh", 0o750, std::fs::read(profiles.join("load-marble.sh"))?)?;
            merge_qcom_rc(&mut rd, &std::fs::read(profiles.join("init.recovery.qcom.rc"))?)?;
            upsert_file(&mut rd, "init.recovery.marble.rc", 0o644, std::fs::read(profiles.join("init.recovery.marble.rc"))?)?;
            if rd.find(paths::MTP_RC).is_none() {
                rd.add(paths::MTP_RC, 0o644, MTP_RC.to_vec())?;
            }
            ensure!(rd.find("init.recovery.hardware.rc").is_some_and(|e| e.data.is_empty()), "unexpected hardware init");
            rd.replace("init.recovery.hardware.rc", b"import /init.recovery.marble.rc\n".to_vec())?;
            strip_marble_module_trees(&mut rd);
            for (name, series) in [("stock", "5.10"), ("run6", "6.6")] {
                let directory = profiles.join(name);
                ensure!(
                    directory.join("msm_drm.ko").is_file(),
                    "marble-refresh requires pre-staged .ko modules inside {} (use `skyward-pack marble-66` for 6.6 builds)",
                    directory.display()
                );
                let at = format!("lib/modules/{series}");
                add_driver_set(&mut rd, &directory, &at)?;
            }
            img.ramdisk = rd.encode()?;
            write(&out, &img, &img.to_bytes()?)
        }
        Cmd::Marble66 {
            base,
            binary,
            system_init,
            tools,
            config,
            profiles,
            modules_66,
            font,
            mono,
            mono_license,
            ksu_lkm,
            ksu_init,
            ntfs_3g,
            no_builtin_ksu,
            partition_size,
            rollback_index,
            diag,
            out,
        } => {
            let original = std::fs::read(&base).with_context(|| format!("read {}", base.display()))?;
            let mut img = BootImage::read(&base)?;
            ensure!(img.kernel.is_empty(), "expected kernel-less Marble recovery base");
            let profile = skyward_config::DeviceConfig::load(&config)?;
            ensure!(
                profile.device.codename == "marble" && profile.modules.kernel_series.as_deref() == Some("6.6"),
                "expected Marble 6.6 device configuration in {}",
                config.display()
            );
            verify_run6_coverage(&profiles, &profile, &modules_66)?;

            let mut rd = Ramdisk::decode(&img.ramdisk)?;
            if let Some(e) = rd.entries.iter().find(|e| e.name == "FFiles" || e.name.starts_with("twres")) {
                anyhow::bail!("{} holds {}, which is not a stock or Skyward recovery", base.display(), e.name);
            }
            ensure!(
                rd.find("system/etc/recovery.fstab").is_some() && rd.find(paths::RECOVERY).is_some(),
                "{} is not an Android recovery ramdisk",
                base.display()
            );
            if rd.find("skyward-platform-binder").is_none() {
                add_marble_runtime(&mut rd)?;
                upsert_file(&mut rd, "skyward-data-readonly", 0o644, Vec::new())?;
                upsert_file(&mut rd, "skyward-platform-binder", 0o644, Vec::new())?;
            }

            strip_marble_module_trees(&mut rd);

            if let Some(path) = &font {
                upsert_file(&mut rd, paths::FONT, 0o644, std::fs::read(path).with_context(|| format!("read {}", path.display()))?)?;
            }
            if let Some(path) = &mono {
                upsert_file(&mut rd, paths::MONO, 0o644, std::fs::read(path).with_context(|| format!("read {}", path.display()))?)?;
            }
            if let Some(path) = &mono_license {
                upsert_file(&mut rd, paths::MONO_LICENSE, 0o644, std::fs::read(path).with_context(|| format!("read {}", path.display()))?)?;
            }
            ensure!(
                rd.find(paths::FONT).is_some(),
                "{} lacks {}; pass --font <MiSansVF.ttf> when building on a stock Marble recovery base",
                base.display(),
                paths::FONT
            );
            ensure!(
                rd.find(paths::MONO).is_some(),
                "{} lacks {}; pass --mono <KirkMono-Regular.ttf> when building on a stock Marble recovery base",
                base.display(),
                paths::MONO
            );
            ensure!(
                rd.find(paths::MONO_LICENSE).is_some(),
                "{} lacks {}; pass --mono-license <KirkMono-OFL.txt> alongside --mono",
                base.display(),
                paths::MONO_LICENSE
            );

            upsert_file(&mut rd, paths::RECOVERY, 0o755, std::fs::read(&binary)?)?;
            upsert_file(&mut rd, paths::SYSTEM_INIT, 0o755, std::fs::read(&system_init)?)?;
            upsert_file(&mut rd, paths::CONFIG, 0o644, std::fs::read(&config)?)?;
            let stock_cfg = profiles.join("marble-510.toml");
            if stock_cfg.is_file() {
                upsert_file(&mut rd, "skyward/marble-510.toml", 0o644, std::fs::read(stock_cfg)?)?;
            }
            rd.link("skyward/map", "system-init")?;
            upsert_file(&mut rd, "system/bin/skyward-tools", 0o755, std::fs::read(&tools)?)?;
            for command in paths::COMMANDS {
                rd.link(command, "skyward-tools")?;
            }
            rd.link("system/bin/unpackbootimg", "skyward-tools")?;
            rd.link("system/bin/depmod", "skyward-tools")?;
            upsert_file(&mut rd, "skyward/load-marble.sh", 0o750, std::fs::read(profiles.join("load-marble.sh"))?)?;
            merge_qcom_rc(&mut rd, &std::fs::read(profiles.join("init.recovery.qcom.rc"))?)?;
            upsert_file(&mut rd, "init.recovery.marble.rc", 0o644, std::fs::read(profiles.join("init.recovery.marble.rc"))?)?;
            upsert_file(&mut rd, paths::MTP_RC, 0o644, MTP_RC.to_vec())?;
            if rd.find(paths::TASK_PROFILES).is_none() {
                rd.add(paths::TASK_PROFILES, 0o644, TASK_PROFILES.to_vec())?;
            }
            ensure_hardware_rc_import(&mut rd, "/init.recovery.marble.rc")?;
            patch_prop_default(&mut rd)?;
            if diag {
                upsert_file(&mut rd, "skyward-diag", 0o644, b"diagnostic build\n".to_vec())?;
            } else {
                rd.entries.retain(|e| e.name != "skyward-diag");
            }

            if let Some(path) = &ntfs_3g {
                let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
                pack_ntfs_3g(&mut rd, bytes)?;
            }

            if no_builtin_ksu {
                rd.entries.retain(|e| e.name != paths::KSU_LKM && e.name != paths::KSU_INIT);
            } else {
                let (lkm_bytes, init_bytes) = load_builtin_ksu_bundle(&profiles, ksu_lkm.as_deref(), ksu_init.as_deref())?;
                pack_builtin_ksu_bundle(&mut rd, lkm_bytes, init_bytes)?;
            }

            add_driver_set(&mut rd, &modules_66, "lib/modules/6.6")?;
            img.ramdisk = rd.encode()?;
            let bytes = img.to_bytes()?;
            let rb = resolve_marble_rollback_index(rollback_index, avb::stock_rollback_index(&original));
            write(&out, &img, &avb::footed(&bytes, "recovery", partition_size, &Sha256::digest(&bytes), rb)?)
        }
        Cmd::Repack { image, out } => {
            let mut img = BootImage::read(&image)?;
            img.ramdisk = Ramdisk::decode(&img.ramdisk)?.encode()?;
            write(&out, &img, &img.to_bytes()?)
        }
        Cmd::Boot { kernel, ramdisk, out } => {
            let mut img = BootImage::read(&ramdisk)?;
            img.kernel = BootImage::read(&kernel)?.kernel;
            write(&out, &img, &img.to_bytes()?)
        }
        Cmd::Recovery { stock, binary, system_init, config, font, mono, mono_license, diag, marble_fastboot_modules, ntfs_3g, out } => {
            let size = partition_size(&stock)?;
            let mut img = BootImage::read(&stock)?;
            let mut rd = Ramdisk::decode(&img.ramdisk)?;
            if let Some(e) = rd.entries.iter().find(|e| e.name == "FFiles" || e.name.starts_with("twres")) {
                anyhow::bail!("{} holds {}, which is not a stock recovery", stock.display(), e.name);
            }
            let read = |p: &PathBuf| std::fs::read(p).with_context(|| format!("read {}", p.display()));
            let device = skyward_config::DeviceConfig::load(&config)?;
            if let Some(modules) = &marble_fastboot_modules {
                ensure!(device.device.codename == "marble", "Marble Fastbootd modules are only for Marble");
                add_marble_fastboot_modules(&mut rd, modules)?;
            }
            if device.device.codename == "marble" {
                add_marble_runtime(&mut rd)?;
                rd.add("skyward-data-readonly", 0o644, Vec::new())?;
                rd.add("skyward-platform-binder", 0o644, Vec::new())?;
            }
            rd.replace(paths::RECOVERY, read(&binary)?)?;
            let (_, recovery) = paths::RECOVERY.rsplit_once('/').expect("the recovery binary is in a folder");
            for command in paths::COMMANDS {
                rd.link(command, recovery)?;
            }
            rd.add(paths::SYSTEM_INIT, 0o755, read(&system_init)?)?;
            rd.add(paths::CONFIG, 0o644, read(&config)?)?;
            rd.add(paths::FONT, 0o644, read(&font)?)?;
            rd.add(paths::MONO, 0o644, read(&mono)?)?;
            rd.add(paths::MONO_LICENSE, 0o644, read(&mono_license)?)?;
            if rd.find(paths::TASK_PROFILES).is_none() {
                rd.add(paths::TASK_PROFILES, 0o644, TASK_PROFILES.to_vec())?;
            }
            rd.add(paths::MTP_RC, 0o644, MTP_RC.to_vec())?;
            if device.device.codename == "marble" {
                let had_qcom_rc = rd.find("init.recovery.qcom.rc").is_some();
                merge_qcom_rc(&mut rd, QCOM_RC)?;
                if !had_qcom_rc && rd.find("init.recovery.hardware.rc").is_some() {
                    ensure_hardware_rc_import(&mut rd, "/init.recovery.qcom.rc")?;
                }
            }
            if diag {
                rd.add("skyward-diag", 0o644, b"diagnostic build\n".to_vec())?;
            }
            if let Some(path) = &ntfs_3g {
                let bytes = read(path)?;
                pack_ntfs_3g(&mut rd, bytes)?;
            }
            patch_prop_default(&mut rd)?;
            img.ramdisk = rd.encode()?;
            let bytes = img.to_bytes()?;
            let rollback_index = avb::stock_rollback_index(&std::fs::read(&stock).with_context(|| format!("read {}", stock.display()))?)
                .with_context(|| format!("{} has no vbmeta image the rollback index is read of", stock.display()))?;
            write(&out, &img, &avb::footed(&bytes, "recovery", size, &Sha256::digest(&bytes), rollback_index)?)
        }
        Cmd::Stock { config, out } => {
            let stock = skyward_config::DeviceConfig::load(&config)?.stock.with_context(|| format!("{} names no stock build", config.display()))?;
            println!("version={}\npackage={}\nrecovery={}", stock.version, stock.package.as_deref().unwrap_or("(not named)"), stock.recovery);
            match out {
                Some(out) => take_stock_recovery(&stock, &out),
                None => Ok(()),
            }
        }
        Cmd::Described { config, partitions, out } => {
            let stock = skyward_config::DeviceConfig::load(&config)?.stock.with_context(|| format!("{} names no stock build", config.display()))?;
            let partitions = if partitions.is_empty() { skyward_programs::phone::PARTITIONS.map(str::to_string).to_vec() } else { partitions };
            described::take(stock.package.as_deref().with_context(|| "the configuration names no package for its stock build, so nothing can be taken out of it")?, &partitions, &out)
        }
    }
}

fn resolve_marble_rollback_index(override_idx: Option<u64>, stock_idx: Option<u64>) -> u64 {
    override_idx.unwrap_or_else(|| stock_idx.unwrap_or(1).max(1))
}

fn ensure_hardware_rc_import(rd: &mut Ramdisk, target_rc: &str) -> Result<()> {
    let import_line = format!("import {target_rc}\n");
    if let Some(existing) = rd.find("init.recovery.hardware.rc").map(|e| e.data.clone()) {
        let text = String::from_utf8_lossy(&existing);
        let already = text.lines().any(|line| {
            let mut parts = line.split_whitespace();
            parts.next() == Some("import") && parts.next() == Some(target_rc)
        });
        if !already {
            let mut next = import_line.into_bytes();
            next.extend_from_slice(&existing);
            upsert_file(rd, "init.recovery.hardware.rc", 0o750, next)?;
        }
    } else {
        upsert_file(rd, "init.recovery.hardware.rc", 0o750, import_line.into_bytes())?;
    }
    Ok(())
}

fn patch_prop_default(rd: &mut Ramdisk) -> Result<()> {
    const OVERRIDES: [&str; 4] = ["ro.secure", "ro.adb.secure", "ro.debuggable", "ro.ota.allow_downgrade"];
    let stock_props = rd
        .find(paths::PROP_DEFAULT)
        .with_context(|| format!("{} is not in the ramdisk", paths::PROP_DEFAULT))?
        .data
        .clone();
    let stripped = without(&stock_props, &BUILD_VERSION);
    let mut props = without(&stripped, &OVERRIDES);
    while props.ends_with(b"\n") {
        props.pop();
    }
    if !props.is_empty() {
        props.extend_from_slice(b"\n\n");
    }
    props.extend_from_slice(b"ro.secure=0\nro.adb.secure=0\nro.debuggable=1\nro.ota.allow_downgrade=true\n");
    rd.replace(paths::PROP_DEFAULT, props)
}

fn fetch_verified_asset(url: &str, expected_sha256: &str, label: &str) -> Result<Vec<u8>> {
    let tmp = tempfile::NamedTempFile::new().with_context(|| format!("stage temporary file for {label}"))?;
    let status = Command::new("curl")
        .args(["-fLsS", "--connect-timeout", "30", "--max-time", "180", "--retry", "3", "--", url, "-o"])
        .arg(tmp.path())
        .status()
        .with_context(|| format!("invoke curl to fetch {label} from {url}"))?;
    ensure!(status.success(), "curl exited with {status} while fetching {url}");
    let bytes = std::fs::read(tmp.path()).with_context(|| format!("read downloaded {label}"))?;
    let actual = hex::encode(Sha256::digest(&bytes));
    ensure!(
        actual == expected_sha256,
        "{label} SHA-256 mismatch: got {actual}, expected {expected_sha256}"
    );
    Ok(bytes)
}

fn load_builtin_ksu_bundle(
    profiles: &Path,
    ksu_lkm: Option<&Path>,
    ksu_init: Option<&Path>,
) -> Result<(Vec<u8>, Vec<u8>)> {
    ensure!(
        ksu_lkm.is_some() == ksu_init.is_some(),
        "specify both --ksu-lkm and --ksu-init together, or omit both to use the pinned built-in KernelSU bundle"
    );
    let default_lkm = profiles.join("run6/lkm/kernelsu.ko");
    let default_init = profiles.join("run6/lkm/ksuinit");
    let lkm_bytes = if let Some(path) = ksu_lkm {
        std::fs::read(path).with_context(|| format!("read {}", path.display()))?
    } else if default_lkm.is_file() {
        std::fs::read(&default_lkm).with_context(|| format!("read {}", default_lkm.display()))?
    } else {
        fetch_verified_asset(BUILTIN_KSU_LKM_URL, BUILTIN_KSU_LKM_SHA256, "built-in 6.6 kernelsu.ko")?
    };

    let init_bytes = if let Some(path) = ksu_init {
        std::fs::read(path).with_context(|| format!("read {}", path.display()))?
    } else if default_init.is_file() {
        std::fs::read(&default_init).with_context(|| format!("read {}", default_init.display()))?
    } else {
        fetch_verified_asset(BUILTIN_KSU_INIT_URL, BUILTIN_KSU_INIT_SHA256, "built-in ksuinit-aarch64")?
    };

    Ok((lkm_bytes, init_bytes))
}

fn elf64_aarch64_type(bytes: &[u8], label: &str) -> Result<u16> {
    ensure!(bytes.len() >= 64 && bytes.starts_with(b"\x7fELF"), "{label} is not a valid ELF binary");
    ensure!(bytes[4] == 2 && bytes[5] == 1, "{label} must be 64-bit little-endian ELF");
    let e_type = u16::from_le_bytes([bytes[16], bytes[17]]);
    let e_machine = u16::from_le_bytes([bytes[18], bytes[19]]);
    ensure!(e_machine == 183, "{label} must target AArch64 (EM_AARCH64=183, got {e_machine})");
    Ok(e_type)
}

fn has_vermagic_6_6(bytes: &[u8]) -> bool {
    bytes
        .split(|&b| b == 0)
        .filter_map(|field| field.strip_prefix(b"vermagic="))
        .any(|val| val.starts_with(b"6.6.") && val.get(4).is_some_and(u8::is_ascii_digit))
}

fn pack_builtin_ksu_bundle(rd: &mut Ramdisk, lkm_bytes: Vec<u8>, init_bytes: Vec<u8>) -> Result<()> {
    let lkm_type = elf64_aarch64_type(&lkm_bytes, "built-in kernelsu.ko")?;
    ensure!(
        lkm_type == 1,
        "built-in kernelsu.ko must be an ELF relocatable kernel module (ET_REL=1, got {lkm_type}); did you swap --ksu-lkm and --ksu-init?"
    );
    ensure!(
        has_vermagic_6_6(&lkm_bytes),
        "built-in kernelsu.ko lacks a Linux 6.6.* vermagic string"
    );
    let init_type = elf64_aarch64_type(&init_bytes, "built-in ksuinit")?;
    ensure!(
        matches!(init_type, 2 | 3),
        "built-in ksuinit must be an ELF executable (ET_EXEC=2 or ET_DYN=3, got {init_type}); did you swap --ksu-lkm and --ksu-init?"
    );
    upsert_file(rd, paths::KSU_LKM, 0o644, lkm_bytes)?;
    upsert_file(rd, paths::KSU_INIT, 0o755, init_bytes)?;
    Ok(())
}

fn pack_ntfs_3g(rd: &mut Ramdisk, bytes: Vec<u8>) -> Result<()> {
    let e_type = elf64_aarch64_type(&bytes, "ntfs-3g")?;
    ensure!(
        matches!(e_type, 2 | 3),
        "ntfs-3g must be an ELF executable (ET_EXEC=2 or ET_DYN=3, got {e_type})"
    );
    upsert_file(rd, NTFS_3G_RAMDISK_PATH, 0o755, bytes)
}

/// Replace an existing regular file in `rd` (updating its mode) or add it with `mode`.
fn upsert_file(rd: &mut Ramdisk, name: &str, mode: u32, data: Vec<u8>) -> Result<()> {
    if let Some(entry) = rd.entries.iter_mut().find(|e| e.name == name) {
        ensure!(entry.mode & S_IFMT == S_IFREG, "{name} is not a regular file");
        entry.mode = S_IFREG | (mode & 0o7777);
        entry.data = data;
        Ok(())
    } else {
        rd.add(name, mode, data)
    }
}

fn should_strip_qcom_rc_line(line: &str) -> bool {
    let mut parts = line.split_whitespace();
    let Some(cmd) = parts.next() else { return false };
    match cmd {
        "wait" => parts.next().is_some_and(|target| {
            target.starts_with("/sys/kernel/boot_adsp")
                || target.starts_with("/sys/class/power_supply/battery")
        }),
        "write" => {
            let Some(target) = parts.next() else { return false };
            target.ends_with("/mode")
                && (target.contains("ssusb")
                    || target.contains("dwc3")
                    || target.contains("ro.boot.usb.dwc3_msm"))
        }
        _ => false,
    }
}

fn strip_blocking_qcom_waits(rc: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rc.len());
    for line in rc.split_inclusive(|b| *b == b'\n') {
        let text = std::str::from_utf8(line).unwrap_or("");
        // Strip 10-second unbooted ADSP/battery wait stalls AND early init
        // `write .../{ssusb,dwc3}/mode` rules so `skyward` owns Qualcomm USB
        // DRD role bring-up after checking whether an OTG host device is
        // already attached (avoiding an early init race on cold-plugged OTG).
        if should_strip_qcom_rc_line(text) {
            continue;
        }
        out.extend_from_slice(line);
    }
    out
}

fn strip_previous_skyward_qcom_tuning(rc: &[u8]) -> Vec<u8> {
    const LEGACY_HEADER: &str = "# Qualcomm recovery performance & storage I/O tuning";
    let mut out = Vec::with_capacity(rc.len());
    let mut in_block = false;
    let mut saw_delimited = false;
    for line in rc.split_inclusive(|b| *b == b'\n') {
        let trimmed = std::str::from_utf8(line).map(str::trim).unwrap_or("");
        if trimmed == QCOM_TUNING_BEGIN {
            in_block = true;
            saw_delimited = true;
            continue;
        }
        if in_block {
            if trimmed == QCOM_TUNING_END {
                in_block = false;
            }
            continue;
        }
        out.extend_from_slice(line);
    }
    if !saw_delimited {
        let text = String::from_utf8_lossy(&out);
        if let Some(pos) = text.find(LEGACY_HEADER) {
            out.truncate(pos);
        }
    }
    while out.ends_with(b"\n\n") {
        out.pop();
    }
    out
}

fn format_qcom_tuning_block(tuning: &[u8]) -> Vec<u8> {
    let clean_tuning = strip_blocking_qcom_waits(tuning);
    let mut block = Vec::with_capacity(clean_tuning.len() + QCOM_TUNING_BEGIN.len() + QCOM_TUNING_END.len() + 4);
    block.extend_from_slice(QCOM_TUNING_BEGIN.as_bytes());
    block.push(b'\n');
    block.extend_from_slice(&clean_tuning);
    if !block.ends_with(b"\n") {
        block.push(b'\n');
    }
    block.extend_from_slice(QCOM_TUNING_END.as_bytes());
    block.push(b'\n');
    block
}

/// Preserve stock Qualcomm recovery `init.recovery.qcom.rc` rules (such as
/// `/dev/block/bootdevice` symlink) while stripping blocking ADSP/battery
/// `wait` stalls and early `*/mode` writes (deferred to `skyward` so USB DRD
/// bring-up never races cold-plugged OTG), and idempotently writing
/// Skyward's delimited CPU, UFS, and block-queue performance boost.
fn merge_qcom_rc(rd: &mut Ramdisk, tuning: &[u8]) -> Result<()> {
    let block = format_qcom_tuning_block(tuning);
    if let Some(existing) = rd.find("init.recovery.qcom.rc").map(|e| e.data.clone()) {
        let base = strip_previous_skyward_qcom_tuning(&strip_blocking_qcom_waits(&existing));
        let mut merged = base;
        if !merged.is_empty() {
            if !merged.ends_with(b"\n") {
                merged.push(b'\n');
            }
            merged.push(b'\n');
        }
        merged.extend_from_slice(&block);
        if merged != existing {
            rd.replace("init.recovery.qcom.rc", merged)?;
        }
    } else {
        rd.add("init.recovery.qcom.rc", 0o750, block)?;
    }
    Ok(())
}

/// Strip bundled 5.10 and stale 6.6 module trees before injecting freshly
/// compiled 6.6 kernel modules.
fn strip_marble_module_trees(rd: &mut Ramdisk) {
    let prefixes = ["lib/modules/5.10", "lib/modules/6.6", paths::MARBLE_FASTBOOT_MODULES];
    rd.entries.retain(|e| {
        !prefixes.into_iter().any(|p| {
            e.name == p || e.name.strip_prefix(p).is_some_and(|rest| rest.starts_with('/'))
        })
    });
}

fn check_dep_file_coverage(dep_path: &Path, modules_66: &Path) -> Result<()> {
    let dep_text = std::fs::read_to_string(dep_path)
        .with_context(|| format!("read {}", dep_path.display()))?;
    for line in dep_text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((lhs, rhs)) = line.split_once(':') {
            for tok in std::iter::once(lhs.trim()).chain(rhs.split_whitespace()) {
                let ko = Path::new(tok).file_name().and_then(|n| n.to_str()).unwrap_or(tok);
                if ko.ends_with(".ko") {
                    ensure!(
                        modules_66.join(ko).is_file(),
                        "staged 6.6 module directory {} lacks required module {ko} (referenced by {})",
                        modules_66.display(),
                        dep_path.display()
                    );
                }
            }
        }
    }
    Ok(())
}

/// Verify that `modules_66` supplies every `.ko` listed in `config.modules.load`,
/// `profiles/run6/modules.load`, `profiles/run6/modules.dep` (LHS + RHS), and
/// `modules_66/modules.dep` (LHS + RHS).
fn verify_run6_coverage(profiles: &Path, config: &skyward_config::DeviceConfig, modules_66: &Path) -> Result<()> {
    for name in &config.modules.load {
        let ko = format!("{}.ko", name.trim().trim_end_matches(".ko"));
        ensure!(
            modules_66.join(&ko).is_file(),
            "staged 6.6 module directory {} lacks module {ko} from device config",
            modules_66.display()
        );
    }
    let run6_load = profiles.join("run6/modules.load");
    let load_text = std::fs::read_to_string(&run6_load)
        .with_context(|| format!("read {}", run6_load.display()))?;
    for line in load_text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let ko = format!("{}.ko", line.trim_end_matches(".ko"));
        ensure!(
            modules_66.join(&ko).is_file(),
            "staged 6.6 module directory {} lacks module {ko} from {}",
            modules_66.display(),
            run6_load.display()
        );
    }
    check_dep_file_coverage(&profiles.join("run6/modules.dep"), modules_66)?;
    let staged_dep = modules_66.join("modules.dep");
    ensure!(
        staged_dep.is_file(),
        "staged 6.6 module directory {} lacks modules.dep",
        modules_66.display()
    );
    check_dep_file_coverage(&staged_dep, modules_66)?;
    Ok(())
}

/// The partition a recovery is made on, as a full update package names it.
const RECOVERY: &str = "recovery";

fn add_marble_fastboot_modules(rd: &mut Ramdisk, directory: &Path) -> Result<()> {
    add_driver_set(rd, directory, paths::MARBLE_FASTBOOT_MODULES)
}

fn add_driver_set(rd: &mut Ramdisk, directory: &Path, at: &str) -> Result<()> {
    for name in ["modules.load", "modules.dep", "msm_drm.ko", "dwc3-msm.ko"] {
        ensure!(directory.join(name).is_file(), "driver set in {} lacks {name}", directory.display());
    }
    let mut files = std::fs::read_dir(directory)?.collect::<std::io::Result<Vec<_>>>()?;
    files.sort_by_key(|entry| entry.file_name());
    for entry in files {
        let path = entry.path();
        ensure!(path.is_file(), "not a regular file: {}", path.display());
        let name = entry.file_name();
        let name = name.to_str().context("invalid driver set filename")?;
        ensure!(
            name.ends_with(".ko") || matches!(name, "modules.load" | "modules.dep" | "modules.options"),
            "unexpected driver set file {name}"
        );
        let name = if at.starts_with("lib/modules/") && name == "modules.load" {
            "modules.skyward"
        } else {
            name
        };
        rd.add(&format!("{at}/{name}"), 0o644, std::fs::read(&path)?)?;
    }
    Ok(())
}

fn add_marble_runtime(rd: &mut Ramdisk) -> Result<()> {
    const INIT: &str = "system/etc/init/hw/init.rc";
    rd.mkdir("apex/com.android.runtime")?;
    rd.link("system/bin/bootstrap/linker64", "/apex/com.android.runtime/bin/linker64")?;
    const FSTAB: &str = "system/etc/recovery.fstab";
    let mut fstab = rd.find(FSTAB).context("stock Marble Recovery has no fstab")?.data.clone();
    if !String::from_utf8_lossy(&fstab).contains("/vendor/firmware_mnt") {
        fstab.extend_from_slice(b"\n/dev/block/bootdevice/by-name/modem /vendor/firmware_mnt vfat ro,shortname=lower,uid=1000,gid=1000,dmask=227,fmask=337,context=u:object_r:firmware_file:s0 wait,slotselect\n");
        rd.replace(FSTAB, fstab)?;
    }
    let entry = rd.find(INIT).context("stock Recovery has no init.rc")?;
    let init = std::str::from_utf8(&entry.data).context("read stock Recovery init.rc")?;
    anyhow::ensure!(
        !init.lines().any(|line| {
            let mut fields = line.split_whitespace();
            fields.next() == Some("service") && matches!(fields.next(), Some("servicemanager" | "hwservicemanager"))
        }),
        "stock Recovery already defines a Binder service directory"
    );
    let usb_default = "    setprop sys.usb.configfs 0\n";
    anyhow::ensure!(init.matches(usb_default).count() == 1, "unexpected stock USB setup");
    let mut init = init.replacen(usb_default, "    setprop sys.usb.configfs 1\n    setprop sys.usb.controller a600000.dwc3\n", 1);
    let fastboot = "    seclabel u:r:fastbootd:s0\n";
    ensure!(init.matches(fastboot).count() == 1, "unexpected stock Fastbootd service");
    init = init.replacen(fastboot, &format!("{fastboot}    stdio_to_kmsg\n"), 1);
    init.push_str(include_str!("marble-runtime.rc"));
    rd.replace(INIT, init.into_bytes())?;

    const LINKER_CONFIG: &str = "system/etc/ld.config.txt";
    let entry = rd.find(LINKER_CONFIG).context("stock Recovery has no linker configuration")?;
    let defaults = std::str::from_utf8(&entry.data).context("read stock Recovery linker configuration")?;
    let (directories, recovery) = defaults.split_once("[recovery]").context("stock linker configuration has no Recovery section")?;
    let mut config = String::from("dir.skyward_services = /mnt/system/system/bin\ndir.skyward_services = /mnt/system_ext/bin\ndir.skyward_vendor = /vendor/bin/hw/\n");
    config.push_str(directories);
    config.push_str("[recovery]");
    config.push_str(recovery);
    config.push_str(include_str!("marble-linker.conf"));
    config.push_str(include_str!("marble-vendor-linker.conf"));
    rd.replace(LINKER_CONFIG, config.into_bytes())?;
    rd.add("system/etc/skyward-launch-service.sh", 0o644, include_bytes!("marble-launch-service.sh").to_vec())
}

fn take_stock_recovery(stock: &skyward_config::Stock, out: &Path) -> Result<()> {
    let parent = out.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent).with_context(|| format!("make {}", parent.display()))?;
    let work = tempfile::Builder::new().prefix(".stock").tempdir_in(parent).with_context(|| format!("make a folder in {}", parent.display()))?;
    let package = stock.package.as_deref().with_context(|| "the configuration names no package for its stock build, so its recovery partition cannot be taken out of it")?;
    let payload = unpayload::Payload::open_url(package).with_context(|| format!("open {package}"))?;
    let options = unpayload::ExtractOptions { output_dir: work.path().to_path_buf(), partitions: vec![RECOVERY.into()], ..Default::default() };
    let report = |event: unpayload::Event<'_>| match event {
        unpayload::Event::Started { partitions } => {
            for (name, bytes) in partitions {
                println!("taking {name} out of the package: {bytes} bytes");
            }
        }
        unpayload::Event::Extracted(image) => println!("took {} out: {} bytes", image.partition, image.size),
        unpayload::Event::Progress { .. } => {}
    };
    let taken = payload.extract(&options, &report).with_context(|| format!("take {RECOVERY} out of {package}"))?;
    let image = taken.iter().find(|i| i.partition == RECOVERY).with_context(|| format!("{package} holds no {RECOVERY} partition"))?;
    let sum = hex::encode(image.sha256.as_deref().context("the package's own sum of the image was not checked")?);
    ensure!(sum == stock.recovery, "the {RECOVERY} partition in {package} has the SHA-256 {sum}, where the configuration names {}", stock.recovery);
    std::fs::rename(&image.path, out).with_context(|| format!("move {} to {}", image.path.display(), out.display()))?;
    println!("wrote {} ({} bytes), its SHA-256 the one the configuration names", out.display(), image.size);
    Ok(())
}

fn partition_size(stock: &Path) -> Result<usize> {
    let mut file = File::open(stock).with_context(|| format!("open {}", stock.display()))?;
    let size = file.metadata().with_context(|| format!("stat {}", stock.display()))?.len();
    let mut magic = [0u8; 4];
    if size >= 64 {
        file.seek(SeekFrom::Start(size - 64)).with_context(|| format!("seek in {}", stock.display()))?;
        file.read_exact(&mut magic).with_context(|| format!("read {}", stock.display()))?;
    }
    ensure!(
        &magic == b"AVBf",
        "{} does not end in an AVB footer; give the whole recovery partition, as the phone or a full update package holds it",
        stock.display()
    );
    Ok(usize::try_from(size)?)
}

const BUILD_VERSION: [&str; 3] = ["ro.build.version.release", "ro.build.version.security_patch", "ro.vendor.build.security_patch"];
const TASK_PROFILES: &[u8] = include_bytes!("task_profiles.json");
const MTP_RC: &[u8] = include_bytes!("mtp.rc");
const QCOM_RC: &[u8] = include_bytes!("../../../profiles/init.recovery.qcom.rc");

fn without(props: &[u8], names: &[&str]) -> Vec<u8> {
    let mut out = Vec::with_capacity(props.len());
    for line in props.split_inclusive(|b| *b == b'\n') {
        let key = line.split(|b| *b == b'=').next().unwrap_or_default();
        if !names.iter().any(|n| n.as_bytes() == key) {
            out.extend_from_slice(line);
        }
    }
    out
}

fn write(out: &Path, img: &BootImage, bytes: &[u8]) -> Result<()> {
    std::fs::write(out, bytes).with_context(|| format!("write {}", out.display()))?;
    println!(
        "wrote {} ({} bytes kernel, {} bytes ramdisk, {} bytes in all)",
        out.display(),
        img.kernel.len(),
        img.ramdisk.len(),
        bytes.len()
    );
    Ok(())
}

fn list(image: &Path) -> Result<()> {
    let img = BootImage::read(image)?;
    let h = &img.header;
    println!(
        "header v{}  kernel {} bytes  ramdisk {} bytes  {:?}",
        h.header_version(),
        img.kernel.len(),
        img.ramdisk.len(),
        h.osversionpatch
    );
    if img.ramdisk.is_empty() {
        return Ok(());
    }
    let rd = Ramdisk::decode(&img.ramdisk)?;
    for e in &rd.entries {
        println!("{:06o} {:>5}:{:<5} {:>10}  {}", e.mode, e.uid, e.gid, e.data.len(), e.name);
    }
    println!("{} entries", rd.entries.len());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn official_tiann_kernelsu_bundle_constants_are_pinned_and_valid() {
        assert!(BUILTIN_KSU_LKM_URL.starts_with("https://github.com/tiann/KernelSU/releases/download/"));
        assert!(BUILTIN_KSU_INIT_URL.starts_with("https://github.com/tiann/KernelSU/releases/download/"));
        assert_eq!(BUILTIN_KSU_LKM_SHA256.len(), 64);
        assert_eq!(BUILTIN_KSU_INIT_SHA256.len(), 64);
        assert!(BUILTIN_KSU_LKM_SHA256.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(BUILTIN_KSU_INIT_SHA256.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn cli_parses_marble_66_subcommand_and_flags() {
        let cli = Cli::try_parse_from([
            "skyward-pack",
            "marble-66",
            "--base",
            "base.img",
            "--binary",
            "skyward",
            "--system-init",
            "system-init",
            "--tools",
            "skyward-tools",
            "--config",
            "devices/marble.toml",
            "--profiles",
            "profiles",
            "--modules-66",
            "modules",
            "--ksu-lkm",
            "ksu/kernelsu.ko",
            "--ksu-init",
            "ksu/ksuinit",
            "--ntfs-3g",
            "tools/ntfs-3g",
            "--partition-size",
            "104857600",
            "--rollback-index",
            "1",
            "--out",
            "out/recovery.img",
        ])
        .expect("marble-66 CLI flags parse");
        assert!(matches!(
            cli.cmd,
            Cmd::Marble66 {
                partition_size: 104_857_600,
                rollback_index: Some(1),
                diag: false,
                no_builtin_ksu: false,
                ntfs_3g: Some(_),
                ..
            }
        ));

        let recovery_cli = Cli::try_parse_from([
            "skyward-pack",
            "recovery",
            "--stock",
            "stock.img",
            "--binary",
            "skyward",
            "--system-init",
            "system-init",
            "--config",
            "devices/ishtar.toml",
            "--font",
            "MiSansVF.ttf",
            "--mono",
            "KirkMono-Regular.ttf",
            "--mono-license",
            "KirkMono-OFL.txt",
            "--ntfs-3g",
            "tools/ntfs-3g",
            "--out",
            "out/recovery.img",
        ])
        .expect("recovery CLI flags parse");
        assert!(matches!(recovery_cli.cmd, Cmd::Recovery { ntfs_3g: Some(_), .. }));
    }

    fn fake_elf64_aarch64(e_type: u16, e_machine: u16, tail: &[u8]) -> Vec<u8> {
        let mut buf = vec![0u8; 64];
        buf[..4].copy_from_slice(b"\x7fELF");
        buf[4] = 2; // ELFCLASS64
        buf[5] = 1; // ELFDATA2LSB
        buf[16..18].copy_from_slice(&e_type.to_le_bytes());
        buf[18..20].copy_from_slice(&e_machine.to_le_bytes());
        buf.extend_from_slice(tail);
        buf
    }

    #[test]
    fn pack_builtin_ksu_bundle_injects_lkm_and_ksuinit_into_ramdisk() {
        let mut rd = Ramdisk { entries: Vec::new() };
        let lkm = fake_elf64_aarch64(1, 183, b"\0vermagic=6.6.144-android15 SMP preempt mod_unload modversions aarch64\0");
        let init = fake_elf64_aarch64(3, 183, b"ksuinit");
        pack_builtin_ksu_bundle(&mut rd, lkm.clone(), init.clone()).unwrap();
        let ko = rd.find(paths::KSU_LKM).expect("kernelsu.ko packed");
        let ksuinit = rd.find(paths::KSU_INIT).expect("ksuinit packed");
        assert_eq!(ko.mode & 0o777, 0o644);
        assert_eq!(ksuinit.mode & 0o777, 0o755);
        assert_eq!(ko.data, lkm);
        assert_eq!(ksuinit.data, init);
    }

    #[test]
    fn pack_builtin_ksu_bundle_rejects_swapped_wrong_arch_and_wrong_vermagic_elfs() {
        let mut rd = Ramdisk { entries: Vec::new() };
        let good_lkm = fake_elf64_aarch64(1, 183, b"\0vermagic=6.6.144-4k\0");
        let good_init = fake_elf64_aarch64(2, 183, b"ksuinit");
        let x86_lkm = fake_elf64_aarch64(1, 62, b"\0vermagic=6.6.144-4k\0");
        let k510_lkm = fake_elf64_aarch64(1, 183, b"\0vermagic=5.10.209\0");

        assert!(pack_builtin_ksu_bundle(&mut rd, good_init.clone(), good_lkm.clone()).is_err(), "swapped args rejected");
        assert!(pack_builtin_ksu_bundle(&mut rd, x86_lkm, good_init.clone()).is_err(), "x86_64 LKM rejected");
        assert!(pack_builtin_ksu_bundle(&mut rd, k510_lkm, good_init.clone()).is_err(), "5.10 vermagic rejected");
        assert!(pack_builtin_ksu_bundle(&mut rd, good_lkm, fake_elf64_aarch64(3, 62, b"x86")).is_err(), "x86_64 ksuinit rejected");
    }

    #[test]
    fn pack_ntfs_3g_validates_elf_and_packs_at_system_bin_with_0755() {
        let mut rd = Ramdisk { entries: Vec::new() };
        let static_bin = fake_elf64_aarch64(2, 183, b"ntfs-3g-static");
        let pie_bin = fake_elf64_aarch64(3, 183, b"ntfs-3g-pie");

        pack_ntfs_3g(&mut rd, static_bin.clone()).unwrap();
        let entry = rd.find(NTFS_3G_RAMDISK_PATH).expect("ntfs-3g packed");
        assert_eq!(entry.mode, S_IFREG | 0o755);
        assert_eq!(entry.data, static_bin);

        // Replacing an existing entry updates both contents and mode cleanly.
        rd.entries.iter_mut().find(|e| e.name == NTFS_3G_RAMDISK_PATH).unwrap().mode = S_IFREG | 0o644;
        pack_ntfs_3g(&mut rd, pie_bin.clone()).unwrap();
        let updated = rd.find(NTFS_3G_RAMDISK_PATH).unwrap();
        assert_eq!(updated.mode, S_IFREG | 0o755);
        assert_eq!(updated.data, pie_bin);

        // Reject invalid magic, non-AArch64, and ET_REL objects.
        assert!(pack_ntfs_3g(&mut rd, b"not an elf".to_vec()).is_err());
        assert!(pack_ntfs_3g(&mut rd, fake_elf64_aarch64(2, 62, b"x86_64")).is_err());
        assert!(pack_ntfs_3g(&mut rd, fake_elf64_aarch64(1, 183, b"relocatable")).is_err());
    }

    #[test]
    fn load_builtin_ksu_bundle_rejects_half_specified_cli_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("dummy");
        std::fs::write(&f, b"x").unwrap();
        assert!(load_builtin_ksu_bundle(dir.path(), Some(&f), None).is_err());
        assert!(load_builtin_ksu_bundle(dir.path(), None, Some(&f)).is_err());
    }

    #[test]
    fn upsert_file_updates_mode_on_replacement_and_rejects_non_regular() {
        let mut rd = Ramdisk { entries: Vec::new() };
        rd.add("skyward/load-marble.sh", 0o644, b"old".to_vec()).unwrap();
        upsert_file(&mut rd, "skyward/load-marble.sh", 0o750, b"new".to_vec()).unwrap();
        let entry = rd.find("skyward/load-marble.sh").unwrap();
        assert_eq!(entry.mode, S_IFREG | 0o750);
        assert_eq!(entry.data, b"new");
        rd.link("skyward/map", "system-init").unwrap();
        assert!(upsert_file(&mut rd, "skyward/map", 0o755, b"bin".to_vec()).is_err());
    }

    #[test]
    fn resolve_marble_rollback_index_honors_explicit_zero() {
        assert_eq!(resolve_marble_rollback_index(Some(0), Some(3)), 0);
        assert_eq!(resolve_marble_rollback_index(Some(5), Some(1)), 5);
        assert_eq!(resolve_marble_rollback_index(None, Some(0)), 1);
        assert_eq!(resolve_marble_rollback_index(None, Some(2)), 2);
        assert_eq!(resolve_marble_rollback_index(None, None), 1);
    }

    #[test]
    fn patch_prop_default_is_idempotent_and_strips_build_version() {
        let mut rd = Ramdisk { entries: Vec::new() };
        rd.add(
            paths::PROP_DEFAULT,
            0o644,
            b"ro.build.version.release=15\nro.secure=1\nro.product.name=marble".to_vec(),
        )
        .unwrap();
        patch_prop_default(&mut rd).unwrap();
        let once = rd.find(paths::PROP_DEFAULT).unwrap().data.clone();
        let text = std::str::from_utf8(&once).unwrap();
        assert!(!text.contains("ro.build.version.release="));
        assert!(!text.contains("ro.secure=1"));
        assert_eq!(text.matches("ro.secure=0").count(), 1);
        assert_eq!(text.matches("ro.adb.secure=0").count(), 1);
        assert_eq!(text.matches("ro.debuggable=1").count(), 1);
        assert_eq!(text.matches("ro.ota.allow_downgrade=true").count(), 1);
        patch_prop_default(&mut rd).unwrap();
        assert_eq!(rd.find(paths::PROP_DEFAULT).unwrap().data, once);
    }

    #[test]
    fn verify_run6_coverage_checks_config_load_and_dep_lhs_and_rhs() {
        let dir = tempfile::tempdir().unwrap();
        let profiles = dir.path().join("profiles");
        let run6 = profiles.join("run6");
        let mods = dir.path().join("mods");
        std::fs::create_dir_all(&run6).unwrap();
        std::fs::create_dir_all(&mods).unwrap();
        std::fs::write(run6.join("modules.load"), "a\nb\n").unwrap();
        std::fs::write(run6.join("modules.dep"), "a.ko: c.ko\nb.ko:\nc.ko:\n").unwrap();
        std::fs::write(mods.join("modules.dep"), "a.ko: c.ko d.ko\nb.ko:\nc.ko:\nd.ko:\n").unwrap();
        let cfg = skyward_config::DeviceConfig::parse("[device]\ncodename = \"marble\"\n[modules]\nload = [\"a\", \"b\"]\n").unwrap();

        for name in ["a.ko", "b.ko", "c.ko"] {
            std::fs::write(mods.join(name), b"ko").unwrap();
        }
        assert!(verify_run6_coverage(&profiles, &cfg, &mods).is_err(), "missing RHS d.ko in staged modules.dep");
        std::fs::write(mods.join("d.ko"), b"ko").unwrap();
        assert!(verify_run6_coverage(&profiles, &cfg, &mods).is_ok());
    }

    #[test]
    fn the_lines_that_set_a_name_are_the_only_ones_left_out() {
        let props = b"ro.build.id=TQ\nro.build.version.release=13\nro.build.version.release_or_codename=13\nro.product.name=ishtar\n\
ro.vendor.build.security_patch=2026-10-01\nro.vendor.build.security_patch_level=1\n";
        let out = without(props, &BUILD_VERSION);
        let text = String::from_utf8(out).expect("property files are text");
        assert!(!text.contains("ro.build.version.release=13"));
        assert!(!text.contains("ro.vendor.build.security_patch=2026-10-01"), "the vendor partition's patch level is left out too");
        assert!(text.contains("ro.build.version.release_or_codename=13"), "a longer name is left alone");
        assert!(text.contains("ro.vendor.build.security_patch_level=1"), "a longer name is left alone");
        assert!(text.contains("ro.build.id=TQ") && text.contains("ro.product.name=ishtar"));
    }

    #[test]
    fn the_profiles_name_all_the_recovery_asks_for() {
        let profiles: serde_json::Value = serde_json::from_slice(TASK_PROFILES).expect("the profiles are JSON");
        let names = |key: &str| -> Vec<String> {
            profiles[key].as_array().expect("a list").iter().map(|p| p["Name"].as_str().expect("a name").to_string()).collect()
        };
        let (plain, aggregate) = (names("Profiles"), names("AggregateProfiles"));
        let asked = [
            "SCHED_SP_DEFAULT",
            "SCHED_SP_BACKGROUND",
            "SCHED_SP_FOREGROUND",
            "SCHED_SP_TOP_APP",
            "SCHED_SP_SYSTEM",
            "SCHED_SP_RT_APP",
            "CPUSET_SP_DEFAULT",
            "CPUSET_SP_BACKGROUND",
            "CPUSET_SP_FOREGROUND",
            "CPUSET_SP_TOP_APP",
            "CPUSET_SP_SYSTEM",
            "CPUSET_SP_RESTRICTED",
            "BlkIOBackground",
            "BlkIOForeground",
            "ServiceCapacityLow",
        ];
        for name in asked {
            assert!(plain.iter().chain(&aggregate).any(|n| n == name), "{name} is missing");
        }
        for a in profiles["AggregateProfiles"].as_array().expect("a list") {
            for part in a["Profiles"].as_array().expect("a list") {
                let part = part.as_str().expect("a name");
                assert!(plain.iter().any(|n| n == part), "{} is made of {part}, which is not a profile", a["Name"]);
            }
        }
    }

    #[test]
    fn the_partition_is_as_large_as_a_stock_image_ending_in_its_footer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recovery.img");
        let mut whole = vec![0u8; 8192];
        whole[8192 - 64..8192 - 60].copy_from_slice(b"AVBf");
        std::fs::write(&path, &whole).unwrap();
        assert_eq!(partition_size(&path).unwrap(), 8192);
        std::fs::write(&path, &whole[..8000]).unwrap();
        assert!(partition_size(&path).is_err(), "an image cut short of its partition's end");
        std::fs::write(&path, b"AVBf").unwrap();
        assert!(partition_size(&path).is_err(), "too short to end in a footer");
    }

    #[test]
    fn qcom_recovery_rc_sets_performance_governors_ufs_pm_and_block_queues() {
        let rc = std::str::from_utf8(QCOM_RC).expect("qcom rc is utf-8");
        for expected in [
            "policy0/scaling_governor performance",
            "policy4/scaling_governor performance",
            "policy7/scaling_governor performance",
            "1d84000.ufshc/governor performance",
            "1d84000.ufshc/power/control on",
            "/sys/block/sda/queue/read_ahead_kb 2048",
            "/sys/block/sdf/queue/nr_requests 256",
            "/sys/block/dm-0/queue/read_ahead_kb 2048",
            "/sys/block/dm-0/queue/nr_requests 256",
        ] {
            assert!(rc.contains(expected), "missing {expected}");
        }
    }

    #[test]
    fn merge_qcom_rc_preserves_stock_bootdevice_strips_blocking_waits_and_is_idempotent() {
        let mut rd = Ramdisk { entries: Vec::new() };
        let stock = b"on fs\n    wait /dev/block/platform/soc/${ro.boot.bootdevice}\n    symlink /dev/block/platform/soc/${ro.boot.bootdevice} /dev/block/bootdevice\n    write /sys/bus/platform/devices/a600000.ssusb/mode peripheral\n    write /sys/bus/platform/devices/${ro.boot.usb.dwc3_msm}/mode peripheral\n    write\t/sys/bus/platform/devices/${ro.boot.usb.dwc3_msm:-a600000.dwc3}/mode peripheral\n    write /sys/devices/platform/soc/a600000.dwc3/mode peripheral\n    wait\t/sys/kernel/boot_adsp/boot\n    wait /sys/class/power_supply/battery\n";
        rd.add("init.recovery.qcom.rc", 0o750, stock.to_vec()).unwrap();
        merge_qcom_rc(&mut rd, QCOM_RC).unwrap();
        let once = rd.find("init.recovery.qcom.rc").unwrap().data.clone();
        let text = std::str::from_utf8(&once).unwrap();
        assert!(text.contains("/dev/block/bootdevice"));
        assert!(!text.contains("wait\t/sys/kernel/boot_adsp"));
        assert!(!text.contains("wait /sys/class/power_supply/battery"));
        assert!(!text.contains("ssusb/mode"));
        assert!(!text.contains("dwc3_msm}/mode"));
        assert!(!text.contains("dwc3_msm:-a600000.dwc3}/mode"));
        assert!(!text.contains("a600000.dwc3/mode"));
        assert!(text.contains(QCOM_TUNING_BEGIN));
        assert!(text.contains(QCOM_TUNING_END));
        assert!(text.contains("policy0/scaling_governor performance"));
        merge_qcom_rc(&mut rd, QCOM_RC).unwrap();
        assert_eq!(rd.find("init.recovery.qcom.rc").unwrap().data, once);

        // Upgrading tuning replaces the delimited block rather than freezing stale rules.
        merge_qcom_rc(&mut rd, b"on boot\n    write /sys/devices/system/cpu/cpufreq/policy0/scaling_governor performance\n    # updated\n").unwrap();
        let updated = std::str::from_utf8(&rd.find("init.recovery.qcom.rc").unwrap().data).unwrap();
        assert!(updated.contains("# updated"));
        assert_eq!(updated.matches(QCOM_TUNING_BEGIN).count(), 1);
    }

    #[test]
    fn strip_marble_module_trees_removes_510_and_replaces_66_cleanly() {
        let mut rd = Ramdisk { entries: Vec::new() };
        rd.add("lib/modules/5.10/msm_drm.ko", 0o644, b"old510".to_vec()).unwrap();
        rd.add("lib/modules/6.6/msm_drm.ko", 0o644, b"old66".to_vec()).unwrap();
        rd.add("skyward/device.toml", 0o644, b"keep".to_vec()).unwrap();
        strip_marble_module_trees(&mut rd);
        assert!(rd.find("lib/modules/5.10/msm_drm.ko").is_none());
        assert!(rd.find("lib/modules/5.10").is_none());
        assert!(rd.find("lib/modules/6.6/msm_drm.ko").is_none());
        assert!(rd.find("skyward/device.toml").is_some());

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("modules.load"), b"msm_drm\ndwc3-msm\n").unwrap();
        std::fs::write(dir.path().join("modules.dep"), b"msm_drm.ko:\ndwc3-msm.ko:\n").unwrap();
        std::fs::write(dir.path().join("msm_drm.ko"), b"new66drm").unwrap();
        std::fs::write(dir.path().join("dwc3-msm.ko"), b"new66usb").unwrap();
        add_driver_set(&mut rd, dir.path(), "lib/modules/6.6").unwrap();
        assert_eq!(rd.find("lib/modules/6.6/msm_drm.ko").unwrap().data, b"new66drm");
        assert!(rd.find("lib/modules/6.6/modules.skyward").is_some());
    }

    #[test]
    fn a_file_without_a_last_newline_keeps_its_last_line() {
        let out = without(b"a=1\nro.build.version.release=13", &BUILD_VERSION);
        assert_eq!(out, b"a=1\n");
        let kept = without(b"a=1\nb=2", &BUILD_VERSION);
        assert_eq!(kept, b"a=1\nb=2");
    }
}
