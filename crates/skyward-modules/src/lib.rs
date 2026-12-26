use anyhow::{bail, Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

pub mod modprobe;

/// Where a module source's files are in the recovery: the vendor_boot
/// ramdisk's modules under /lib/modules, the vendor_dlkm and vendor
/// partitions where they are mounted, and the kernel's own modules in
/// system_dlkm, which it also keeps in one folder.
pub fn source_dir(source: &str) -> Result<PathBuf> {
    Ok(PathBuf::from(match source {
        "vendor_boot" => "/lib/modules",
        "vendor_dlkm" => "/vendor_dlkm/lib/modules",
        "vendor" => "/vendor/lib/modules",
        "system_dlkm" => "/system_dlkm/flatten/lib/modules",
        _ => bail!("unknown module source {source:?}"),
    }))
}

/// Load `names` (module names without `.ko`) with their dependencies. Each
/// comes from the first of `dirs` that holds it, and its dependencies from
/// that directory's modules.dep; a module the kernel already has counts as
/// loaded. Returns the files loaded, dependencies first.
///
/// Each module is given the settings the kernel's command line and the
/// source's `modules.options` name for it. Without them a driver that has no
/// default for a required parameter does not come up: `msm_drm` takes the
/// panel to drive as `msm_drm.dsi_display0=<node>:<config>`, which the
/// bootloader puts on the command line, and a display driver loaded without
/// it probes nothing and leaves the screen dark.
/// Collect per-module options from `modules.options` files first, then append
/// `cmdline` `module.option=value` settings (matching Android's `libmodprobe`
/// and kernel parameter override order: later command-line arguments override
/// matching keys while preserving non-conflicting `modules.options` settings).
fn collect_options(cmdline: &str, option_files: &[String]) -> BTreeMap<String, String> {
    let mut options: BTreeMap<String, String> = BTreeMap::new();
    for text in option_files {
        for line in text.lines() {
            let mut fields = line.split_whitespace();
            if fields.next() != Some("options") {
                continue;
            }
            let Some(module) = fields.next().and_then(modprobe::canonical) else {
                continue;
            };
            let settings = fields.collect::<Vec<_>>().join(" ");
            if !settings.is_empty() {
                options.entry(module).or_insert(settings);
            }
        }
    }
    for (module, option) in modprobe::cmdline_options(cmdline) {
        if let Some(module) = modprobe::canonical(&module) {
            options
                .entry(module)
                .and_modify(|o| {
                    o.push(' ');
                    o.push_str(&option);
                })
                .or_insert(option);
        }
    }
    options
}

pub fn load(dirs: &[PathBuf], names: &[String]) -> Result<Vec<PathBuf>> {
    let cmdline = fs::read_to_string("/proc/cmdline").unwrap_or_default();
    let option_files: Vec<String> = dirs
        .iter()
        .map(|dir| fs::read_to_string(dir.join("modules.options")).unwrap_or_default())
        .collect();
    let options = collect_options(&cmdline, &option_files);
    let present = kernel_present_modules();
    let files = priority_plan(dirs, names, &present)?;
    for path in &files {
        let key = modprobe::canonical(&path.to_string_lossy()).context("bad module name")?;
        insmod(path, options.get(&key).map(String::as_str).unwrap_or(""))?;
    }
    Ok(files)
}

/// A `modules.dep` graph: each module file mapped to the module files it
/// depends on. Keys and values are reduced to bare file names so the graph is
/// independent of where the modules were sourced from (GKI devices keep them
/// in several places: vendor_boot ramdisk, vendor_dlkm, vendor).
#[derive(Debug, Default)]
pub struct ModuleGraph {
    pub base: PathBuf,
    pub deps: BTreeMap<String, Vec<String>>,
}

pub fn parse_dep(base: impl AsRef<Path>) -> Result<ModuleGraph> {
    let base = base.as_ref().to_path_buf();
    let dep_path = base.join("modules.dep");
    let text = fs::read_to_string(&dep_path)
        .with_context(|| format!("read {}", dep_path.display()))?;
    let mut deps = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some((lhs, rhs)) = line.split_once(':') else {
            continue;
        };
        let name = basename(lhs.trim());
        let ds = rhs.split_whitespace().map(basename).collect();
        deps.insert(name, ds);
    }
    Ok(ModuleGraph { base, deps })
}

