//! CPU cluster frequency governors, UFS devfreq & runtime PM tuning, and
//! block queue read-ahead / request depth configuration for recovery work.

use anyhow::{Context, Result};
use std::fs;
use std::path::Path;

/// Where the kernel keeps the CPUs' frequency policies, one per cluster.
const CPUFREQ: &str = "/sys/devices/system/cpu/cpufreq";

/// The governors that set a cluster's frequency by its load, the one to
/// take first: Qualcomm's, which the phones' own boot scripts set, then the
/// kernel's own.
const GOVERNORS: [&str; 2] = ["walt", "schedutil"];

/// Qualcomm's CPU idle driver keeps idle cores from powering down until it
/// is told to let them, as the phones' own boot scripts tell it.
const SLEEP_DISABLED: &str = "/sys/devices/system/cpu/qcom_lpm/parameters/sleep_disabled";

/// Block queue read-ahead (in KiB) and request queue depth tuned for high
/// sequential throughput on UFS LUNs (`sda`–`sdf`) and `dm-*` devices.
pub const READ_AHEAD_KB: &str = "2048";
pub const NR_REQUESTS: &str = "256";

/// Have each cluster's frequency follow its load, and let idle cores power
/// down where Qualcomm's idle driver keeps them up: what was done, for the
/// log.
pub fn run_as_system() -> Result<Vec<String>> {
    let mut policies: Vec<_> = fs::read_dir(CPUFREQ)
        .with_context(|| format!("list {CPUFREQ}"))?
        .map(|e| e.map(|e| e.path()))
        .collect::<std::io::Result<_>>()
        .with_context(|| format!("list {CPUFREQ}"))?;
    policies.retain(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("policy")));
    policies.sort();
    let mut done = Vec::new();
    for policy in &policies {
        let name = policy.file_name().expect("a policy has a name").to_string_lossy().into_owned();
        let available = fs::read_to_string(policy.join("scaling_available_governors")).with_context(|| format!("read {name}'s governors"))?;
        match governor(&available) {
            Some(g) => {
                fs::write(policy.join("scaling_governor"), g).with_context(|| format!("set {name}'s governor to {g}"))?;
                done.push(format!("{name} {g}"));
            }
            None => done.push(format!("{name} offers none of {GOVERNORS:?}, only {}", available.trim())),
        }
    }
    if Path::new(SLEEP_DISABLED).exists() {
        fs::write(SLEEP_DISABLED, "N").with_context(|| format!("write {SLEEP_DISABLED}"))?;
        done.push("idle cores power down".into());
    }
    Ok(done)
}

/// Switch CPU clusters (`policy0`, `policy4`, `policy7`, and any other active
/// cpufreq policies) and UFS `ufshc` devfreq governors to `performance`,
/// disable UFS runtime PM (`power/control = on`, `clkgate_enable = 0`,
/// `hibern8_on_idle_enable = 0`), and set `sda`–`sdf` / `dm-*` block queue
/// `read_ahead_kb = 2048` and `nr_requests = 256`.
pub fn boost_performance() -> Result<Vec<String>> {
    boost_performance_in(Path::new("/sys"))
}

