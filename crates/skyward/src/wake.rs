#![cfg_attr(not(target_os = "android"), allow(dead_code))]

//! Screen-off Double Tap to Wake (DT2W) gesture state machine, `/dev/xiaomi-touch`
//! & `/proc/touchpanel` kernel interface (Linux 5.10 & 6.6), and unconditional
//! `panel0-backlight` brightness restoration helpers.

use std::collections::BTreeSet;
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

/// OPlus / Marble 6.6 `/proc/touchpanel/double_tap_enable_indep` bitmask:
/// `BIT(1)` = Double Tap to Wake (Single Tap `BIT(16)` is intentionally omitted).
pub const OPLUS_GESTURE_DOUBLE_TAP_BIT: u32 = 1 << 1;

/// Compute `(double_tap_enable_indep, double_tap_enable)` values expected by
/// Marble 6.6 `goodix_ts` (`goodix_game_init` / `gsx_gesture_ist`) for DT2W.
pub const fn oplus_touchpanel_values(double_tap: bool) -> (u32, &'static str) {
    if double_tap {
        (OPLUS_GESTURE_DOUBLE_TAP_BIT, "1")
    } else {
        (0, "0")
    }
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

/// Stateful `evdev` recognizer for Double Tap to Wake (DT2W) while the screen is off.
#[derive(Clone, Debug, Default)]
pub struct TapWakeMachine {
    pub double_tap: bool,
    active: Option<ActiveTap>,
    extra_fingers: BTreeSet<u32>,
    last_tap: Option<(f32, f32, u64)>,
}

impl TapWakeMachine {
    pub fn new(double_tap: bool) -> Self {
        Self {
            double_tap,
            active: None,
            extra_fingers: BTreeSet::new(),
            last_tap: None,
        }
    }

    pub fn set_double_tap(&mut self, double_tap: bool) {
        self.double_tap = double_tap;
        self.reset();
    }

    pub fn reset(&mut self) {
        self.active = None;
        self.extra_fingers.clear();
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
            KEY_GOTO_CODE if self.double_tap => {
                self.reset();
                true
            }
            _ => false,
        }
    }

    /// Feed a screen-off touch contact into the DT2W state machine.
    /// Returns `true` when a valid double-tap wake gesture completes.
    pub fn on_screen_off_touch(&mut self, finger: u32, kind: ScreenOffTouch, at: u64) -> bool {
        if !self.double_tap {
            self.reset();
            return false;
        }
        match kind {
            ScreenOffTouch::Down(x, y) => {
                if let Some(cur) = &mut self.active {
                    if cur.finger != finger {
                        cur.spoiled = true;
                        self.extra_fingers.insert(finger);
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
                    self.extra_fingers.remove(&finger);
                    self.active = Some(ActiveTap {
                        finger,
                        start_x: x,
                        start_y: y,
                        last_x: x,
                        last_y: y,
                        down_at: at,
                        spoiled: !self.extra_fingers.is_empty(),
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
                    self.extra_fingers.remove(&finger);
                    return false;
                };
                if cur.finger != finger {
                    self.extra_fingers.remove(&finger);
                    return false;
                }
                self.active = None;
                let duration = at.saturating_sub(cur.down_at);
                let drift = (cur.last_x - cur.start_x).hypot(cur.last_y - cur.start_y);
                if cur.spoiled || !self.extra_fingers.is_empty() || duration > MAX_TAP_MS || drift > MAX_TAP_SLOP_PX {
                    self.last_tap = None;
                    return false;
                }
                if let Some((px, py, pat)) = self.last_tap.take() {
                    let gap = at.saturating_sub(pat);
                    let dist = (cur.last_x - px).hypot(cur.last_y - py);
                    if gap <= MAX_DOUBLE_GAP_MS && dist <= MAX_DOUBLE_DIST_PX {
                        return true;
                    }
                }
                self.last_tap = Some((cur.last_x, cur.last_y, at));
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
/// ioctls for DT2W (explicitly clearing ST2W) across both Marble 5.10 and 6.6 kernels.
#[cfg(target_os = "android")]
pub fn configure_xiaomi_touch(double_tap: bool) {
    use std::os::fd::AsRawFd;

    let wake_str = if double_tap { "enabled" } else { "disabled" };
    let _ = fs::write("/sys/bus/spi/devices/spi4.0/power/wakeup", wake_str);

    // Order matters on Marble 6.6 Goodix/OPlus touchpanel: write the decimal
    // bitmask to `double_tap_enable_indep` BEFORE arming `double_tap_enable`.
    let (indep_mask, enable_mode) = oplus_touchpanel_values(double_tap);
    let indep_path = Path::new("/proc/touchpanel/double_tap_enable_indep");
    if indep_path.exists() {
        let _ = fs::write(indep_path, indep_mask.to_string());
    }
    let dt_path = Path::new("/proc/touchpanel/double_tap_enable");
    if dt_path.exists() {
        let _ = fs::write(dt_path, enable_mode);
    }
    for (path, on) in [
        ("/proc/touchpanel/single_tap_enable", false),
        ("/sys/class/touch/touch_dev/gesture_single_tap_state", false),
        ("/sys/class/touch/touch_dev/gesture_wakeup", double_tap),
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
        let st = [0i32, 0i32];
        let rc_dt = unsafe { libc::ioctl(fd, (XIAOMI_TOUCH_IOC_V2 as i32) as libc::Ioctl, dt.as_ptr()) };
        let _rc_st = unsafe { libc::ioctl(fd, (XIAOMI_TOUCH_IOC_V2 as i32) as libc::Ioctl, st.as_ptr()) };
        applied_v2 = rc_dt >= 0;
    }

    if !applied_v2 {
        for (mode, on) in [
            (TOUCH_DOUBLETAP_MODE, double_tap),
            (TOUCH_SINGLETAP_GESTURE, false),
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
        "xiaomi-touch wake gestures updated: dt2w={double_tap}, st2w=false, indep={indep_mask}, mode={enable_mode}, k66={is_66}"
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_tap_alone_never_wakes_and_double_tap_rejects_swipes_or_distant_taps() {
        let mut m = TapWakeMachine::new(true);
        assert!(!m.on_screen_off_touch(0, ScreenOffTouch::Down(200.0, 500.0), 100));
        assert!(!m.on_screen_off_touch(0, ScreenOffTouch::Move(280.0, 500.0), 140));
        assert!(!m.on_screen_off_touch(0, ScreenOffTouch::Up, 180));

        assert!(!m.on_screen_off_touch(0, ScreenOffTouch::Down(540.0, 1200.0), 1000));
        assert!(!m.on_screen_off_touch(0, ScreenOffTouch::Move(546.0, 1204.0), 1030));
        assert!(!m.on_screen_off_touch(0, ScreenOffTouch::Up, 1060), "first tap only arms DT2W");
    }

    #[test]
    fn double_tap_requires_two_nearby_taps_within_time_window() {
        let mut m = TapWakeMachine::new(true);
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
    fn duplicate_extra_finger_down_does_not_wedge_subsequent_double_tap() {
        let mut m = TapWakeMachine::new(true);
        assert!(!m.on_screen_off_touch(0, ScreenOffTouch::Down(300.0, 400.0), 100));
        // Duplicate Down on secondary finger 1 followed by a single Up.
        assert!(!m.on_screen_off_touch(1, ScreenOffTouch::Down(500.0, 400.0), 110));
        assert!(!m.on_screen_off_touch(1, ScreenOffTouch::Down(500.0, 400.0), 115));
        assert!(!m.on_screen_off_touch(1, ScreenOffTouch::Up, 120));
        assert!(!m.on_screen_off_touch(0, ScreenOffTouch::Up, 130));

        // Subsequent clean double-tap still wakes.
        assert!(!m.on_screen_off_touch(0, ScreenOffTouch::Down(300.0, 400.0), 500));
        assert!(!m.on_screen_off_touch(0, ScreenOffTouch::Up, 540));
        assert!(!m.on_screen_off_touch(0, ScreenOffTouch::Down(305.0, 402.0), 650));
        assert!(m.on_screen_off_touch(0, ScreenOffTouch::Up, 690));
    }

    #[test]
    fn gesture_keycodes_and_oplus_bitmasks_respect_dt2w_only() {
        assert_eq!(oplus_touchpanel_values(false), (0, "0"));
        assert_eq!(oplus_touchpanel_values(true), (2, "1"));

        let mut off = TapWakeMachine::new(false);
        assert!(off.on_gesture_key(KEY_WAKEUP_CODE, 1));
        assert!(!off.on_gesture_key(KEY_GOTO_CODE, 1));

        let mut dt = TapWakeMachine::new(false);
        dt.set_double_tap(true);
        assert!(!dt.on_gesture_key(KEY_GOTO_CODE, 0));
        assert!(dt.on_gesture_key(KEY_GOTO_CODE, 1));
        assert!(!dt.on_gesture_key(750, 1), "FOD single-tap keycode is ignored");
        let pkt = XiaomiCommonData::set_cur_value(TOUCH_DOUBLETAP_MODE, 1);
        assert_eq!((pkt.mode, pkt.data_len, pkt.data_buf[0]), (14, 1, 1));
        let st_pkt = XiaomiCommonData::set_cur_value(TOUCH_SINGLETAP_GESTURE, 0);
        assert_eq!((st_pkt.mode, st_pkt.data_buf[0], XIAOMI_TOUCH_IOC_V2, XIAOMI_TOUCH_IOC_COMMON, XIAOMI_TOUCH_IOC_RAW), (21, 0, 0x4008_5400, 0xc408_5400, 0x5400));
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