fn basename(p: &str) -> String {
    Path::new(p)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.to_string())
}

impl ModuleGraph {
    /// Topologically ordered load list. With an empty `requested`, every module
    /// in the graph is scheduled; otherwise only the requested modules and
    /// their transitive dependencies, dependencies first.
    pub fn load_order(&self, requested: &[String]) -> Vec<String> {
        let mut order = Vec::new();
        let mut seen = BTreeSet::new();
        let list: Vec<String> = if requested.is_empty() {
            self.deps.keys().cloned().collect()
        } else {
            requested.to_vec()
        };
        for m in list {
            self.visit(&m, &mut seen, &mut order);
        }
        order
    }

    fn visit(&self, m: &str, seen: &mut BTreeSet<String>, order: &mut Vec<String>) {
        if !seen.insert(m.to_string()) {
            return;
        }
        if let Some(ds) = self.deps.get(m) {
            for d in ds {
                self.visit(d, seen, order);
            }
        }
        order.push(m.to_string());
    }

    pub fn resolve_path(&self, module: &str) -> Option<PathBuf> {
        let direct = self.base.join(module);
        if direct.exists() {
            return Some(direct);
        }
        find_file(&self.base, module)
    }
}

fn find_file(dir: &Path, name: &str) -> Option<PathBuf> {
    let rd = fs::read_dir(dir).ok()?;
    for e in rd.flatten() {
        let Ok(ft) = e.file_type() else {
            continue;
        };
        let p = e.path();
        if ft.is_dir() {
            if has_module_metadata(&p) {
                continue;
            }
            if let Some(f) = find_file(&p, name) {
                return Some(f);
            }
        } else if p.file_name().map(|s| s == name).unwrap_or(false) {
            return Some(p);
        }
    }
    None
}

/// Hand the open module `file` to the kernel with the settings `params`.
#[cfg(target_os = "android")]
fn finit_module(file: &fs::File, params: &str) -> std::io::Result<()> {
    use std::os::unix::io::AsRawFd;
    let params = std::ffi::CString::new(params).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let rc = unsafe { libc::syscall(libc::SYS_finit_module, file.as_raw_fd(), params.as_ptr(), 0 as libc::c_int) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(target_os = "android"))]
fn finit_module(_file: &fs::File, _params: &str) -> std::io::Result<()> {
    Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "modules are loaded only on the phone"))
}

