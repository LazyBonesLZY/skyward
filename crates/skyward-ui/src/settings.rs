use crate::app::{Place, State, SystemZone, SCREEN_OFF, TIME_ZONES};
use crate::Lang;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

pub const WAIT_MS: u64 = 2000;

const PARTS: [&str; 5] = ["boot", "system", "data", "media", "modem"];
const STORAGE: &str = "storage";
const USB_DRIVE: &str = "usb_drive";
const LOGS: [&str; 4] = ["recovery", "kernel", "system", "last_start"];
const LOG_PLACES: [&str; 2] = ["temporary", "storage"];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    pub spoken: Option<String>,
    pub dark: bool,
    pub brightness: f32,
    pub screen_off: u64,
    pub follow_system_time_zone: bool,
    pub time_zone: String,
    pub system_time_zone: Option<String>,
    pub vibrate: bool,
    pub vibration: f32,
    pub double_tap_wake: bool,
    pub file_transfer: bool,
    pub adb: bool,
    pub wlan: bool,
    pub install: Install,
    pub backup: Backup,
    pub logs: Logs,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Install {
    pub check_signature: bool,
    pub keep_recovery: bool,
    pub auto_install_ksu: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Backup {
    pub parts: Vec<String>,
    pub to: String,
    pub compress: bool,
    pub verify: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Logs {
    pub skipped: Vec<String>,
    pub to: String,
}

impl Default for Settings {
    fn default() -> Self {
        Settings::of(&State::default())
    }
}

impl Default for Install {
    fn default() -> Self {
        Settings::default().install
    }
}

impl Default for Backup {
    fn default() -> Self {
        Settings::default().backup
    }
}

impl Default for Logs {
    fn default() -> Self {
        Settings::default().logs
    }
}

impl Settings {
    pub fn of(state: &State) -> Settings {
        Settings {
            language: state.language_chosen.then(|| state.lang.tag().to_string()),
            spoken: Some(state.lang.tag().to_string()),
            dark: state.dark,
            brightness: state.brightness,
            screen_off: SCREEN_OFF[state.screen_off].map_or(0, |ms| ms / 1000),
            follow_system_time_zone: state.follow_system_zone,
            time_zone: TIME_ZONES[state.time_zone].tz.to_string(),
            system_time_zone: state.system_zone.as_ref().map(|zone| zone.name.clone()),
            vibrate: state.vibrate,
            vibration: state.vibration,
            double_tap_wake: state.double_tap_wake,
            file_transfer: state.file_transfer,
            adb: state.adb,
            wlan: state.wlan_on,
            install: Install { check_signature: state.check_signature, keep_recovery: state.keep_recovery, auto_install_ksu: state.auto_install_ksu },
            backup: Backup {
                parts: names(&state.backup, &PARTS),
                to: match state.backup_to {
                    Place::Storage => STORAGE,
                    Place::UsbDrive => USB_DRIVE,
                }
                .to_string(),
                compress: state.compress,
                verify: state.verify,
            },
            logs: Logs { skipped: names(&state.logs.map(|on| !on), &LOGS), to: LOG_PLACES[state.logs_to].to_string() },
        }
    }

    pub fn read(text: &str) -> Result<Settings> {
        serde_json::from_str(text).context("read the settings")
    }

    pub fn text(&self) -> String {
        let mut clean = self.clone();
        if !clean.brightness.is_finite() {
            clean.brightness = State::default().brightness;
        }
        if !clean.vibration.is_finite() {
            clean.vibration = State::default().vibration;
        }
        serde_json::to_string_pretty(&clean).expect("sanitized settings always make JSON") + "\n"
    }

    pub fn chosen(&self) -> Option<Lang> {
        self.language.as_deref().and_then(|tag| Lang::for_locale(tag).ok())
    }

    pub fn spoken(&self) -> Option<Lang> {
        self.spoken.as_deref().and_then(|tag| Lang::for_locale(tag).ok())
    }

    pub fn apply(&self, state: &mut State) {
        if let Some(lang) = self.chosen() {
            state.lang = lang;
            state.language_chosen = true;
        }
        state.dark = self.dark;
        if (0.0..=1.0).contains(&self.brightness) {
            state.brightness = self.brightness;
        }
        if let Some(at) = SCREEN_OFF.iter().position(|off| off.map_or(0, |ms| ms / 1000) == self.screen_off) {
            state.screen_off = at;
        }
        state.follow_system_zone = self.follow_system_time_zone;
        if let Some(at) = TIME_ZONES.iter().position(|zone| zone.tz == self.time_zone) {
            state.time_zone = at;
        }
        if let Some(zone) = self.system_time_zone.as_deref().and_then(|name| SystemZone::named(name).ok()) {
            state.system_zone = Some(zone);
        }
        state.vibrate = self.vibrate;
        if (0.0..=1.0).contains(&self.vibration) {
            state.vibration = self.vibration;
        }
        state.double_tap_wake = self.double_tap_wake;
        state.file_transfer = self.file_transfer;
        state.adb = self.adb;
        state.wlan_on = self.wlan;
        state.check_signature = self.install.check_signature;
        state.keep_recovery = self.install.keep_recovery;
        state.auto_install_ksu = self.install.auto_install_ksu;
        state.backup = picked(&self.backup.parts, &PARTS);
        match self.backup.to.as_str() {
            STORAGE => state.backup_to = Place::Storage,
            USB_DRIVE => state.backup_to = Place::UsbDrive,
            _ => {}
        }
        state.compress = self.backup.compress;
        state.verify = self.backup.verify;
        state.logs = picked(&self.logs.skipped, &LOGS).map(|skipped| !skipped);
        if let Some(at) = LOG_PLACES.iter().position(|place| *place == self.logs.to) {
            state.logs_to = at;
        }
    }
}

fn names(ticked: &[bool], all: &[&str]) -> Vec<String> {
    all.iter().zip(ticked).filter(|&(_, &on)| on).map(|(name, _)| name.to_string()).collect()
}

fn picked<const N: usize>(kept: &[String], all: &[&str; N]) -> [bool; N] {
    all.map(|name| kept.iter().any(|k| k == name))
}

#[derive(Debug, Clone, PartialEq)]
pub enum Kept<T = Settings> {
    Held(Box<T>),
    Nothing,
    Unreadable,
}

impl<T> Kept<T> {
    pub fn held(&self) -> Option<&T> {
        match self {
            Kept::Held(held) => Some(held),
            Kept::Nothing | Kept::Unreadable => None,
        }
    }
}

impl Kept {
    pub fn adb(&self) -> bool {
        self.held().map_or_else(|| Settings::default().adb, |settings| settings.adb)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Keeper<T = Settings> {
    holds: Option<Option<T>>,
    standing: Option<(T, Option<u64>)>,
}

impl<T: Clone + PartialEq> Keeper<T> {
    pub fn new(kept: &Kept<T>) -> Keeper<T> {
        let holds = match kept {
            Kept::Held(held) => Some(Some(held.as_ref().clone())),
            Kept::Nothing => Some(None),
            Kept::Unreadable => None,
        };
        Keeper { holds, standing: None }
    }

    pub fn due(&mut self, show: T, now: u64) -> Option<T> {
        let holds = self.holds.as_ref()?;
        if holds.as_ref() == Some(&show) {
            self.standing = None;
            return None;
        }
        match &self.standing {
            Some((stood, since)) if *stood == show => since.filter(|&since| now >= since + WAIT_MS).map(|_| show),
            _ => {
                self.standing = Some((show, Some(now)));
                None
            }
        }
    }

    pub fn written(&mut self, shown: T) {
        self.holds = Some(Some(shown));
        self.standing = None;
    }

    pub fn failed(&mut self) {
        if let Some((_, since)) = &mut self.standing {
            *since = None;
        }
    }

    pub fn remade(&mut self) {
        self.holds = Some(None);
        self.standing = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{listed, slider_place};

    fn zone(tz: &str) -> usize {
        listed(tz).expect("a zone listed")
    }

    #[test]
    fn the_settings_go_round_through_their_file() {
        let state = State {
            lang: Lang::En,
            language_chosen: true,
            dark: false,
            brightness: 0.7,
            screen_off: 6,
            follow_system_zone: false,
            time_zone: zone("America/New_York"),
            system_zone: Some(SystemZone::named("Asia/Kabul").unwrap()),
            vibrate: false,
            vibration: 0.4,
            file_transfer: false,
            adb: false,
            wlan_on: true,
            check_signature: true,
            keep_recovery: false,
            backup: [false, true, true, true, false],
            backup_to: Place::UsbDrive,
            compress: true,
            verify: false,
            logs: [false, true, true, false],
            logs_to: 1,
            ..State::default()
        };
        let kept = Settings::read(&Settings::of(&state).text()).unwrap();
        let mut back = State::default();
        kept.apply(&mut back);
        assert_eq!(Settings::of(&back), Settings::of(&state));
        assert_eq!((back.lang, back.screen_off, back.time_zone), (Lang::En, 6, zone("America/New_York")));
        assert!(!back.follow_system_zone && back.wlan_on);
        assert!(!back.adb && !back.file_transfer, "each of the port's switches off");
        assert_eq!(back.system_zone, state.system_zone, "a zone of the system's that the pages do not list");
    }

    #[test]
    fn each_value_is_kept_as_what_it_means() {
        let system = Some(SystemZone::named("Europe/Rome").unwrap());
        let state = State { screen_off: 3, time_zone: zone("Asia/Hong_Kong"), system_zone: system, backup: [true, false, false, false, true], ..State::default() };
        let text = Settings::of(&state).text();
        let json: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(json["screen_off"], 120, "two minutes, in seconds");
        assert_eq!(json["time_zone"], "Asia/Hong_Kong");
        assert_eq!(json["follow_system_time_zone"], true, "the system's zone is followed until one is chosen");
        assert_eq!(json["system_time_zone"], "Europe/Rome", "by the name the system gives it");
        assert_eq!(json["backup"]["parts"], serde_json::json!(["boot", "modem"]));
        assert_eq!(json["logs"]["to"], "temporary");
        assert_eq!(json["logs"]["skipped"], serde_json::json!([]), "every log is exported at first");
        assert_eq!(json["wlan"], false, "the WLAN starts off");
        assert_eq!(json["spoken"], "zh-Hans");
        assert!(json.get("language").is_none(), "no language is chosen until one is");
        assert!(json.get("single_tap_wake").is_none(), "single tap wake is removed");
        let never = Settings::of(&State { screen_off: SCREEN_OFF.len() - 1, ..State::default() });
        assert_eq!(never.screen_off, 0, "a screen that stays on");
    }

    #[test]
    fn what_a_file_leaves_out_is_what_a_recovery_starts_with() {
        assert!(Settings::read("{}").unwrap().dark, "missing dark defaults to dark mode");
        let kept = Settings::read(r#"{ "dark": false, "single_tap_wake": true, "backup": { "compress": true }, "colour": "blue" }"#).unwrap();
        let mut state = State::default();
        kept.apply(&mut state);
        assert!(!state.dark && state.compress && state.double_tap_wake);
        assert_eq!(Settings::of(&state), Settings { dark: false, backup: Backup { compress: true, ..Backup::default() }, ..Settings::default() });
        assert!(!state.language_chosen);
        let earlier = Settings::read(r#"{ "logs": { "kinds": ["kernel"], "to": "storage" } }"#).unwrap();
        let mut state = State::default();
        earlier.apply(&mut state);
        assert_eq!((state.logs, state.logs_to), ([true; 4], 1), "a file that names the logs taken leaves none out");
        assert!(Settings::read("dark = true").is_err(), "not JSON");
    }

    #[test]
    fn the_brightness_kept_is_the_light_wherever_the_slider_has_it() {
        let kept = Settings::read(r#"{ "brightness": 0.1 }"#).unwrap();
        let mut state = State::default();
        kept.apply(&mut state);
        assert_eq!(state.brightness, 0.1, "a tenth of the panel's normal maximum");
        assert_eq!(Settings::of(&state), kept, "which the file holds as it was read");
        let place = slider_place(state.brightness);
        assert!((0.49..0.5).contains(&place), "the slider shows it just short of its middle: {place}");
    }

    #[test]
    fn adb_is_on_until_its_switch_is_turned_off_and_kept_so() {
        assert!(State::default().adb && Settings::default().adb, "a recovery starts with adb on");
        assert!(Kept::Nothing.adb(), "with no settings kept");
        assert!(Kept::Unreadable.adb(), "and with none that could be read, when a computer may be the only way in");
        let earlier = Settings::read(r#"{ "file_transfer": false }"#).unwrap();
        assert!(Kept::Held(Box::new(earlier)).adb(), "a file an earlier version wrote names no adb");

        let off = Settings::of(&State { adb: false, ..State::default() });
        let json: serde_json::Value = serde_json::from_str(&off.text()).unwrap();
        assert_eq!((&json["adb"], &json["file_transfer"]), (&serde_json::json!(false), &serde_json::json!(true)), "file transfer keeps its own");
        let kept = Kept::Held(Box::new(Settings::read(&off.text()).unwrap()));
        assert!(!kept.adb(), "turned off, it is off at the next start, before the pages are up");
        let mut state = State::default();
        kept.held().unwrap().apply(&mut state);
        assert!(!state.adb && state.file_transfer, "and the switch shows it");
    }

    #[test]
    fn values_the_pages_cannot_show_leave_the_state_as_it_is() {
        let kept = Settings {
            language: Some("not a locale".into()),
            brightness: 17.5,
            vibration: f32::NAN,
            screen_off: 7,
            time_zone: "Mars/Olympus".into(),
            system_time_zone: Some("Mars/Olympus".into()),
            backup: Backup { parts: vec!["boot".into(), "photos".into()], to: "cloud".into(), ..Backup::default() },
            logs: Logs { skipped: vec!["recovery".into(), "tides".into()], to: "printer".into() },
            ..Settings::default()
        };
        let mut state = State::default();
        kept.apply(&mut state);
        let start = State::default();
        assert_eq!((state.brightness, state.vibration), (start.brightness, start.vibration));
        assert_eq!((state.screen_off, state.time_zone, state.backup_to, state.logs_to), (start.screen_off, start.time_zone, start.backup_to, start.logs_to));
        assert!(!state.language_chosen);
        assert_eq!(state.system_zone, None, "a zone the recovery carries no rules for");
        assert_eq!(state.backup, [true, false, false, false, false], "a part this version has not is left out");
        assert_eq!(state.logs, [false, true, true, true], "a log this version has not is not one to leave out");
    }

    #[test]
    fn changed_settings_are_written_once_they_have_stood_for_a_moment() {
        let mut keeper = Keeper::new(&Kept::Held(Box::default()));
        assert_eq!(keeper.due(Settings::default(), 0), None, "what the file holds is not written again");
        let light = Settings { dark: false, ..Settings::default() };
        assert_eq!(keeper.due(light.clone(), 1_000), None);
        let dim = Settings { brightness: 0.5, ..light.clone() };
        assert_eq!(keeper.due(dim.clone(), 2_500), None, "a change waits again");
        assert_eq!(keeper.due(dim.clone(), 4_000), None);
        assert_eq!(keeper.due(dim.clone(), 4_500), Some(dim.clone()), "having stood for the wait since the last change");
        keeper.written(dim.clone());
        assert_eq!(keeper.due(dim.clone(), 9_000), None, "and once");
        assert_eq!(keeper.due(Settings::default(), 9_000), None, "going back starts another wait");
        assert_eq!(keeper.due(Settings::default(), 11_000), Some(Settings::default()));
    }

    #[test]
    fn settings_that_failed_to_be_written_wait_for_the_next_change() {
        let mut keeper = Keeper::new(&Kept::Nothing);
        let light = Settings { dark: false, ..Settings::default() };
        keeper.due(light.clone(), 0);
        assert_eq!(keeper.due(light.clone(), 2_000), Some(light.clone()), "an empty file takes what the pages show");
        keeper.failed();
        assert_eq!(keeper.due(light.clone(), 60_000), None, "not tried at every look");
        let dark = Settings::default();
        keeper.due(dark.clone(), 61_000);
        assert_eq!(keeper.due(dark.clone(), 63_000), Some(dark));
    }

    #[test]
    fn a_file_that_could_not_be_read_is_left_alone_until_its_place_is_made_afresh() {
        let mut keeper = Keeper::new(&Kept::Unreadable);
        let light = Settings { dark: false, ..Settings::default() };
        keeper.due(light.clone(), 0);
        assert_eq!(keeper.due(light.clone(), 10_000), None);
        keeper.remade();
        keeper.due(light.clone(), 10_000);
        assert_eq!(keeper.due(light.clone(), 12_000), Some(light.clone()));
        keeper.written(light.clone());
        keeper.remade();
        keeper.due(light.clone(), 20_000);
        assert_eq!(keeper.due(light.clone(), 22_000), Some(light), "erasing takes the file with it, so it is written again");
    }
}