/// Testable implementation of [`boost_performance`] operating under `sys`.
pub fn boost_performance_in(sys: &Path) -> Result<Vec<String>> {
    let mut done = Vec::new();

    let cpufreq = sys.join("devices/system/cpu/cpufreq");
    if cpufreq.is_dir() {
        let mut policies: Vec<_> = fs::read_dir(&cpufreq)
            .with_context(|| format!("list {}", cpufreq.display()))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("policy")))
            .collect();
        policies.sort();
        for policy in &policies {
            let name = policy.file_name().expect("a policy has a name").to_string_lossy().into_owned();
            let target = policy.join("scaling_governor");
            let offers_perf = fs::read_to_string(policy.join("scaling_available_governors"))
                .map(|avail| avail.split_whitespace().any(|g| g == "performance"))
                .unwrap_or(true);
            if offers_perf && target.exists() && fs::write(&target, "performance").is_ok() {
                done.push(format!("{name}=performance"));
            }
        }
    } else {
        for name in ["policy0", "policy4", "policy7"] {
            let target = cpufreq.join(name).join("scaling_governor");
            if target.exists() && fs::write(&target, "performance").is_ok() {
                done.push(format!("{name}=performance"));
            }
        }
    }

    let sleep_disabled = sys.join("devices/system/cpu/qcom_lpm/parameters/sleep_disabled");
    if sleep_disabled.exists() && fs::write(&sleep_disabled, "Y").is_ok() {
        done.push("qcom_lpm.sleep_disabled=Y".into());
    }

    // UFS devfreq -> performance & disable UFS runtime PM / clock gating.
    let devfreq = sys.join("class/devfreq");
    if let Ok(entries) = fs::read_dir(&devfreq) {
        let mut nodes: Vec<_> = entries.filter_map(|e| e.ok()).collect();
        nodes.sort_by_key(|e| e.file_name());
        for entry in nodes {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.contains("ufshc") {
                continue;
            }
            let path = entry.path();
            let gov = path.join("governor");
            if gov.exists() && fs::write(&gov, "performance").is_ok() {
                done.push(format!("devfreq:{name}=performance"));
            }
            for base in [path.join("device"), sys.join("devices/platform/soc").join(&name), sys.join("bus/platform/drivers/ufshcd-qcom").join(&name)] {
                let _ = fs::write(base.join("clkgate_enable"), "0");
                let _ = fs::write(base.join("hibern8_on_idle_enable"), "0");
                let pm = base.join("power/control");
                if pm.exists() && fs::write(&pm, "on").is_ok() && !done.iter().any(|d| d == &format!("ufs_pm:{name}=on")) {
                    done.push(format!("ufs_pm:{name}=on"));
                }
            }
        }
    }
    let soc = sys.join("devices/platform/soc");
    if let Ok(entries) = fs::read_dir(&soc) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.contains("ufshc") {
                continue;
            }
            let base = entry.path();
            let _ = fs::write(base.join("clkgate_enable"), "0");
            let _ = fs::write(base.join("hibern8_on_idle_enable"), "0");
            let pm = base.join("power/control");
            if pm.exists() && fs::write(&pm, "on").is_ok() && !done.iter().any(|d| d == &format!("ufs_pm:{name}=on")) {
                done.push(format!("ufs_pm:{name}=on"));
            }
        }
    }

    // Block queue tuning for UFS LUNs sda-sdf and device-mapper dm-*.
    let block = sys.join("block");
    if let Ok(entries) = fs::read_dir(&block) {
        let mut devs: Vec<_> = entries
            .filter_map(|e| e.ok())
            .filter(|e| {
                let n = e.file_name();
                let s = n.to_string_lossy();
                matches!(s.as_ref(), "sda" | "sdb" | "sdc" | "sdd" | "sde" | "sdf") || s.starts_with("dm-")
            })
            .collect();
        devs.sort_by_key(|e| e.file_name());
        let mut tuned = 0usize;
        for entry in devs {
            let q = entry.path().join("queue");
            let ra = fs::write(q.join("read_ahead_kb"), READ_AHEAD_KB).is_ok();
            let nr = fs::write(q.join("nr_requests"), NR_REQUESTS).is_ok();
            if ra || nr {
                tuned += 1;
            }
        }
        if tuned > 0 {
            done.push(format!("block_queues={tuned}(ra={READ_AHEAD_KB}KB,nr={NR_REQUESTS})"));
        }
    }

    Ok(done)
}