pub fn insmod(path: impl AsRef<Path>, params: &str) -> Result<()> {
    let path = path.as_ref();
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| format!("open {}", path.display()))?;
    match finit_module(&f, params) {
        Ok(()) => Ok(()),
        // Already loaded is success for our purposes.
        Err(e) if e.raw_os_error() == Some(libc::EEXIST) => Ok(()),
        Err(e) => Err(e).with_context(|| format!("finit_module {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orders_dependencies_first() {
        let mut deps = BTreeMap::new();
        deps.insert("a.ko".to_string(), vec!["b.ko".to_string()]);
        deps.insert("b.ko".to_string(), vec!["c.ko".to_string()]);
        deps.insert("c.ko".to_string(), vec![]);
        let g = ModuleGraph { base: PathBuf::new(), deps };
        let order = g.load_order(&["a.ko".to_string()]);
        assert_eq!(order, vec!["c.ko", "b.ko", "a.ko"]);
    }

    #[test]
    fn strips_paths_to_basenames() {
        assert_eq!(basename("kernel/drivers/foo/bar.ko"), "bar.ko");
    }

    /// The settings a module is loaded with: `modules.options` first, then the
    /// command line's `module.option=value` words appended so command-line
    /// settings override matching keys while preserving other options.
    fn settings(cmdline: &str, options_file: &str) -> BTreeMap<String, String> {
        collect_options(cmdline, &[options_file.to_string()])
    }

    /// marble's own command line, as its bootloader passes it: the display
    /// driver is told which panel to drive, and without that it drives none.
    const MARBLE_CMDLINE: &str = "console=ttyMSM0,115200n8 loglevel=6 kpti=0 \
        msm_drm.dsi_display0=qcom,mdss_dsi_m16t_36_0d_0b_dsc_vid: msm_drm.oled_wp=0000000000000000 \
        msm_drm.debugpolicy=0x20 rootwait ro init=/init\n";

    #[test]
    fn a_module_is_given_the_settings_the_command_line_names_for_it() {
        let s = settings(MARBLE_CMDLINE, "");
        // All three of msm_drm's settings, joined as the kernel takes them.
        assert_eq!(
            s.get("msm_drm").map(String::as_str),
            Some("dsi_display0=qcom,mdss_dsi_m16t_36_0d_0b_dsc_vid: oled_wp=0000000000000000 debugpolicy=0x20")
        );
        // Another module gets none of them.
        assert!(!s.contains_key("dwc3_msm"));
    }

    #[test]
    fn modules_options_supplies_settings_the_command_line_does_not() {
        let s = settings("other.thing=1\n", "options msm_drm debugpolicy=0x20\noptions foo bar=2\n");
        assert_eq!(s.get("msm_drm").map(String::as_str), Some("debugpolicy=0x20"));
        assert_eq!(s.get("foo").map(String::as_str), Some("bar=2"));
    }

    #[test]
    fn the_command_line_wins_over_modules_options() {
        let s = settings(MARBLE_CMDLINE, "options msm_drm extra=1 debugpolicy=0xff\n");
        // modules.options comes first and command-line parameters are appended
        // after it so command-line keys win in the kernel while non-conflicting
        // options from modules.options are kept.
        assert_eq!(
            s.get("msm_drm").map(String::as_str),
            Some("extra=1 debugpolicy=0xff dsi_display0=qcom,mdss_dsi_m16t_36_0d_0b_dsc_vid: oled_wp=0000000000000000 debugpolicy=0x20")
        );
    }
}

/// Modules already active in the running kernel, either dynamically loaded
/// (`/proc/modules`) or built into `Image` (`/sys/module/<name>`).
fn kernel_present_modules() -> BTreeSet<String> {
    let mut present: BTreeSet<String> = fs::read_to_string("/proc/modules")
        .unwrap_or_default()
        .lines()
        .filter_map(|s| s.split_whitespace().next().and_then(modprobe::canonical))
        .collect();
    if let Ok(entries) = fs::read_dir("/sys/module") {
        for e in entries.flatten() {
            if let Ok(name) = e.file_name().into_string()
                && let Some(canon) = modprobe::canonical(&name)
            {
                present.insert(canon);
            }
        }
    }
    present
}

/// Alternate `.ko` names used across Qualcomm 5.10 / 6.6 trees for the same
/// logical WLAN driver.
fn module_aliases(canonical: &str) -> &'static [&'static str] {
    match canonical {
        "qca_cld3_wlan" => &["qca_cld3_qca6490", "wlan"],
        "qca_cld3_qca6490" => &["qca_cld3_wlan", "wlan"],
        _ => &[],
    }
}

/// Metadata files that mark a directory as an independent module tree (such as
/// `/lib/modules/6.6` or `/lib/modules/5.10` nested under `/lib/modules`).
const MODULE_ROOT_MARKERS: [&str; 3] = ["modules.dep", "modules.skyward", "modules.load"];

fn has_module_metadata(dir: &Path) -> bool {
    MODULE_ROOT_MARKERS.iter().any(|marker| dir.join(marker).is_file())
}

fn normalize_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut comps: Vec<Component<'_>> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(comps.last(), Some(Component::Normal(_))) {
                    comps.pop();
                } else if !matches!(comps.last(), Some(Component::RootDir)) {
                    comps.push(comp);
                }
            }
            other => comps.push(other),
        }
    }
    comps.into_iter().collect()
}

fn is_excluded_subdir(path: &Path, excluded_dirs: &BTreeSet<PathBuf>) -> bool {
    if has_module_metadata(path) {
        return true;
    }
    if excluded_dirs.contains(&normalize_path(path)) {
        return true;
    }
    if let Ok(canon) = fs::canonicalize(path)
        && excluded_dirs.contains(&canon)
    {
        return true;
    }
    false
}

