//! The recovery's pages as one machine: what it holds, what touches, keys
//! and the clock do to it, and what it asks of the runtime in return. Each
//! page's own types, methods and tests are in the module named for it.

use crate::canvas::{Canvas, Run};
use crate::charge;
use crate::color::Rgba;
use crate::editor::{self, EditAct, EditKey, EditPart, Editor, Under};
use crate::files::{self, FileType};
use crate::fling::{Fling, Tracker};
use crate::fmt;
use crate::focus::{self, Group, Spot, Stop};
use crate::font::Fonts;
use crate::geom::Rect;
use crate::glow::{self, GlowClock};
use crate::lang::{same, Lang, Text};
use crate::line::Line;
use crate::motion::{self, Spring};
use crate::pages::{self, Band, Ctx};
use crate::sprite::{Blurs, Sprite};
use crate::search;
use crate::settings::Settings;
use crate::term::{self, Term, TermKey};
use crate::texts;
use crate::theme::Theme;
use crate::widgets::{self, Bar, Bolt, Cap, Layer, WlanMark};
use skyward_info::DeviceInfo;
use skyward_install::{Candidate as FlashCandidate, Event, ImageKind, Outcome, Place as FlashPlace, Reflash, Refusal, Stage, Target as FlashTarget};
use skyward_net::download::{Failure, Progress};
use skyward_net::github::{Build, Newest};
use skyward_net::release::{Release, Unanswered};
use skyward_net::saved::{Saved, SavedNetworks, SSID_MAX};
use skyward_net::supplicant::Security;
use skyward_net::wlan::{Joined, Network, Power, Stage as Joining, Traffic, Wlan};
use skyward_systems::{Other, Overview, Who};
use skyward_vab::{BootSlots, Hold, Slot, SnapshotState, Standing};
use std::borrow::Cow;
use std::collections::BTreeSet;

mod act;
mod backup;
mod brightness;
mod decrypt;
mod draw;
mod editing;
mod entry;
mod filesystem;
mod frame;
mod input;
mod install;
mod keys;
mod manager;
mod mount;
mod nav;
mod power;
mod prefs;
mod reboot;
mod relabel;
mod scroll;
mod skyward;
mod state;
mod systems;
mod split;
mod terminal;
#[cfg(test)]
mod testing;
mod typing;
mod update;
mod wipe;
mod wlan;

