#![cfg_attr(not(target_os = "android"), allow(dead_code))]

//! Screen-off wake gesture state machine (ST2W / DT2W), `/dev/xiaomi-touch`
//! & `/proc/touchpanel` kernel interface (Linux 5.10 & 6.6), and unconditional
//! `panel0-backlight` brightness restoration helpers.

use std::fs;
use std::io;
use std::path::Path;

/// Maximum touch contact duration (ms) to count as a tap rather than a hold.
pub const MAX_TAP_MS: u64 = 350;
/// Maximum finger drift (pixels) between down and up to count as a tap.
pub const MAX_TAP_SLOP_PX: f32 = 48.0;
/// Maximum interval (ms) between first tap-up and second tap-up for DT2W.
pub const MAX_DOUBLE_GAP_MS: u64 = 450;
/// Maximum distance (pixels) between first tap and second tap for DT2W.
pub const MAX_DOUBLE_DIST_PX: f32 = 120.0;

/// Linux input key codes emitted by Xiaomi / Goodix / OPlus touch gesture firmware.
pub const KEY_WAKEUP_CODE: u16 = 143;
pub const KEY_GOTO_CODE: u16 = 354;
pub const KEY_FOD_SINGLE_TAP_CODE: u16 = 750;

/// OPlus / Marble 6.6 `/proc/touchpanel/double_tap_enable_indep` bitmasks:
/// `BIT(1)` = Double Tap to Wake, `BIT(16)` = Single Tap to Wake.
pub const OPLUS_GESTURE_DOUBLE_TAP_BIT: u32 = 1 << 1;
pub const OPLUS_GESTURE_SINGLE_TAP_BIT: u32 = 1 << 16;

/// Compute `(double_tap_enable_indep, double_tap_enable)` values expected by
/// Marble 6.6 `goodix_ts` (`goodix_game_init` / `gsx_gesture_ist`).
pub const fn oplus_touchpanel_values(single_tap: bool, double_tap: bool) -> (u32, &'static str) {
    let indep = (if double_tap { OPLUS_GESTURE_DOUBLE_TAP_BIT } else { 0 })
        | (if single_tap { OPLUS_GESTURE_SINGLE_TAP_BIT } else { 0 });
    let mode = match (single_tap, double_tap) {
        (true, true) => "3",
        (true, false) | (false, true) => "1",
        (false, false) => "0",
    };
    (indep, mode)
}

/// Xiaomi 5.10 / common `xiaomi_touch` ioctl payload (`sizeof == 1032`).
#[repr(C)]
pub struct XiaomiCommonData {
    pub touch_id: i8,
    pub cmd: u8,
    pub mode: u16,
    pub data_len: u16,
    pub data_buf: [i32; 256],
}

const _: () = assert!(std::mem::size_of::<XiaomiCommonData>() == 1032);

/// `_IOW('T', 0x00, [i32; 2])` used by Marble 6.6 `xiaomi-touch`.
pub const XIAOMI_TOUCH_IOC_V2: u32 = (1u32 << 30) | (8u32 << 16) | ((b'T' as u32) << 8);
/// `_IOWR('T', 0x00, XiaomiCommonData)` used by Xiaomi 5.10 `xiaomi-touch`.
pub const XIAOMI_TOUCH_IOC_COMMON: u32 = (3u32 << 30) | (1032u32 << 16) | ((b'T' as u32) << 8);
/// Raw command number fallback accepted by legacy Xiaomi touch drivers.
pub const XIAOMI_TOUCH_IOC_RAW: u32 = 0x5400;

/// `xiaomi_touch` mode IDs (`SET_CUR_VALUE = 0`).
pub const TOUCH_DOUBLETAP_MODE: u16 = 14;
pub const TOUCH_SINGLETAP_GESTURE: u16 = 21;

impl XiaomiCommonData {
    pub fn set_cur_value(mode: u16, value: i32) -> Self {
        let mut data_buf = [0i32; 256];
        data_buf[0] = value;
        Self {
            touch_id: 0,
            cmd: 0,
            mode,
            data_len: 1,
            data_buf,
        }
    }
}

/// Touch sample routed to [`TapWakeMachine`] while the display is off.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ScreenOffTouch {
    Down(f32, f32),
    Move(f32, f32),
    Up,
}

#[derive(Clone, Copy, Debug)]
struct ActiveTap {
    finger: u32,
    start_x: f32,
    start_y: f32,
    last_x: f32,
    last_y: f32,
    down_at: u64,
    spoiled: bool,
}