/// Recursively discover `.ko` files under `dir` (accepting symlinks to regular
/// `.ko` files, resolving them to their canonical file paths so `insmod` can
/// open them with `O_NOFOLLOW`, while never recursing through symlinked
/// directories, independent module trees carrying their own metadata files, or
/// subdirectories explicitly listed as separate entries in `dirs`).
fn walk_ko(dir: &Path, excluded_dirs: &BTreeSet<PathBuf>, out: &mut Vec<(String, PathBuf)>) -> Result<()> {
    let mut entries: Vec<_> = fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let ft = entry.file_type()?;
        let path = entry.path();
        if ft.is_dir() {
            if is_excluded_subdir(&path, excluded_dirs) {
                continue;
            }
            walk_ko(&path, excluded_dirs, out)?;
            continue;
        }
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !name.ends_with(".ko") {
            continue;
        }
        if ft.is_file() {
            out.push((name, path));
        } else if ft.is_symlink() && path.is_file() {
            let resolved = fs::canonicalize(&path).unwrap_or(path);
            out.push((name, resolved));
        }
    }
    Ok(())
}

/// Resolve every edge against the first provider, including dependencies of a
/// module that lives in another partition. Never retry a rejected signature.
pub fn priority_plan(dirs: &[PathBuf], names: &[String], present: &BTreeSet<String>) -> Result<Vec<PathBuf>> {
    let mut dir_roots = BTreeSet::new();
    for d in dirs {
        dir_roots.insert(normalize_path(d));
        if let Ok(canon) = fs::canonicalize(d) {
            dir_roots.insert(canon);
        }
    }
    let mut map = BTreeMap::new();
    let mut graph = ModuleGraph::default();
    for dir in dirs {
        if !dir.is_dir() {
            continue;
        }
        let deps: BTreeMap<String, Vec<String>> = if dir.join("modules.dep").is_file() {
            parse_dep(dir)?
                .deps
                .into_iter()
                .filter_map(|(k, v)| {
                    let key = modprobe::canonical(&k)?;
                    let vals = v.into_iter().filter_map(|x| modprobe::canonical(&x)).collect();
                    Some((key, vals))
                })
                .collect()
        } else {
            BTreeMap::new()
        };
        let mut kos = Vec::new();
        walk_ko(dir, &dir_roots, &mut kos)?;
        for (name, path) in kos {
            let Some(key) = modprobe::canonical(&name) else {
                continue;
            };
            if map.contains_key(&key) {
                continue;
            }
            map.insert(key.clone(), path);
            let ds = deps.get(&key).cloned().unwrap_or_default();
            graph.deps.insert(key, ds);
        }
    }
    for name in present {
        graph.deps.remove(name);
    }
    let mut ask = Vec::new();
    for n in names {
        let Some(canon) = modprobe::canonical(n) else {
            continue;
        };
        if present.contains(&canon) || map.contains_key(&canon) {
            ask.push(canon);
        } else if let Some(alias) = module_aliases(&canon)
            .iter()
            .copied()
            .find(|a| present.contains(*a) || map.contains_key(*a))
        {
            ask.push(alias.to_string());
        } else {
            ask.push(canon);
        }
    }
    if ask.is_empty() {
        return Ok(Vec::new());
    }
    graph
        .load_order(&ask)
        .into_iter()
        .filter(|m| !present.contains(m))
        .map(|m| map.get(&m).cloned().with_context(|| format!("missing module {m} in {dirs:?}")))
        .collect()
}

#[test]
fn marble_priority_and_missing_module_fallback() {
    let temp = tempfile::tempdir().unwrap();
    let dirs: Vec<_> = ["vendor_boot", "vendor_dlkm", "static"].map(|d| temp.path().join(d)).to_vec();
    for d in &dirs {
        fs::create_dir(d).unwrap();
        fs::write(d.join("modules.dep"), "").unwrap();
    }
    for (i, n) in [(0, "bus"), (1, "drm"), (1, "bus"), (2, "touch"), (2, "drm"), (2, "bus")] {
        fs::write(dirs[i].join(format!("{n}.ko")), []).unwrap();
    }
    fs::write(dirs[1].join("modules.dep"), "drm.ko: bus.ko\n").unwrap();
    fs::write(dirs[2].join("modules.dep"), "touch.ko: drm.ko\n").unwrap();
    let want = ["touch".to_string()];
    assert_eq!(
        priority_plan(&dirs, &want, &BTreeSet::new()).unwrap(),
        [dirs[0].join("bus.ko"), dirs[1].join("drm.ko"), dirs[2].join("touch.ko")]
    );
    assert_eq!(priority_plan(&dirs[1..], &want, &BTreeSet::new()).unwrap()[0], dirs[1].join("bus.ko"));
    assert!(priority_plan(&dirs[..2], &want, &BTreeSet::new()).is_err());
    assert!(priority_plan(&dirs[..2], &want, &BTreeSet::from(["touch".into()])).unwrap().is_empty());
}