pub use backup::*;
pub use brightness::*;
pub use decrypt::*;
pub use entry::*;
pub use filesystem::*;
pub use frame::*;
pub use install::*;
pub use manager::*;
pub use mount::*;
pub use prefs::*;
pub use reboot::*;
pub use relabel::*;
pub use skyward::*;
pub use state::*;
pub use systems::*;
pub use terminal::*;
pub use update::*;
pub use wipe::*;
pub use wlan::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Screen {
    Decrypt,
    Home,
    Settings,
    Reboot,
    Wipe,
    FactoryReset,
    FormatData,
    Mount,
    Install,
    Choose(Place),
    Installing,
    About,
    Specs,
    ScreenOff,
    Search,
    Backup,
    Restore,
    RestoreBackup,
    BackupName,
    BackupJob,
    Advanced,
    Files,
    FileInfo,
    Permissions,
    Editor,
    Unsaved,
    Terminal,
    Relabel,
    Filesystems,
    Filesystem,
    PartWork,
    Language,
    TimeZone,
    TimeZones(Region),
    Logs,
    KsuLkm,
    Update,
    SkywardUpdate,
    License,
    FontLicense,
    Slot,
    Systems,
    Fastboot,
    Erase,
    CantStart,
    Unhandled,
    Rename,
    NewFolder,
    NewFile,
    Clash,
    FileJob,
    DeleteEntries,
    Wlan,
    WlanPassword,
    WlanNetwork,
    WlanAdd,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Confirm {
    Reboot,
    Edl,
    Wipe,
    FormatData,
    Flash,
    Backup,
    Restore,
    Slot,
    FactoryReset,
    DeleteEntry,
    DeleteEntries,
    DeleteBackup,
    Install,
    InstallWipe,
    RunScript,
    PatchKsu,
    Merge,
    RetireEmpty,
    Relabel,
    Filesystem,
    SwitchSystem,
    RemoveSystem,
    InstallSystem,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    Open(Screen),
    Skip,
    OpenData,
    Back,
    Theme { dark: bool },
    Toggle(Switch),
    RebootTarget(usize),
    WipeItem(Wipe),
    ResetKeep(Keep),
    Slider(Slider),
    MountToggle(usize),
    Confirm(Confirm),
    Pattern,
    Sideload,
    FlashPartition(usize),
    FlashSlots(Pick),
    RebootTo(Target),
    EnterRecovery,
    Dismiss,
    ScreenOff(usize),
    TimeZone(usize),
    Language(Lang),
    BackupPart(usize),
    ToggleFstabPart(usize),
    SelectAllFstabParts(bool),
    OpenFormatData,
    CloseCustomScreen,
    OpenKsuLkm,
    SelectKsuSlot(bool),
    BackupTo(Place),
    OpenBackup(usize),
    RestorePart(usize),
    NameBackup(BackupField),
    TypeIntoBackup(BackupField),
    StopBackup,
    LogPart(usize),
    LogsTo(usize),
    ExportLogs,
    PickSlot(Slot),
    PickSystem(Who),
    SystemSize(usize),
    Type(Cap),
    TermKey(TermKey),
    Edit(EditPart),
    ClearSearch,
    CloseSearch,
    OpenEntry(usize),
    TerminalHere,
    ChooseEntry(usize),
    OpenAncestor(usize),
    PickEntry(FileOp),
    OpenFolderMenu,
    TickEntries,
    NewFolder,
    NewFile,
    TickEntry(usize),
    TickAll,
    PickTicked(FileOp),
    DeleteTicked,
    Paste,
    Unpick,
    RenameEntry,
    EditEntry,
    InstallEntry,
    SaveText,
    LeaveEditor { save: bool },
    OpenPermissions,
    ModeBit(u32),
    AskDelete,
    Resolve(ClashChoice),
    StopRelabel,
    OpenFilesystem(usize),
    ChooseFs(FsChoice),
    StopJob,
    JoinNetwork(usize),
    NetworkDetails(usize),
    SavedDetails(usize),
    OpenJoined,
    JoinedDetails,
    LeaveNetwork,
    ForgetNetwork,
    Rescan,
    AddNetwork,
    TypeInto(Field),
    Caret,
    ChooseSecurity,
    PickSecurity(Security),
    CloseChoices,
    CheckUpdate,
    Download,
    StopDownload,
    InstallDownloaded,
    CheckSkyward,
    UpdateSkyward,
    StopSkywardUpdate,
    Unavailable(&'static str),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Touch {
    Down(u32, f32, f32),
    Move(u32, f32, f32),
    Up(u32),
}

impl Touch {
    pub fn finger(self) -> u32 {
        match self {
            Touch::Down(finger, ..) | Touch::Move(finger, ..) | Touch::Up(finger) => finger,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Power,
    VolumeUp,
    VolumeDown,
    Back,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shot {
    Album,
    Held,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Effect {
    Reboot(Target),
    Haptic,
    Ticks,
    Screenshot { storage: bool },
    FileTransfer(bool),
    Adb(bool),
    Sideload,
    InstallFile(Place, String),
    InstallPath(String),
    Flash { partition: String, place: FlashPlace, pick: Pick },
    Cancel,
    ReadMounts,
    ReadSlots,
    SetSlot(Slot),
    ReadSystems,
    SwitchSystem(Who),
    RemoveSystem,
    InstallSystem { size: u64 },
    Mount(String),
    Unmount(String),
    ReadDir(String),
    ReadPlace(Place, String),
    OpenData,
    Unlock { user: u32, code: String },
    EnterRecovery,
    FactoryReset { keep: Keep, systems: bool },
    Wipe(Vec<Wipe>),
    MeasureWipe,
    Install,
    Dismiss,
    StartShell(String),
    ShellTo(String),
    TermInput(Vec<u8>),
    Paste { op: FileOp, paths: Vec<String>, into: String, clash: Option<ClashChoice> },
    Rename { path: String, name: String },
    MakeFolder { into: String, name: String },
    MakeFile { into: String, name: String },
    SetMode { path: String, mode: u32 },
    OpenText(String),
    SaveText { path: String, bytes: Vec<u8> },
    Delete(Vec<String>),
    StopJob,
    Relabel,
    StopRelabel,
    ReadFilesystems,
    Filesystem { name: String, action: FsAction },
    ExportLogs { logs: Vec<Log>, storage: bool },
    ReadLogSources,
    Backup { parts: [bool; 5], place: Place, compress: bool, verify: bool, name: Option<String>, note: Option<String> },
    Restore { place: Place, name: String, parts: [bool; 5] },
    FindBackups { storage: bool, usb: bool },
    DeleteBackup { place: Place, name: String },
    NameBackup { place: Place, folder: String, name: Option<String>, note: Option<String> },
    StopBackup,
    ReadUpdate,
    Wlan(bool),
    ScanWlan,
    JoinWlan { ssid: Vec<u8>, name: String, security: Security, password: Secret, hidden: bool },
    LeaveWlan,
    CheckUpdate,
    Download(Release),
    StopDownload,
    CheckSkyward,
    UpdateSkyward(Build),
    StopSkywardUpdate,
    Merge,
    RetireEmpty,
}

enum Drag {
    Idle,
    Press { x: f32, y: f32, action: Option<Action>, edge: Option<bool>, at: u64 },
    Held,
    Scroll { last: f32 },
    Edge { start: f32, from_left: bool, armed: bool, x: f32, cy: f32 },
    Slider(Slider, Rect),
    Confirm { which: Confirm, track: Rect, grab: f32 },
    History { last: f32, carry: f32, pitch: f32 },
    Handle { off: (f32, f32), at: (f32, f32), next: u64 },
    Thumb { grab: f32 },
    Caret { field: widgets::TextBox, x: f32, past: Option<bool>, next: u64 },
    Pattern,
    Waking,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct KeyHold {
    finger: u32,
    action: Action,
    rect: Rect,
    screen: Screen,
    x: f32,
    y: f32,
    edge: Option<bool>,
    stage: KeyStage,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum KeyStage {
    Waiting { repeat: Option<u64> },
    Repeating { next: u64 },
    Modifier { was: bool, chorded: bool },
    Spent,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Focus {
    Unset,
    Off,
    On(Spot),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Pane {
    Sidebar,
    Detail,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Press {
    Volume { down: bool, next: u64 },
    Power { pane: Pane, spot: Spot, at: u64 },
    Slide { which: Confirm, track: Rect, at: u64 },
    Spent,
}

const TOAST_MS: u64 = 2000;
const BLINK_MS: u64 = 500;
const MORPH_PERIOD: f32 = 0.292;
const MORPH_TITLE_GONE: f32 = 0.6;
const MORPH_CANCEL: (f32, f32) = (0.45, 0.95);
const MORPH_CANCEL_BLUR_DP: f32 = 8.0;
const MORPH_BODY_MS: (u64, u64) = (380, 120);
const ROW_PRESS_DELAY_MS: u64 = 90;
const ROW_PRESS_PERIOD: f32 = 0.18;
const QUICK_TAP_MS: u64 = 64;
const OPEN_PERIOD: f32 = 0.37;
const OPEN_SPEED: f32 = 2.94;
const BACK_PERIOD: f32 = 0.393;
const BEHIND_SHIFT: f32 = 0.25;
const BEHIND_DIM: f32 = 0.47;
const SCRIPT_LINES: usize = 500;
const LONG_PRESS_MS: u64 = 400;
const DOUBLE_TAP_MS: u64 = 300;
const DOUBLE_TAP_DP: f32 = 16.0;
const HANDLE_SCROLL_MS: u64 = 60;
const CARET_CREEP_MS: u64 = 60;
const MIN_FLING_DP: f32 = 50.0;
const MAX_FLING_DP: f32 = 8000.0;
const HARD_BOUNCE_DP: f32 = 1667.0;
const TITLE_FADE_DP: f32 = 20.0;
const TITLE_BLUR_DP: f32 = 25.0 / 3.0;
const FOLD_FADE_DP: f32 = 26.0;
const FOLD_SETTLE: f32 = 0.5;
const FOLD_PERIOD: f32 = 0.354;
const BACK_SWIPE_DP: f32 = 56.0;
const CUE_LIFT_DP: f32 = 9.0;
const ABOUT_LOGO_DP: f32 = 160.0;
const ABOUT_LOGO_FADE_DP: f32 = 40.0;
const ABOUT_FIELD_DP: f32 = 389.0;
const FIELD_CELL: usize = 24;
const FIELD_RISE: f32 = 0.3;
const DIM_MS: u64 = 7000;
const DIM_DROP: f32 = 0.04;
const DIM_CEILING: f32 = 0.05;
const MIN_BRIGHTNESS: f32 = 0.02;
pub const START_BRIGHTNESS: f32 = 0.16;
const SLIDER_STEP: f32 = 0.1;
pub const SLIDER_START: f32 = SLIDER_STEP;
const BACKLIGHT_STEP_MS: u64 = 8;
const WAKE_GUARD_MS: u64 = 400;
const REPEAT_DELAY_MS: u64 = 400;
const REPEAT_MS: u64 = 50;
const CHORD_MS: u64 = 150;
const SLID: f32 = 0.9;
const SLIDE_MS: u64 = 700;
const SEEK_PERIOD: f32 = 0.35;
const LIGHT_ALPHA: u8 = 36;
const LIGHT_HELD_ALPHA: u8 = 72;
const NEAR_SCREENS: f32 = 0.5;

const DARKEN: Ease = Ease::Out(365, 3);
const BRIGHTEN: Ease = Ease::Out(520, 2);
const CHARGE_SHOW: Ease = Ease::Out(420, 2);
const CHARGE_HIDE: Ease = Ease::Out(300, 2);
const CHARGE_MS: u64 = 4000;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Ease {
    Spring(f32),
    Linear(u64),
    Out(u64, i32),
}

impl Ease {
    fn progress(self, ms: u64) -> f32 {
        match self {
            Ease::Spring(period) => motion::settle(ms, period),
            Ease::Linear(span) => (ms as f32 / span as f32).min(1.0),
            Ease::Out(span, power) => 1.0 - (1.0 - (ms as f32 / span as f32).min(1.0)).powi(power),
        }
    }
}

struct Charging {
    since: u64,
    shown: Fade,
    dark_after: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Fade {
    on: bool,
    since: u64,
    from: f32,
    show: Ease,
    hide: Ease,
}

impl Fade {
    fn hidden(show: Ease, hide: Ease) -> Fade {
        Fade { on: false, since: 0, from: 0.0, show, hide }
    }

    fn shown(show: Ease, hide: Ease) -> Fade {
        Fade { on: true, since: 0, from: 1.0, show, hide }
    }

    fn level(&self, now: u64) -> f32 {
        let (target, ease) = if self.on { (1.0, self.show) } else { (0.0, self.hide) };
        self.from + (target - self.from) * ease.progress(now.saturating_sub(self.since))
    }

    fn set(&mut self, on: bool, now: u64) {
        if on != self.on {
            self.from = self.level(now);
            self.since = now;
            self.on = on;
        }
    }

    fn jump(&mut self, on: bool) {
        self.on = on;
        self.from = if on { 1.0 } else { 0.0 };
    }

    fn moving(&self, now: u64) -> bool {
        self.level(now) != if self.on { 1.0 } else { 0.0 }
    }
}

fn title_fade(hero: bool) -> Fade {
    if hero {
        Fade::hidden(Ease::Linear(150), Ease::Linear(150))
    } else {
        Fade::hidden(Ease::Spring(0.3), Ease::Spring(0.15))
    }
}

fn bar_fade(hero: bool) -> Fade {
    if hero {
        Fade::hidden(Ease::Linear(150), Ease::Linear(150))
    } else {
        Fade::hidden(Ease::Linear(100), Ease::Linear(100))
    }
}

fn full_brightness() -> Fade {
    Fade::shown(Ease::Linear(150), Ease::Linear(500))
}

fn dim_level(full: f32) -> f32 {
    (full - DIM_DROP).clamp(MIN_BRIGHTNESS, DIM_CEILING).min(full)
}

fn dim_span(after: u64) -> u64 {
    DIM_MS.min(after / 5)
}

fn pinned_top(t: &Theme, p: &Pinned, offset: f32) -> f32 {
    (p.top - offset).max(widgets::bar_bottom(t))
}

fn within(r: Rect, (top, bottom): (f32, f32)) -> bool {
    r.y < bottom && r.y + r.h > top
}

fn draw_faded(out: &mut Canvas, blurs: &mut Blurs, dx: f32, dy: f32, color: Rgba, level: f32, blur: f32) {
    if level > 0.0 {
        blurs.get(blur).draw(out, dx, dy, color, level);
    }
}

struct Morph {
    into: bool,
    spring: Spring,
    start: u64,
    scroll: f32,
    keyboard: Option<(Canvas, i32)>,
    body: Option<(Canvas, i32)>,
    title: Option<Blurs>,
    cancel: Option<(Blurs, Blurs)>,
}

impl Morph {
    fn at(&self, now: u64) -> (f32, bool) {
        let (x, done) = self.spring.at(now);
        (if self.into { 1.0 } else { 0.0 } + x / 1000.0, done)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct RowPress {
    rect: Rect,
    rise: u64,
    fall: Option<u64>,
}

impl RowPress {
    fn level(&self, now: u64) -> f32 {
        if now < self.rise {
            return 0.0;
        }
        let up = |t: u64| motion::settle(t - self.rise, ROW_PRESS_PERIOD);
        match self.fall {
            Some(fall) if now >= fall => up(fall) * (1.0 - motion::settle(now - fall, ROW_PRESS_PERIOD)),
            _ => up(now),
        }
    }

    fn gone(&self, now: u64) -> bool {
        self.fall.is_some_and(|fall| now >= fall && motion::settle(now - fall, ROW_PRESS_PERIOD) == 1.0)
    }

    fn changing(&self, now: u64) -> bool {
        let dark = self.fall.is_none() && now >= self.rise && motion::settle(now - self.rise, ROW_PRESS_PERIOD) == 1.0;
        now >= self.rise && !dark && !self.gone(now)
    }

    fn lift(&mut self, now: u64) {
        if now < self.rise {
            self.rise = now;
            self.fall = Some(now + QUICK_TAP_MS);
        } else {
            self.fall = Some(now);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct View {
    scroll: f32,
    offset: f32,
    bar: f32,
    title: f32,
    light: Option<(Group, Rect, f32, Rgba)>,
    caret: bool,
    row: f32,
    pressing: Option<Action>,
}

struct Turn {
    back: bool,
    left: Canvas,
    spring: Option<Spring>,
}

fn row_wide(t: &Theme, r: Rect) -> bool {
    let m = &t.m;
    (r.x - m.margin).abs() < 0.5 && (r.w - (m.w as f32 - m.margin * 2.0)).abs() < 0.5
}

fn row_part(r: Rect, canvas: &Canvas) -> (u32, u32, u32, u32) {
    let x0 = (r.x.floor().max(0.0) as u32).min(canvas.w);
    let y0 = (r.y.floor().max(0.0) as u32).min(canvas.h);
    let x1 = ((r.x + r.w).ceil().max(0.0) as u32).min(canvas.w);
    let y1 = ((r.y + r.h).ceil().max(0.0) as u32).min(canvas.h);
    (x0, y0, x1.saturating_sub(x0), y1.saturating_sub(y0))
}

fn keyboard_strip(t: &Theme, frame: &Frame) -> (Canvas, i32) {
    let top = (t.m.h as f32 - widgets::keyboard_height(t)).floor() as i32;
    let mut strip = Canvas::new(frame.canvas.w, (frame.canvas.h as i32 - top).max(0) as u32);
    strip.put_rows(&frame.canvas, top, frame.canvas.h as i32, 0);
    (strip, top)
}

type Titles = ((Cow<'static, str>, bool, usize), Blurs, Blurs);

pub struct App {
    pub state: State,
    stack: Vec<(Screen, f32, Focus)>,
    frame: Option<Frame>,
    spots: Option<Vec<Spot>>,
    keys: bool,
    button: Option<(Key, Press)>,
    chord: Option<(Key, u64)>,
    seek: Option<(f32, Spring)>,
    knob: Option<(Confirm, Rect)>,
    adjusting: bool,
    height: f32,
    drawn: Vec<(usize, Canvas)>,
    spare: Vec<Canvas>,
    titles: Option<Titles>,
    search_words: Option<((&'static str, bool), Canvas)>,
    chip: Option<(bool, Canvas, i32, i32)>,
    button_chip: Option<(bool, Canvas, i32, i32)>,
    shell_folder: String,
    text_cell: f32,
    last_tap: Option<(u64, f32, f32, usize, f32)>,
    leaving_saved: bool,
    dither: Option<glow::Dither>,
    toast: Option<(String, u64)>,
    pattern_wipe: Option<u64>,
    drag: Drag,
    field: Option<widgets::TextBox>,
    finger: Option<u32>,
    key_holds: Vec<KeyHold>,
    tracker: Tracker,
    fling: Option<Fling>,
    glide: Option<(Fling, f32, isize)>,
    pull: f32,
    bounce: Option<Spring>,
    cue: Option<(bool, f32, Spring)>,
    title: Fade,
    bar: Fade,
    snap: bool,
    bring: Option<(Action, Option<u64>)>,
    glow: Option<GlowClock>,
    term: Option<Term>,
    display_on: bool,
    active: Option<u64>,
    woke_at: Option<u64>,
    bright: Fade,
    curtain: Fade,
    darkening: Option<f32>,
    charging: Option<Charging>,
    charge_art: Option<charge::Art>,
    charge_canvas: Option<Canvas>,
    blink: Option<(Screen, u64, u64)>,
    edits: u64,
    caret_shown: bool,
    morph: Option<Morph>,
    row_press: Option<RowPress>,
    row_art: Option<(Canvas, Canvas)>,
    shown: Option<View>,
    turn: Option<Turn>,
    layer: Option<(View, Canvas)>,
    stale: Vec<(u32, u32)>,
    cols: u32,
    backdrop: Option<Canvas>,
    split: Option<split::Split>,
    install_follow_output: bool,
    install_scroll_pending: bool,
    corners: f32,
    dirty: bool,
    w: u32,
    h: u32,
    px_per_dp: f32,
}

impl App {

    pub fn show_decrypt(&mut self) {
        if self.screen() != Screen::Decrypt {
            self.open(Screen::Decrypt);
        }
    }

    pub fn take_requests(&mut self) -> Vec<RuntimeRequest> {
        std::mem::take(&mut self.state.pending_requests)
    }
    pub fn new(start: Screen, w: u32, h: u32, px_per_dp: f32) -> Self {
        let split = crate::theme::is_split(w, h, px_per_dp).then(|| split::Split::new(w, h, px_per_dp));
        let stack = if split.is_some() && start == Screen::Home {
            vec![(Screen::Home, 0.0, Focus::Unset), (Screen::About, 0.0, Focus::Unset)]
        } else {
            vec![(start, 0.0, Focus::Unset)]
        };
        let hero = stack.last().expect("stack non-empty").0 == Screen::About;
        #[cfg(not(test))]
        let state = State::default();
        #[cfg(test)]
        let state = State { dark: false, ..State::default() };
        App {
            state,
            stack,
            frame: None,
            spots: None,
            keys: start == Screen::Fastboot,
            button: None,
            chord: None,
            seek: None,
            knob: None,
            adjusting: false,
            height: 0.0,
            drawn: Vec::new(),
            spare: Vec::new(),
            titles: None,
            search_words: None,
            chip: None,
            button_chip: None,
            shell_folder: "/".into(),
            text_cell: 0.0,
            last_tap: None,
            leaving_saved: false,
            dither: None,
            toast: None,
            pattern_wipe: None,
            drag: Drag::Idle,
            field: None,
            finger: None,
            key_holds: Vec::new(),
            tracker: Tracker::default(),
            fling: None,
            glide: None,
            pull: 0.0,
            bounce: None,
            cue: None,
            title: title_fade(hero),
            bar: bar_fade(hero),
            snap: false,
            bring: None,
            glow: None,
            term: None,
            display_on: true,
            active: None,
            woke_at: None,
            bright: full_brightness(),
            curtain: Fade::shown(BRIGHTEN, DARKEN),
            darkening: None,
            charging: None,
            charge_art: None,
            charge_canvas: None,
            blink: None,
            edits: 0,
            caret_shown: false,
            morph: None,
            row_press: None,
            row_art: None,
            shown: None,
            turn: None,
            layer: None,
            stale: Vec::new(),
            cols: 0,
            backdrop: None,
            split,
            install_follow_output: true,
            install_scroll_pending: false,
            corners: 0.0,
            dirty: true,
            w,
            h,
            px_per_dp,
        }
    }

    pub(super) fn split_active(&self) -> bool {
        self.split.is_some() && self.stack[0].0 == Screen::Home
    }

    pub(super) fn pane_w(&self) -> u32 {
        match &self.split {
            Some(sp) if self.stack[0].0 == Screen::Home => sp.detail_w,
            _ => self.w,
        }
    }

    pub(super) fn field_rise(&self) -> usize {
        match &self.split {
            Some(sp) if self.split_active() => (sp.detail_w as f32 * FIELD_RISE).round() as usize,
            _ => 0,
        }
    }

    pub(super) fn min_stack(&self) -> usize {
        if self.split_active() { 2 } else { 1 }
    }

    pub(super) fn can_edge_back(&self) -> bool {
        self.stack.len() > self.min_stack() || (self.split_active() && self.screen() == Screen::Search)
    }

    pub(super) fn reset_split_caches(&mut self) {
        self.dither = None;
        self.backdrop = None;
        self.layer = None;
        self.turn = None;
        self.drawn.clear();
        self.spare.clear();
        self.chip = None;
        self.button_chip = None;
        self.titles = None;
        self.search_words = None;
    }

    pub(super) fn go_home(&mut self) {
        if self.split.is_some() {
            let outgoing = (!self.split_active()).then(|| self.snapshot_turn(true)).flatten();
            let sp = self.split.as_mut().expect("checked above");
            sp.stop_motion();
            sp.invalidate_frame();
            sp.active = Some(Screen::About);
            sp.before_search = None;
            sp.scroll = 0.0;
            sp.key_pane = Pane::Sidebar;
            sp.turn = outgoing;
            sp.snap = true;
            self.stack = vec![(Screen::Home, 0.0, Focus::Unset), (Screen::About, 0.0, Focus::Unset)];
            self.reset_split_caches();
        } else {
            self.stack = vec![(Screen::Home, 0.0, Focus::Unset)];
        }
        self.settle_page();
        self.refresh();
    }

    pub fn set_screen_corners(&mut self, radius: f32) {
        self.corners = radius;
    }

    pub fn theme(&self) -> Theme {
        let w = self.pane_w();
        if self.state.dark {
            Theme::dark(w, self.h, self.px_per_dp)
        } else {
            Theme::light(w, self.h, self.px_per_dp)
        }
    }

    pub fn screen(&self) -> Screen {
        self.top().0
    }

    fn top(&self) -> &(Screen, f32, Focus) {
        self.stack.last().expect("the page stack always holds a page")
    }

    fn top_mut(&mut self) -> &mut (Screen, f32, Focus) {
        self.stack.last_mut().expect("the page stack always holds a page")
    }

    pub fn take_dirty(&mut self) -> bool {
        std::mem::take(&mut self.dirty)
    }

    pub fn deadline(&self, now: u64) -> Option<u64> {
        let sliding = matches!(self.button, Some((_, Press::Slide { .. }))) && self.state.confirm < 1.0;
        let moving = self.display_on
            && (self.fling.is_some()
                || self.glide.is_some()
                || self.bounce.is_some()
                || self.seek.is_some()
                || sliding
                || self.cue.is_some()
                || self.title.moving(now)
                || self.bar.moving(now)
                || self.morph.is_some()
                || self.turn.is_some()
                || self.row_press.is_some_and(|p| p.changing(now) || p.gone(now))
                || self.glowing());
        let lit = self.panel(now).is_some();
        if moving || (lit && (self.curtain.moving(now) || self.charging.is_some())) {
            return Some(0);
        }
        let darkens = self.row_press.map(|p| p.rise).filter(|&rise| rise > now);
        let easing = self.bright.moving(now).then_some(now + BACKLIGHT_STEP_MS);
        let held = match self.drag {
            Drag::Press { action: Some(Action::OpenEntry(_)), at, .. } => Some(at + LONG_PRESS_MS),
            Drag::Press { action: None, at, .. } if self.screen() == Screen::Editor => Some(at + LONG_PRESS_MS),
            Drag::Handle { at, off, next } if self.handle_past(off, at).is_some() => Some(next),
            Drag::Caret { past: Some(_), next, .. } => Some(next),
            _ => None,
        };
        let repeat = match self.button {
            Some((_, Press::Volume { next, .. })) => Some(next),
            Some((_, Press::Power { spot: Spot { stop: Stop::Hit(Action::OpenEntry(_)), .. }, at, .. })) => Some(at + LONG_PRESS_MS),
            _ => None,
        };
        let blink = self.blink_at(now).filter(|_| self.display_on).map(|(_, next)| next);
        let chord = self.chord.map(|(_, at)| at + CHORD_MS);
        let sidebar = self.split.as_ref().filter(|_| self.split_active()).and_then(|sp| sp.has_deadline(now));
        [
            self.toast.as_ref().map(|t| t.1),
            easing,
            self.idle_due(),
            held,
            repeat,
            self.key_repeat_due(),
            blink,
            darkens,
            chord,
            sidebar,
            self.lock_deadline(),
        ]
        .into_iter()
            .flatten()
            .min()
    }

    fn blink_at(&self, now: u64) -> Option<(bool, u64)> {
        let (_, _, since) = self.blink?;
        let n = now.saturating_sub(since) / BLINK_MS;
        Some((n.is_multiple_of(2), since + (n + 1) * BLINK_MS))
    }

    fn idle_due(&self) -> Option<u64> {
        let (active, after) = (self.active?, SCREEN_OFF[self.state.screen_off]?);
        if !self.display_on {
            return None;
        }
        Some(if self.bright.on { active + after - dim_span(after) } else { active + after })
    }

    pub fn tick(&mut self, now: u64) -> Vec<Effect> {
        let mut fx = Vec::new();
        if self.chord.is_some_and(|(_, at)| now >= at + CHORD_MS) {
            fx.extend(self.let_chord_go(now));
        }
        if let Drag::Press { action: Some(Action::OpenEntry(i)), at, .. } = self.drag
            && now >= at + LONG_PRESS_MS
        {
            self.drag = Drag::Held;
            fx.extend(self.held_entry(i));
        }
        if let Drag::Press { action: None, x, y, at, .. } = self.drag
            && self.screen() == Screen::Editor
            && now >= at + LONG_PRESS_MS
        {
            self.drag = Drag::Held;
            fx.extend(self.held_text(x, y));
        }
        if let Drag::Handle { off, at, next } = self.drag
            && now >= next
            && let Some(rows) = self.handle_past(off, at)
        {
            self.drag = Drag::Handle { off, at, next: now + HANDLE_SCROLL_MS };
            self.pull_handle(rows, off, at);
        }
        if let Drag::Caret { past: Some(_), next, .. } = self.drag
            && now >= next
        {
            self.creep_caret(now);
        }
        if let Some((key, Press::Power { spot: Spot { stop: Stop::Hit(Action::OpenEntry(i)), .. }, at, .. })) = self.button
            && now >= at + LONG_PRESS_MS
        {
            self.button = Some((key, Press::Spent));
            fx.extend(self.held_entry(i));
        }
        let active = *self.active.get_or_insert(now);
        if let (true, Some(after)) = (self.display_on, SCREEN_OFF[self.state.screen_off]) {
            let idle = now.saturating_sub(active);
            if idle >= after {
                self.sleep(now);
            } else if idle >= after - dim_span(after) {
                self.bright.set(false, now);
            }
        }
        if self.display_on && self.charging.as_ref().is_some_and(|c| c.shown.on && now >= c.since + CHARGE_MS) {
            let c = self.charging.as_mut().expect("the charging screen shows");
            if c.dark_after {
                self.sleep(now);
            } else {
                c.shown.set(false, now);
            }
        }
        if self.charging.as_ref().is_some_and(|c| !c.shown.on && !c.shown.moving(now)) {
            self.end_charging();
        }
        if !self.display_on && self.darkening.is_some() && self.curtain.level(now) <= 0.0 {
            self.darkening = None;
            self.end_charging();
        }
        if self.curtain.moving(now) || self.charging.is_some() {
            self.dirty = true;
        }
        if self.toast.as_ref().is_some_and(|m| now >= m.1) {
            self.toast = None;
            self.dirty = true;
        }
        self.tick_lock(now);
        if self.blink_at(now).is_some_and(|(on, _)| on != self.caret_shown) || self.morph.is_some() || self.turn.is_some() {
            self.dirty = true;
        }
        if let Some(p) = self.row_press {
            if p.gone(now) {
                self.row_press = None;
                self.row_art = None;
                self.dirty = true;
            } else if p.changing(now) {
                self.dirty = true;
            }
        }
        let max = self.max_scroll();
        let hard_bounce = self.theme().m.dp(HARD_BOUNCE_DP);
        let prev_s = self.top().1;
        let mut s = prev_s;
        if scroll::tick(&mut s, &mut self.fling, &mut self.bounce, &mut self.seek, self.frame.as_ref(), max, hard_bounce, now) {
            self.top_mut().1 = s;
            if self.screen() == Screen::Installing {
                if s < prev_s {
                    self.install_follow_output = false;
                } else if s > prev_s || (self.fling.is_none() && self.seek.is_none() && self.bounce.is_none()) {
                    self.update_install_follow();
                }
            }
            self.dirty = true;
        }
        if let Some((glide, pitch, scrolled)) = self.glide {
            let (y, done) = glide.at(now);
            let rows = (y / pitch).trunc() as isize;
            if rows != scrolled {
                self.scroll_rows(rows - scrolled);
            }
            self.glide = if done { None } else { Some((glide, pitch, rows)) };
        }
        if let Some((_, Press::Slide { which, track, at })) = self.button {
            let along = (now.saturating_sub(at) as f32 / SLIDE_MS as f32).min(1.0);
            if along != self.state.confirm {
                self.state.confirm = along;
                self.knob = Some((which, track));
                self.dirty = true;
            }
        }
        if let Some((key, Press::Volume { down, next })) = self.button
            && now >= next
            && self.pane_frame(self.focus_pane()).is_some()
        {
            self.button = Some((key, Press::Volume { down, next: now + REPEAT_MS }));
            fx.extend(self.volume(down, now));
        }
        fx.extend(self.repeat_key(now));
        self.show_held();
        if let Some((_, _, s)) = self.cue {
            self.dirty = true;
            if s.at(now).1 {
                self.cue = None;
            }
        }
        if self.screen() == Screen::About {
            let look = self.theme().hero.glow;
            match &mut self.glow {
                Some(g) if std::ptr::eq(g.look(), look) => g.advance(now),
                _ => self.glow = Some(GlowClock::new(look, now)),
            }
            if self.glowing() {
                self.dirty = true;
            }
        }
        self.follow_scroll(now);
        if self.split_active() {
            self.tick_sidebar(now);
        }
        fx
    }

    fn glowing(&self) -> bool {
        self.glow.is_some() && self.display_on && self.top().1 < self.theme().m.dp(ABOUT_FIELD_DP)
    }

    fn bar_wanted(&self) -> Option<(bool, bool)> {
        let t = self.theme();
        scroll::bar_wanted(self.frame.as_ref(), self.top().1, &t)
    }

    fn follow_scroll(&mut self, now: u64) {
        let Some((title, bar)) = self.bar_wanted() else { return };
        self.title.set(title, now);
        self.bar.set(bar, now);
        if self.title.moving(now) || self.bar.moving(now) {
            self.dirty = true;
        }
    }

    fn overscroll(&self, now: u64) -> f32 {
        scroll::overscroll(self.pull, self.bounce, self.h, now)
    }

    pub fn redraw(&mut self) {
        self.dirty = true;
    }

    pub fn settings(&self) -> Settings {
        Settings::of(&self.state)
    }

    pub fn take_settings(&mut self, kept: Option<&Settings>, named: Option<Lang>) {
        if let Some(kept) = kept {
            kept.apply(&mut self.state);
        }
        if !self.state.language_chosen
            && let Some(lang) = named.or(kept.and_then(Settings::spoken))
        {
            self.state.lang = lang;
        }
        self.refresh();
    }

    pub fn refresh(&mut self) {
        self.frame = None;
        self.stale.clear();
        self.spots = None;
        self.knob = None;
        self.row_art = None;
        self.shown = None;
        self.layer = None;
        self.spare.extend(self.drawn.drain(..).map(|(_, c)| c));
        if let Some(sp) = &mut self.split {
            sp.invalidate_frame();
        }
        self.dirty = true;
    }

    fn refresh_rows(&mut self, first: u32, end: u32) {
        if self.frame.is_none() {
            return;
        }
        self.stale.push((first, end));
        self.spots = None;
        self.shown = None;
        self.layer = None;
        self.dirty = true;
    }
}