/// The governor to run a cluster with, of the ones `available` lists.
fn governor(available: &str) -> Option<&'static str> {
    GOVERNORS.into_iter().find(|g| available.split_whitespace().any(|a| a == *g))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cluster_runs_qualcomm_s_governor_where_it_has_it_and_the_kernel_s_otherwise() {
        assert_eq!(governor("walt conservative powersave performance schedutil \n"), Some("walt"));
        assert_eq!(governor("conservative ondemand userspace powersave performance schedutil"), Some("schedutil"));
        assert_eq!(governor("performance"), None);
        assert_eq!(governor("walty schedutilx"), None, "a name is matched whole");
    }

    #[test]
    fn boost_performance_sets_cpu_ufs_and_block_queues() {
        let sys = std::env::temp_dir().join(format!("skyward-cpu-boost-{}", std::process::id()));
        let _ = fs::remove_dir_all(&sys);

        for policy in ["policy0", "policy4", "policy7"] {
            let dir = sys.join("devices/system/cpu/cpufreq").join(policy);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("scaling_available_governors"), "walt schedutil performance\n").unwrap();
            fs::write(dir.join("scaling_governor"), "walt").unwrap();
        }
        let lpm = sys.join("devices/system/cpu/qcom_lpm/parameters");
        fs::create_dir_all(&lpm).unwrap();
        fs::write(lpm.join("sleep_disabled"), "N").unwrap();

        let ufshc_devfreq = sys.join("class/devfreq/1d84000.ufshc");
        fs::create_dir_all(&ufshc_devfreq).unwrap();
        fs::write(ufshc_devfreq.join("governor"), "simple_ondemand").unwrap();

        let ufshc_soc = sys.join("devices/platform/soc/1d84000.ufshc/power");
        fs::create_dir_all(&ufshc_soc).unwrap();
        fs::write(ufshc_soc.join("control"), "auto").unwrap();
        fs::write(sys.join("devices/platform/soc/1d84000.ufshc/clkgate_enable"), "1").unwrap();
        fs::write(sys.join("devices/platform/soc/1d84000.ufshc/hibern8_on_idle_enable"), "1").unwrap();

        for dev in ["sda", "sdb", "sdc", "sdd", "sde", "sdf", "sdg", "dm-0", "dm-3"] {
            let q = sys.join("block").join(dev).join("queue");
            fs::create_dir_all(&q).unwrap();
            fs::write(q.join("read_ahead_kb"), "128").unwrap();
            fs::write(q.join("nr_requests"), "64").unwrap();
        }

        let summary = boost_performance_in(&sys).unwrap();
        assert!(summary.iter().any(|s| s == "policy0=performance"));
        assert!(summary.iter().any(|s| s == "policy4=performance"));
        assert!(summary.iter().any(|s| s == "policy7=performance"));
        assert!(summary.iter().any(|s| s == "devfreq:1d84000.ufshc=performance"));
        assert!(summary.iter().any(|s| s == "ufs_pm:1d84000.ufshc=on"));

        for policy in ["policy0", "policy4", "policy7"] {
            assert_eq!(fs::read_to_string(sys.join("devices/system/cpu/cpufreq").join(policy).join("scaling_governor")).unwrap(), "performance");
        }
        assert_eq!(fs::read_to_string(lpm.join("sleep_disabled")).unwrap(), "Y");
        assert_eq!(fs::read_to_string(ufshc_devfreq.join("governor")).unwrap(), "performance");
        assert_eq!(fs::read_to_string(ufshc_soc.join("control")).unwrap(), "on");
        assert_eq!(fs::read_to_string(sys.join("devices/platform/soc/1d84000.ufshc/clkgate_enable")).unwrap(), "0");

        for dev in ["sda", "sdb", "sdc", "sdd", "sde", "sdf", "dm-0", "dm-3"] {
            let q = sys.join("block").join(dev).join("queue");
            assert_eq!(fs::read_to_string(q.join("read_ahead_kb")).unwrap(), "2048", "{dev}");
            assert_eq!(fs::read_to_string(q.join("nr_requests")).unwrap(), "256", "{dev}");
        }
        assert_eq!(fs::read_to_string(sys.join("block/sdg/queue/read_ahead_kb")).unwrap(), "128");

        fs::remove_dir_all(&sys).unwrap();
    }
}