/// Stateful `evdev` recognizer for Single Tap to Wake (ST2W) and Double Tap
/// to Wake (DT2W) while the screen is off.
#[derive(Clone, Debug, Default)]
pub struct TapWakeMachine {
    pub single_tap: bool,
    pub double_tap: bool,
    active: Option<ActiveTap>,
    extra_fingers: usize,
    last_tap: Option<(f32, f32, u64)>,
}

impl TapWakeMachine {
    pub fn new(single_tap: bool, double_tap: bool) -> Self {
        Self {
            single_tap,
            double_tap,
            active: None,
            extra_fingers: 0,
            last_tap: None,
        }
    }

    pub fn set_modes(&mut self, single_tap: bool, double_tap: bool) {
        self.single_tap = single_tap;
        self.double_tap = double_tap;
        self.reset();
    }

    pub fn reset(&mut self) {
        self.active = None;
        self.extra_fingers = 0;
        self.last_tap = None;
    }

    /// Handle a key event reported by the touchscreen or power/gesture input
    /// device while the display is off. Returns `true` if the screen should wake.
    pub fn on_gesture_key(&mut self, code: u16, value: i32) -> bool {
        if value != 1 {
            return false;
        }
        match code {
            KEY_WAKEUP_CODE => {
                self.reset();
                true
            }
            KEY_GOTO_CODE | KEY_FOD_SINGLE_TAP_CODE if self.single_tap || self.double_tap => {
                self.reset();
                true
            }
            _ => false,
        }
    }

    /// Feed a screen-off touch contact into the ST2W / DT2W state machine.
    /// Returns `true` when a valid wake gesture completes.
    pub fn on_screen_off_touch(&mut self, finger: u32, kind: ScreenOffTouch, at: u64) -> bool {
        if !self.single_tap && !self.double_tap {
            self.reset();
            return false;
        }
        match kind {
            ScreenOffTouch::Down(x, y) => {
                if let Some(cur) = &mut self.active {
                    if cur.finger != finger {
                        cur.spoiled = true;
                        self.extra_fingers += 1;
                    } else {
                        *cur = ActiveTap {
                            finger,
                            start_x: x,
                            start_y: y,
                            last_x: x,
                            last_y: y,
                            down_at: at,
                            spoiled: false,
                        };
                    }
                } else {
                    self.active = Some(ActiveTap {
                        finger,
                        start_x: x,
                        start_y: y,
                        last_x: x,
                        last_y: y,
                        down_at: at,
                        spoiled: self.extra_fingers > 0,
                    });
                }
                false
            }
            ScreenOffTouch::Move(x, y) => {
                if let Some(cur) = &mut self.active
                    && cur.finger == finger
                {
                    cur.last_x = x;
                    cur.last_y = y;
                    let drift = (x - cur.start_x).hypot(y - cur.start_y);
                    if drift > MAX_TAP_SLOP_PX {
                        cur.spoiled = true;
                    }
                }
                false
            }
            ScreenOffTouch::Up => {
                let Some(cur) = self.active.as_ref().copied() else {
                    self.extra_fingers = self.extra_fingers.saturating_sub(1);
                    return false;
                };
                if cur.finger != finger {
                    self.extra_fingers = self.extra_fingers.saturating_sub(1);
                    return false;
                }
                self.active = None;
                let duration = at.saturating_sub(cur.down_at);
                let drift = (cur.last_x - cur.start_x).hypot(cur.last_y - cur.start_y);
                if cur.spoiled || self.extra_fingers > 0 || duration > MAX_TAP_MS || drift > MAX_TAP_SLOP_PX {
                    self.last_tap = None;
                    return false;
                }
                if self.single_tap {
                    self.last_tap = None;
                    return true;
                }
                if self.double_tap {
                    if let Some((px, py, pat)) = self.last_tap.take() {
                        let gap = at.saturating_sub(pat);
                        let dist = (cur.last_x - px).hypot(cur.last_y - py);
                        if gap <= MAX_DOUBLE_GAP_MS && dist <= MAX_DOUBLE_DIST_PX {
                            return true;
                        }
                    }
                    self.last_tap = Some((cur.last_x, cur.last_y, at));
                }
                false
            }
        }
    }
}

