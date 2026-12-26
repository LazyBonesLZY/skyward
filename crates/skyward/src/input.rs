use crate::wake::{self, ScreenOffTouch, TapWakeMachine};
use anyhow::{anyhow, Context, Result};
use evdev::raw_stream::RawDevice;
use evdev::{AbsoluteAxisCode, EventSummary, InputEvent, KeyCode, PropType, SynchronizationCode};
use skyward_config::Write;
use skyward_sys::sleep::Wakeful;
use skyward_ui::app::{Key, Touch};
use skyward_ui::slots::Slots;
use std::collections::HashSet;
use std::ffi::CString;
use std::fs;
use std::io::{self, ErrorKind};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};

pub enum Event {
    Wake,
    /// A touch and when the panel reported it, on [`monotonic_ms`]'s clock.
    Touch(Touch, u64),
    /// A button going down, or coming back up.
    Key(Key, bool),
}

/// Milliseconds on the monotonic clock, which the touch panel stamps its
/// events with.
pub fn monotonic_ms() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    assert_eq!(rc, 0, "read the monotonic clock");
    ts.tv_sec as u64 * 1000 + ts.tv_nsec as u64 / 1_000_000
}

fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

const KEYS: [KeyCode; 6] = [
    KeyCode::KEY_WAKEUP,
    KeyCode(wake::KEY_GOTO_CODE),
    KeyCode::KEY_POWER,
    KeyCode::KEY_VOLUMEUP,
    KeyCode::KEY_VOLUMEDOWN,
    KeyCode::KEY_BACK,
];

fn key_of(code: KeyCode) -> Option<Key> {
    match code {
        KeyCode::KEY_POWER => Some(Key::Power),
        KeyCode::KEY_VOLUMEUP => Some(Key::VolumeUp),
        KeyCode::KEY_VOLUMEDOWN => Some(Key::VolumeDown),
        KeyCode::KEY_BACK => Some(Key::Back),
        _ => None,
    }
}

/// A device read failed because it was unplugged.
fn gone(e: &io::Error) -> bool {
    e.raw_os_error() == Some(libc::ENODEV)
}

