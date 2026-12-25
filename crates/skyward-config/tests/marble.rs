use skyward_config::DeviceConfig;

#[test]
fn marble_config_matches_recorded_hardware_and_orders_usb_phy_first() {
    let cfg = DeviceConfig::parse(include_str!("../../../devices/marble.toml")).unwrap();
    assert_eq!(cfg.device.codename, "marble");
    assert_eq!(cfg.device.brand, "Redmi");
    assert_eq!(cfg.device.model, "23049RAD8C");
    assert_eq!(cfg.device.maintainer.as_deref(), Some("LazyBones"));
    assert!(cfg.device.ab);
    assert!(cfg.modules.kernel_release.is_none());
    assert_eq!(cfg.modules.kernel_series.as_deref(), Some("6.6"));
    for release in ["6.6.144-4k-g225ffe72c6f3-dirty", "6.6.144-4k-marble-r1", "6.6.231-next\n"] {
        assert!(cfg.modules.supports_kernel(release));
    }
    for release in ["5.10.0", "6.60.1", "6.6", "6.6.fake"] {
        assert!(!cfg.modules.supports_kernel(release));
    }
    assert_eq!((cfg.display.width, cfg.display.height, cfg.display.density, cfg.display.corner_radius), (1080, 2400, 440, 96));
    assert_eq!(cfg.modules.sources, ["vendor_dlkm", "vendor", "system_dlkm"]);
    let modules = &cfg.modules.load;
    let pos = |name: &str| modules.iter().position(|m| m == name).expect("module is listed");
    assert!(pos("spmi-pmic-arb") < pos("qcom-spmi-pmic"));
    assert!(pos("qcom-spmi-pmic") < pos("pinctrl-spmi-gpio"));
    assert!(pos("qcom-spmi-pmic") < pos("qcom-pon"));
    assert!(pos("qcom-pon") < pos("pm8941-pwrkey"));
    // ADSP PAS remoteproc, interconnect voters, PMIC GLink, UCSI, 5V OTG
    // charger VBUS boost, and Type-C SuperSpeed redriver must load before
    // dwc3-msm so cold-plugged and hot-plugged USB OTG drives enumerate.
    assert!(pos("icc-bcm-voter") < pos("icc-rpmh"));
    assert!(pos("icc-rpmh") < pos("qnoc-qos"));
    assert!(pos("qnoc-qos") < pos("qnoc-waipio"));
    assert!(pos("qnoc-waipio") < pos("qcom_q6v5_pas"));
    assert!(pos("smp2p") < pos("qcom_q6v5_pas"));
    assert!(pos("qcom_q6v5_pas") < pos("qti_pmic_glink"));
    assert!(pos("qti_pmic_glink") < pos("ucsi_qti_glink"));
    assert!(pos("qti_pmic_glink") < pos("qti_battery_charger_main"));
    assert!(pos("ucsi_qti_glink") < pos("dwc3-msm"));
    assert!(pos("qti_battery_charger_main") < pos("dwc3-msm"));
    assert!(pos("redriver") < pos("nb7vpq904m"));
    assert!(pos("nb7vpq904m") < pos("dwc3-msm"));
    // The eUSB2 repeater and PHY have to be up before the controller probes,
    // and the QMP PHY before it as well; Skyward's own dependency ordering
    // does not know these, they are soft dependencies.
    assert!(pos("repeater-i2c-eusb2") < pos("phy-msm-snps-eusb2"));
    assert!(pos("phy-msm-snps-eusb2") < pos("dwc3-msm"));
    assert!(pos("phy-msm-ssusb-qmp") < pos("dwc3-msm"));
    // The panel event notifier chain exists before the touch driver binds,
    // which is what xiaomi_touch retries on when it comes up too early.
    assert!(pos("panel_event_notifier") < pos("xiaomi_touch"));
    assert!(pos("xiaomi_touch") < pos("goodix_ts"));
    assert!(modules.iter().any(|m| m == "msm_drm"));
    assert!(modules.iter().any(|m| m == "goodix_ts"));
    // The touchscreen is on SPI4, and its driver does not list the SPI
    // controller: a bus is not a symbol dependency, so modules.dep never
    // names spi-msm-geni for goodix_ts. Loaded without it, the driver probes
    // nothing and the recovery has no touchscreen.
    assert!(pos("spi-msm-geni") < pos("goodix_ts"), "the SPI controller comes before the touchscreen");
    // The SPI controller's DMA engine (msm_gpi) is not a dependency of
    // spi-msm-geni in modules.dep; it is only pulled in by i2c-msm-geni.
    // Without it every SPI transfer fails with "Failed to get tx DMA ch 0".
    assert!(pos("msm_gpi") < pos("spi-msm-geni"), "the GPI DMA engine comes before the SPI controller");
    // The 6.6 vendor_dlkm this phone runs has goodix_ts.ko, not the stock
    // 5.10 tree's goodix_core.ko/goodix_3626.ko.
    assert!(!modules.iter().any(|m| m == "fts_touch_spi"));
    assert!(!modules.iter().any(|m| m == "goodix_core"));
    assert!(!modules.iter().any(|m| m == "goodix_3626"));

    let run6_load: Vec<&str> = include_str!("../../../profiles/run6/modules.load")
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    assert_eq!(modules, &run6_load, "marble.toml and profiles/run6/modules.load stay aligned");
}