/// Write `panel0-backlight` brightness and optional `bl_power` blanking state.
pub fn write_backlight_sysfs(
    brightness_path: &Path,
    bl_power_path: Option<&Path>,
    raw: u32,
    lit: &mut bool,
    cached: &mut u32,
    force: bool,
) -> io::Result<()> {
    let turning_on = raw > 0 && (force || !*lit);
    if turning_on && let Some(bl_power) = bl_power_path {
        let _ = fs::write(bl_power, "0");
    }
    if force || raw != *cached || turning_on {
        fs::write(brightness_path, raw.to_string())?;
        *cached = raw;
    }
    if raw == 0 && (force || *lit) && let Some(bl_power) = bl_power_path {
        let _ = fs::write(bl_power, "4");
    }
    *lit = raw > 0;
    Ok(())
}

/// Program `/proc/touchpanel`, `/sys/class/touch`, and `/dev/xiaomi-touch`
/// ioctls for ST2W and DT2W across both Marble 5.10 and 6.6 kernels.
#[cfg(target_os = "android")]
pub fn configure_xiaomi_touch(single_tap: bool, double_tap: bool) {
    use std::os::fd::AsRawFd;

    let any = single_tap || double_tap;
    let wake_str = if any { "enabled" } else { "disabled" };
    let _ = fs::write("/sys/bus/spi/devices/spi4.0/power/wakeup", wake_str);

    // Order matters on Marble 6.6 Goodix/OPlus touchpanel: write the decimal
    // bitmask to `double_tap_enable_indep` BEFORE arming `double_tap_enable`
    // ("0"=off, "1"=indep bitmask active, "3"=DT+ST).
    let (indep_mask, enable_mode) = oplus_touchpanel_values(single_tap, double_tap);
    let indep_path = Path::new("/proc/touchpanel/double_tap_enable_indep");
    if indep_path.exists() {
        let _ = fs::write(indep_path, indep_mask.to_string());
    }
    let dt_path = Path::new("/proc/touchpanel/double_tap_enable");
    if dt_path.exists() {
        let _ = fs::write(dt_path, enable_mode);
    }
    for (path, on) in [
        ("/proc/touchpanel/single_tap_enable", single_tap),
        ("/sys/class/touch/touch_dev/gesture_wakeup", any),
    ] {
        let p = Path::new(path);
        if p.exists() {
            let _ = fs::write(p, if on { "1" } else { "0" });
        }
    }

    let dev_path = Path::new("/dev/xiaomi-touch");
    if !dev_path.exists() {
        return;
    }
    let Ok(file) = fs::OpenOptions::new().read(true).write(true).open(dev_path) else {
        return;
    };
    let fd = file.as_raw_fd();
    let is_66 = fs::read_to_string("/proc/sys/kernel/osrelease")
        .map(|s| s.trim().starts_with("6.6."))
        .unwrap_or(false);

    let mut applied_v2 = false;
    if is_66 {
        let dt = [1i32, i32::from(double_tap)];
        let st = [0i32, i32::from(single_tap)];
        let rc_dt = unsafe { libc::ioctl(fd, (XIAOMI_TOUCH_IOC_V2 as i32) as libc::Ioctl, dt.as_ptr()) };
        let rc_st = unsafe { libc::ioctl(fd, (XIAOMI_TOUCH_IOC_V2 as i32) as libc::Ioctl, st.as_ptr()) };
        applied_v2 = rc_dt >= 0 || rc_st >= 0;
    }

    if !applied_v2 {
        for (mode, on) in [
            (TOUCH_DOUBLETAP_MODE, double_tap),
            (TOUCH_SINGLETAP_GESTURE, single_tap),
        ] {
            let mut pkt = XiaomiCommonData::set_cur_value(mode, i32::from(on));
            let rc = unsafe {
                libc::ioctl(
                    fd,
                    (XIAOMI_TOUCH_IOC_COMMON as i32) as libc::Ioctl,
                    &mut pkt as *mut XiaomiCommonData,
                )
            };
            if rc < 0 {
                let _ = unsafe {
                    libc::ioctl(
                        fd,
                        (XIAOMI_TOUCH_IOC_RAW as i32) as libc::Ioctl,
                        &mut pkt as *mut XiaomiCommonData,
                    )
                };
            }
        }
    }
    let _ = skyward_sys::kmsg(&format!(
        "xiaomi-touch wake gestures updated: st2w={single_tap}, dt2w={double_tap}, indep={indep_mask}, mode={enable_mode}, k66={is_66}"
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_tap_wakes_on_clean_tap_and_rejects_swipes_or_holds() {
        let mut m = TapWakeMachine::new(true, false);
        assert!(!m.on_screen_off_touch(0, ScreenOffTouch::Down(200.0, 500.0), 100));
        assert!(!m.on_screen_off_touch(0, ScreenOffTouch::Move(280.0, 500.0), 140));
        assert!(!m.on_screen_off_touch(0, ScreenOffTouch::Up, 180));

        assert!(!m.on_screen_off_touch(0, ScreenOffTouch::Down(300.0, 600.0), 500));
        assert!(!m.on_screen_off_touch(0, ScreenOffTouch::Up, 900));

        assert!(!m.on_screen_off_touch(0, ScreenOffTouch::Down(540.0, 1200.0), 1000));
        assert!(!m.on_screen_off_touch(0, ScreenOffTouch::Move(546.0, 1204.0), 1030));
        assert!(m.on_screen_off_touch(0, ScreenOffTouch::Up, 1060));
    }

    #[test]
    fn double_tap_requires_two_nearby_taps_within_time_window() {
        let mut m = TapWakeMachine::new(false, true);
        assert!(!m.on_screen_off_touch(0, ScreenOffTouch::Down(500.0, 1000.0), 100));
        assert!(!m.on_screen_off_touch(0, ScreenOffTouch::Up, 160));

        assert!(!m.on_screen_off_touch(0, ScreenOffTouch::Down(700.0, 1000.0), 300));
        assert!(!m.on_screen_off_touch(0, ScreenOffTouch::Up, 350));

        assert!(!m.on_screen_off_touch(0, ScreenOffTouch::Down(705.0, 1005.0), 900));
        assert!(!m.on_screen_off_touch(0, ScreenOffTouch::Up, 950));

        assert!(!m.on_screen_off_touch(0, ScreenOffTouch::Down(712.0, 1010.0), 1150));
        assert!(m.on_screen_off_touch(0, ScreenOffTouch::Up, 1200));
    }

    #[test]
    fn gesture_keycodes_and_oplus_bitmasks_respect_enabled_modes() {
        assert_eq!(oplus_touchpanel_values(false, false), (0, "0"));
        assert_eq!(oplus_touchpanel_values(false, true), (2, "1"));
        assert_eq!(oplus_touchpanel_values(true, false), (65536, "1"));
        assert_eq!(oplus_touchpanel_values(true, true), (65538, "3"));

        let mut off = TapWakeMachine::new(false, false);
        assert!(off.on_gesture_key(KEY_WAKEUP_CODE, 1));
        assert!(!off.on_gesture_key(KEY_GOTO_CODE, 1));

        let mut st = TapWakeMachine::new(true, false);
        assert!(st.on_gesture_key(KEY_GOTO_CODE, 1));

        let mut dt = TapWakeMachine::new(false, false);
        dt.set_modes(false, true);
        assert!(!dt.on_gesture_key(KEY_GOTO_CODE, 0));
        assert!(dt.on_gesture_key(KEY_GOTO_CODE, 1));
        let pkt = XiaomiCommonData::set_cur_value(TOUCH_DOUBLETAP_MODE, 1);
        assert_eq!((pkt.mode, pkt.data_len, pkt.data_buf[0]), (14, 1, 1));
        let st_pkt = XiaomiCommonData::set_cur_value(TOUCH_SINGLETAP_GESTURE, 1);
        assert_eq!((st_pkt.mode, XIAOMI_TOUCH_IOC_V2, XIAOMI_TOUCH_IOC_COMMON, XIAOMI_TOUCH_IOC_RAW), (21, 0x4008_5400, 0xc408_5400, 0x5400));
    }

    #[test]
    fn backlight_wake_restore_unconditionally_rewrites_brightness_and_bl_power() {
        let dir = std::env::temp_dir().join(format!("skyward-bl-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let br = dir.join("brightness");
        let bp = dir.join("bl_power");
        fs::write(&br, "1024").unwrap();
        fs::write(&bp, "0").unwrap();

        let (mut lit, mut cached) = (true, 1024u32);
        write_backlight_sysfs(&br, Some(&bp), 0, &mut lit, &mut cached, false).unwrap();
        assert!(!lit && cached == 0);
        assert_eq!(fs::read_to_string(&br).unwrap(), "0");
        assert_eq!(fs::read_to_string(&bp).unwrap(), "4");

        cached = 1024;
        write_backlight_sysfs(&br, Some(&bp), 1024, &mut lit, &mut cached, true).unwrap();
        assert!(lit && cached == 1024);
        assert_eq!(fs::read_to_string(&br).unwrap(), "1024");
        assert_eq!(fs::read_to_string(&bp).unwrap(), "0");

        fs::remove_dir_all(&dir).unwrap();
    }
}