/// Each slot's value of a multitouch axis.
fn slot_values(dev: &RawDevice, axis: AbsoluteAxisCode, slots: usize) -> io::Result<Vec<i32>> {
    let mut buf = vec![0i32; 1 + slots];
    buf[0] = i32::from(axis.0);
    // _IOC(_IOC_READ, 'E', 0x0a, size)
    let request = (2u32 << 30) | (((buf.len() * 4) as u32) << 16) | (u32::from(b'E') << 8) | 0x0a;
    if unsafe { libc::ioctl(dev.as_raw_fd(), request as _, buf.as_mut_ptr()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(buf.split_off(1))
}

/// The direct-touch panel: every finger it follows, each in a slot of its
/// own (multitouch protocol B).
struct Panel {
    dev: RawDevice,
    path: PathBuf,
    x_range: (i32, i32),
    y_range: (i32, i32),
    slots: Slots,
    /// Whether the most recently selected `ABS_MT_SLOT` is within range.
    slot_valid: bool,
    /// The kernel dropped events that were not read in time; what arrives
    /// up to the next report is incomplete.
    dropped: bool,
}

impl Panel {
    fn new(path: PathBuf, dev: RawDevice) -> Result<Self> {
        let mut x_range = None;
        let mut y_range = None;
        let mut slots = 1;
        for (axis, info) in dev.get_absinfo().context("read touch axis ranges")? {
            match axis {
                AbsoluteAxisCode::ABS_MT_POSITION_X => x_range = Some((info.minimum(), info.maximum())),
                AbsoluteAxisCode::ABS_MT_POSITION_Y => y_range = Some((info.minimum(), info.maximum())),
                AbsoluteAxisCode::ABS_MT_SLOT => slots = info.maximum().clamp(0, 63) as usize + 1,
                _ => {}
            }
        }
        let x_range = x_range.ok_or_else(|| anyhow!("touch panel reports no X range"))?;
        let y_range = y_range.ok_or_else(|| anyhow!("touch panel reports no Y range"))?;
        // EVIOCSCLOCKID: _IOW('E', 0xa0, int)
        let request = (1u32 << 30) | (4u32 << 16) | (u32::from(b'E') << 8) | 0xa0;
        let clock: libc::c_int = libc::CLOCK_MONOTONIC;
        if unsafe { libc::ioctl(dev.as_raw_fd(), request as _, &clock) } < 0 {
            return Err(io::Error::last_os_error()).context("stamp touch events with the monotonic clock");
        }
        set_nonblocking(dev.as_raw_fd()).context("make touch non-blocking")?;
        let mut panel = Panel { dev, path, x_range, y_range, slots: Slots::new(slots), slot_valid: true, dropped: false };
        panel.resync().context("read the touch state")?;
        eprintln!("touch {:?}: x {:?} y {:?}, {slots} slots, slot 0 at {:?}", panel.dev.name().unwrap_or("?"), x_range, y_range, panel.slots.at(0));
        Ok(panel)
    }

    /// Read the current slot and every slot's finger back from the panel.
    fn resync(&mut self) -> io::Result<()> {
        let count = self.slots.count();
        let raw_current = self.dev.get_abs_state()?[usize::from(AbsoluteAxisCode::ABS_MT_SLOT.0)].value;
        let current = usize::try_from(raw_current).ok().filter(|&s| s < count).unwrap_or(0);
        let contacts = slot_values(&self.dev, AbsoluteAxisCode::ABS_MT_TRACKING_ID, count)?;
        let xs = slot_values(&self.dev, AbsoluteAxisCode::ABS_MT_POSITION_X, count)?;
        let ys = slot_values(&self.dev, AbsoluteAxisCode::ABS_MT_POSITION_Y, count)?;
        self.slots.restore(current, &contacts, &xs, &ys);
        self.slot_valid = true;
        Ok(())
    }

    fn read(&mut self, w: f32, h: f32, display_on: bool, wake_machine: &mut TapWakeMachine, out: &mut Vec<Event>) -> io::Result<()> {
        let events: Vec<InputEvent> = match self.dev.fetch_events() {
            Ok(events) => events.collect(),
            Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(()),
            Err(e) => return Err(e),
        };
        for e in events {
            match e.destructure() {
                // Never drop touchscreen gesture wake keys (`KEY_GOTO`, `KEY_WAKEUP`)
                // on SYN_DROPPED, but require DT2W to be enabled so disabling
                // DT2W suppresses touch-driver wake keys too.
                EventSummary::Key(_, code, value) if !display_on && wake_machine.double_tap && wake_machine.on_gesture_key(code.0, value) => out.push(Event::Wake),
                EventSummary::Key(_, code, value @ (0 | 1)) if key_of(code).is_some() => {
                    if let Some(k) = key_of(code) {
                        out.push(Event::Key(k, value == 1));
                    }
                }
                EventSummary::Synchronization(_, SynchronizationCode::SYN_DROPPED, _) => self.dropped = true,
                EventSummary::Synchronization(_, SynchronizationCode::SYN_REPORT, _) => {
                    if std::mem::take(&mut self.dropped) {
                        self.resync()?;
                    }
                    let time = e.as_ref().time;
                    let at = time.tv_sec as u64 * 1000 + time.tv_usec as u64 / 1000;
                    let span = |r: (i32, i32)| (r.1 - r.0).max(1) as f32;
                    let (x_range, y_range) = (self.x_range, self.y_range);
                    let place = |x: i32, y: i32| ((x - x_range.0) as f32 / span(x_range) * w, (y - y_range.0) as f32 / span(y_range) * h);
                    for touch in self.slots.report(place) {
                        if display_on {
                            out.push(Event::Touch(touch, at));
                        } else {
                            let (finger, sample) = match touch {
                                Touch::Down(f, x, y) => (f, ScreenOffTouch::Down(x, y)),
                                Touch::Move(f, x, y) => (f, ScreenOffTouch::Move(x, y)),
                                Touch::Up(f) => (f, ScreenOffTouch::Up),
                            };
                            if wake_machine.on_screen_off_touch(finger, sample, at) {
                                out.push(Event::Wake);
                            }
                        }
                    }
                }
                _ if self.dropped => {}
                EventSummary::AbsoluteAxis(_, AbsoluteAxisCode::ABS_MT_SLOT, v) => {
                    if let Ok(slot) = usize::try_from(v)
                        && slot < self.slots.count()
                    {
                        self.slots.select(slot);
                        self.slot_valid = true;
                    } else {
                        self.slot_valid = false;
                    }
                }
                _ if !self.slot_valid => {}
                EventSummary::AbsoluteAxis(_, AbsoluteAxisCode::ABS_MT_TRACKING_ID, v) => self.slots.contact(v),
                EventSummary::AbsoluteAxis(_, AbsoluteAxisCode::ABS_MT_POSITION_X, v) => self.slots.x(v),
                EventSummary::AbsoluteAxis(_, AbsoluteAxisCode::ABS_MT_POSITION_Y, v) => self.slots.y(v),
                _ => {}
            }
        }
        Ok(())
    }
}

/// The touchscreen and the hardware buttons.
pub struct Inputs {
    watch: OwnedFd,
    wakeful: Wakeful,
    panel: Option<Panel>,
    buttons: Vec<(PathBuf, RawDevice)>,
    seen: HashSet<PathBuf>,
    touch_writes: Vec<Write>,
    wake_machine: TapWakeMachine,
    w: f32,
    h: f32,
}

impl Inputs {
    pub fn open(w: u32, h: u32, touch_writes: Vec<Write>) -> Result<Self> {
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error()).context("create inotify instance");
        }
        let watch = unsafe { OwnedFd::from_raw_fd(fd) };
        let at = Path::new("/dev/input");
        if !at.is_dir() {
            std::fs::create_dir_all(at).with_context(|| format!("make {}", at.display()))?;
        }
        let dir = CString::new("/dev/input")?;
        if unsafe { libc::inotify_add_watch(fd, dir.as_ptr(), libc::IN_CREATE | libc::IN_ATTRIB) } < 0 {
            return Err(io::Error::last_os_error()).context("watch /dev/input");
        }
        let wakeful = Wakeful::new()?;
        wakeful.add(fd)?;
        let mut inputs = Inputs {
            watch,
            wakeful,
            panel: None,
            buttons: Vec::new(),
            seen: HashSet::new(),
            touch_writes,
            wake_machine: TapWakeMachine::new(true),
            w: w as f32,
            h: h as f32,
        };
        inputs.scan()?;
        if inputs.panel.is_none() {
            eprintln!("no touch panel yet; waiting for one to appear under /dev/input");
        }
        Ok(inputs)
    }

    fn scan(&mut self) -> Result<()> {
        for (path, dev) in evdev::raw_stream::enumerate() {
            if !self.seen.insert(path.clone()) {
                continue;
            }
            let direct = dev.properties().contains(PropType::DIRECT);
            let mt = dev
                .supported_absolute_axes()
                .is_some_and(|a| a.contains(AbsoluteAxisCode::ABS_MT_POSITION_X) && a.contains(AbsoluteAxisCode::ABS_MT_POSITION_Y));
            let keys = dev.supported_keys().is_some_and(|k| KEYS.iter().any(|c| k.contains(*c)));
            eprintln!("input {}: {:?} direct={direct} multitouch={mt} keys={keys}", path.display(), dev.name().unwrap_or("?"));
            if direct && mt && self.panel.is_none() {
                match Panel::new(path.clone(), dev) {
                    Ok(panel) => {
                        if let Err(e) = self.wakeful.add(panel.dev.as_raw_fd()) {
                            let _ = skyward_sys::kmsg(&format!("watch touch panel {}: {e:#}", path.display()));
                            continue;
                        }
                        self.panel = Some(panel);
                        for w in &self.touch_writes {
                            match fs::write(&w.path, &w.value) {
                                Ok(()) => {
                                    let _ = skyward_sys::kmsg(&format!("wrote {} to {} for the touchscreen", w.value, w.path));
                                }
                                Err(e) => {
                                    let _ = skyward_sys::kmsg(&format!("{} was not written to {}: {e}", w.value, w.path));
                                }
                            }
                        }
                        wake::configure_xiaomi_touch(self.wake_machine.double_tap);
                    }
                    Err(e) => {
                        let _ = skyward_sys::kmsg(&format!("skipping touch device {}: {e:#}", path.display()));
                    }
                }
            } else if keys {
                if let Err(e) = set_nonblocking(dev.as_raw_fd()) {
                    let _ = skyward_sys::kmsg(&format!("make buttons {} non-blocking: {e}", path.display()));
                    continue;
                }
                if let Err(e) = self.wakeful.add(dev.as_raw_fd()) {
                    let _ = skyward_sys::kmsg(&format!("watch buttons {}: {e:#}", path.display()));
                    continue;
                }
                self.buttons.push((path, dev));
            }
        }
        Ok(())
    }

    fn changed(&self) -> Result<bool> {
        let mut buf = [0u8; 4096];
        let mut any = false;
        loop {
            let n = unsafe { libc::read(self.watch.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n > 0 {
                any = true;
                continue;
            }
            if n == 0 {
                return Ok(any);
            }
            let err = io::Error::last_os_error();
            match err.kind() {
                ErrorKind::WouldBlock => return Ok(any),
                ErrorKind::Interrupted => continue,
                _ => return Err(err).context("read /dev/input changes"),
            }
        }
    }

    pub fn has_panel(&self) -> bool {
        self.panel.is_some()
    }

    pub fn fd(&self) -> RawFd {
        self.wakeful.fd()
    }

    pub fn set_wake_gestures(&mut self, double_tap: bool) {
        self.wake_machine.set_double_tap(double_tap);
        wake::configure_xiaomi_touch(double_tap);
    }

    #[allow(dead_code)]
    pub fn read(&mut self) -> Result<Vec<Event>> {
        self.read_with_display(true)
    }

    pub fn read_with_display(&mut self, display_on: bool) -> Result<Vec<Event>> {
        if display_on {
            self.wake_machine.reset();
        }
        if self.changed()? {
            self.scan()?;
        }
        let mut out = Vec::new();
        if let Some(panel) = &mut self.panel {
            match panel.read(self.w, self.h, display_on, &mut self.wake_machine, &mut out) {
                Ok(()) => {}
                Err(e) if gone(&e) => {
                    eprintln!("input {}: removed", panel.path.display());
                    let at = monotonic_ms();
                    out.extend(panel.slots.lift_all().into_iter().map(|touch| Event::Touch(touch, at)));
                    self.seen.remove(&panel.path);
                    self.panel = None;
                }
                Err(e) => return Err(e).context("read touch events"),
            }
        }
        let mut removed = Vec::new();
        for (i, (path, b)) in self.buttons.iter_mut().enumerate() {
            match b.fetch_events() {
                Ok(events) => {
                    for e in events {
                        if let EventSummary::Key(_, code, value) = e.destructure()
                            && ((!display_on && self.wake_machine.on_gesture_key(code.0, value))
                                || (code == KeyCode::KEY_WAKEUP && value == 1))
                        {
                            out.push(Event::Wake);
                            continue;
                        }
                        if let EventSummary::Key(_, code, value @ (0 | 1)) = e.destructure()
                            && let Some(k) = key_of(code)
                        {
                            out.push(Event::Key(k, value == 1));
                        }
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) if gone(&e) => {
                    eprintln!("input {}: removed", path.display());
                    removed.push(i);
                }
                Err(e) => return Err(e).context("read button events"),
            }
        }
        for i in removed.into_iter().rev() {
            let (path, _) = self.buttons.remove(i);
            self.seen.remove(&path);
        }
        Ok(out)
    }
}