#[test]
fn marble_names_the_stock_build_its_recovery_is_made_on() {
    let cfg = DeviceConfig::parse(include_str!("../../../devices/marble.toml")).unwrap();
    let stock = cfg.stock.as_ref().expect("marble names its stock build");
    assert_eq!(stock.version, "OS3.0.5.0.VMRCNXM");
    // No package address is recorded for this build: the one guessed from the
    // server's naming pattern answers 404, so the configuration names none and
    // the subcommands that download say so instead of fetching a dead address.
    assert!(stock.package.is_none(), "no package address has been confirmed for {}", stock.version);
    // The recovery partition of the stock build, which the packer checks the
    // image it downloads against before building on top of it.
    assert_eq!(stock.recovery, "707cc936e55169fcfc208b4faa92bea27310067b1cfebd6d8965ba2ffe400303");
}

#[test]
fn marble_mounts_the_partitions_its_firmware_and_keys_are_on() {
    let cfg = DeviceConfig::parse(include_str!("../../../devices/marble.toml")).unwrap();
    assert_eq!(cfg.firmware.as_ref().expect("marble names a firmware partition").partition, "modem");
    assert_eq!(cfg.partitions.mounted, ["persist"]);
    assert!(cfg.wlan.is_none(), "marble omits WLAN");
    assert!(cfg.update.is_none(), "marble omits online update");
    let cfg_510 = DeviceConfig::parse(include_str!("../../../profiles/marble-510.toml")).unwrap();
    assert!(cfg_510.wlan.is_none(), "marble 5.10 profile omits WLAN");
    assert!(cfg_510.update.is_none(), "marble 5.10 profile omits online update");
    assert_eq!(
        cfg.haptics.as_ref().expect("marble names its motor").resonance,
        "/sys/class/haptics/lra_frequency_hz"
    );
    // marble names no touch write: its goodix controller reports positions
    // itself, and xiaomi_touch.ko has no enable_touch_raw to write to. A
    // named write that the phone does not have would fail the touchscreen's
    // setup, which is how a recovery that had lit its screen lost touch.
    assert!(cfg.touch.writes.is_empty(), "marble writes nothing to its touchscreen");
}

#[test]
fn existing_configs_without_a_kernel_gate_keep_their_previous_behavior() {
    let cfg = DeviceConfig::parse("[device]\ncodename = 'example'\n").unwrap();
    assert!(cfg.modules.kernel_release.is_none());
    assert!(cfg.modules.supports_kernel("any-release"));
}