#[test]
fn priority_plan_discovers_nested_and_symlinked_modules_with_canonical_deps() {
    let temp = tempfile::tempdir().unwrap();
    let real_dir = temp.path().join("lib/modules/kernel/drivers");
    let flat_dir = temp.path().join("flatten");
    fs::create_dir_all(&real_dir).unwrap();
    fs::create_dir_all(&flat_dir).unwrap();
    let dep_ko = real_dir.join("qcom-bus.ko");
    let top_ko = real_dir.join("qcom_top.ko");
    fs::write(&dep_ko, []).unwrap();
    fs::write(&top_ko, []).unwrap();
    // Symlink in flattened dir pointing to real .ko
    std::os::unix::fs::symlink(&dep_ko, flat_dir.join("qcom-bus.ko")).unwrap();
    // modules.dep uses underscore while filename uses dash (and vice versa)
    fs::write(temp.path().join("lib/modules/modules.dep"), "kernel/drivers/qcom-top.ko: kernel/drivers/qcom_bus.ko\n").unwrap();
    let dirs = [flat_dir, temp.path().join("lib/modules")];
    let plan = priority_plan(&dirs, &["qcom-top".to_string()], &BTreeSet::new()).unwrap();
    assert_eq!(plan, [fs::canonicalize(&dep_ko).unwrap(), top_ko]);
}

#[test]
fn qcacld_alias_and_builtin_modules_resolve_cleanly() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("dlkm");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("cnss2.ko"), []).unwrap();
    fs::write(dir.join("qca_cld3_qca6490.ko"), []).unwrap();
    fs::write(dir.join("modules.dep"), "qca_cld3_qca6490.ko: cnss2.ko
cnss2.ko:
").unwrap();
    let ask = ["mhi".to_string(), "qrtr".to_string(), "cnss2".to_string(), "qca_cld3_wlan".to_string()];
    let present = BTreeSet::from(["mhi".to_string(), "qrtr".to_string()]);
    let plan = priority_plan(std::slice::from_ref(&dir), &ask, &present).unwrap();
    assert_eq!(plan, [dir.join("cnss2.ko"), dir.join("qca_cld3_qca6490.ko")]);
}

#[test]
fn marble_nested_66_fallback_preserves_live_precedence_and_modules_dep() {
    let temp = tempfile::tempdir().unwrap();
    let vendor_boot_tmp = temp.path().join("tmp/vendor_modules/lib/modules/6.6.165");
    let lib_modules = temp.path().join("lib/modules");
    let static_66 = lib_modules.join("6.6");
    let vendor_dlkm = temp.path().join("vendor_dlkm/lib/modules");
    fs::create_dir_all(&vendor_boot_tmp).unwrap();
    fs::create_dir_all(&static_66).unwrap();
    fs::create_dir_all(&vendor_dlkm).unwrap();

    // Exact Marble 6.6 layout: /lib/modules has NO modules.dep of its own, and
    // holds nested /lib/modules/6.6/ with its own modules.dep + modules.skyward.
    for ko in ["mtd.ko", "mtdoops.ko", "pm8941-pwrkey.ko", "msm_drm.ko"] {
        fs::write(static_66.join(ko), []).unwrap();
    }
    fs::write(
        static_66.join("modules.dep"),
        "pm8941-pwrkey.ko: mtdoops.ko\nmtdoops.ko: mtd.ko\nmtd.ko:\nmsm_drm.ko:\n",
    )
    .unwrap();
    fs::write(static_66.join("modules.skyward"), "pm8941-pwrkey.ko\nmsm_drm.ko\n").unwrap();

    // Live vendor_dlkm provides msm_drm.ko (should win over nested /lib/modules/6.6).
    fs::write(vendor_dlkm.join("msm_drm.ko"), []).unwrap();
    fs::write(vendor_dlkm.join("modules.dep"), "msm_drm.ko:\n").unwrap();

    let dirs = vec![
        vendor_boot_tmp.clone(),
        lib_modules.clone(),
        vendor_dlkm.clone(),
        static_66.clone(),
    ];

    // (i) Live vendor_dlkm takes precedence over nested /lib/modules/6.6.
    // (ii) Falling back to /lib/modules/6.6 honors its modules.dep chain
    //      (mtd.ko -> mtdoops.ko -> pm8941-pwrkey.ko).
    let plan = priority_plan(
        &dirs,
        &["pm8941-pwrkey".to_string(), "msm_drm".to_string()],
        &BTreeSet::new(),
    )
    .unwrap();
    assert_eq!(
        plan,
        vec![
            static_66.join("mtd.ko"),
            static_66.join("mtdoops.ko"),
            static_66.join("pm8941-pwrkey.ko"),
            vendor_dlkm.join("msm_drm.ko"),
        ]
    );

    // (iii) Live-only slice (as used by fastboot_drivers()) must NOT pick up
    //       modules from nested /lib/modules/6.6 when scanning /lib/modules.
    let live_only = &dirs[..3];
    assert!(
        priority_plan(live_only, &["pm8941-pwrkey".to_string()], &BTreeSet::new()).is_err(),
        "live-only scan of /lib/modules must not descend into /lib/modules/6.6"
    );
    assert_eq!(
        priority_plan(live_only, &["msm_drm".to_string()], &BTreeSet::new()).unwrap(),
        vec![vendor_dlkm.join("msm_drm.ko")]
    );
}

#[test]
fn walk_ko_skips_subdir_listed_in_dirs_even_without_metadata_and_keeps_kernel_tree() {
    let temp = tempfile::tempdir().unwrap();
    let lib_modules = temp.path().join("lib/modules");
    let kernel_drivers = lib_modules.join("kernel/drivers/gpu/drm");
    let bare_nested = lib_modules.join("fallback");
    let vendor_dlkm = temp.path().join("vendor_dlkm");
    fs::create_dir_all(&kernel_drivers).unwrap();
    fs::create_dir_all(&bare_nested).unwrap();
    fs::create_dir_all(&vendor_dlkm).unwrap();

    // Parent /lib/modules owns kernel/drivers/gpu/drm/msm_drm.ko via its modules.dep.
    fs::write(kernel_drivers.join("msm_drm.ko"), []).unwrap();
    fs::write(lib_modules.join("modules.dep"), "kernel/drivers/gpu/drm/msm_drm.ko:\n").unwrap();

    // Nested directory with NO metadata files, listed AFTER vendor_dlkm in `dirs`.
    fs::write(bare_nested.join("touch.ko"), []).unwrap();
    fs::write(vendor_dlkm.join("touch.ko"), []).unwrap();

    let dirs = vec![lib_modules.clone(), vendor_dlkm.clone(), bare_nested.clone()];
    let plan = priority_plan(
        &dirs,
        &["msm_drm".to_string(), "touch".to_string()],
        &BTreeSet::new(),
    )
    .unwrap();
    assert_eq!(
        plan,
        vec![kernel_drivers.join("msm_drm.ko"), vendor_dlkm.join("touch.ko")]
    );

    // Also verify a subdirectory marked only with modules.load is skipped by parent scan.
    let load_only_nested = lib_modules.join("5.10");
    fs::create_dir_all(&load_only_nested).unwrap();
    fs::write(load_only_nested.join("modules.load"), "old_mod.ko\n").unwrap();
    fs::write(load_only_nested.join("old_mod.ko"), []).unwrap();
    assert!(
        priority_plan(std::slice::from_ref(&lib_modules), &["old_mod".to_string()], &BTreeSet::new()).is_err(),
        "subdir with modules.load must not be absorbed into parent dir scan"
    );
}
