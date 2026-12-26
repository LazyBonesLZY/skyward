use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Missing {
    Vibration,
    Brightness,
    Settings,
    Details,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FstabBackupPart {
    pub name: String,
    pub mount_point: String,
    pub filesystem: String,
    pub device: String,
    pub logical: bool,
    pub is_userdata: bool,
    pub size: u64,
    pub selected: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuntimeRequest {
    WakeGestures { double_tap: bool },
    FormatData,
    InstallKsuLkm { slot_b: bool },
}

#[derive(Clone, Debug, PartialEq)]
pub struct State {
    pub lang: Lang,
    pub language_chosen: bool,
    pub dark: bool,
    pub brightness: f32,
    pub screen_off: usize,
    pub follow_system_zone: bool,
    pub time_zone: usize,
    pub system_zone: Option<SystemZone>,
    pub now: i64,
    pub vibrate: bool,
    pub vibration: f32,
    pub double_tap_wake: bool,
    pub file_transfer: bool,
    pub adb: bool,
    pub reboot: usize,
    pub wipe: [bool; WIPES.len()],
    pub keep_backups: bool,
    pub reset_keep: Option<Keep>,
    pub keep_systems: bool,
    pub reset_hold: Option<Hold>,
    pub reset_unfinished: bool,
    pub sizes: Sizes,
    pub missing: Vec<Missing>,
    pub cache_partition: bool,
    pub phone_logs: usize,
    pub pattern: Vec<usize>,
    pub confirm: f32,
    pub install: Install,
    pub source: Source,
    pub package_name: Option<String>,
    pub script_output: Vec<String>,
    pub check_signature: bool,
    pub recovery_partitions: bool,
    pub keep_recovery: bool,
    pub auto_install_ksu: bool,
    pub auto_ksu_note: Option<String>,
    pub auto_ksu_failed: bool,
    pub fstab_partitions: Vec<FstabBackupPart>,
    pub ksu_slot_b: bool,
    pub ksu_builtin_ready: bool,
    pub ksu_part_a: String,
    pub ksu_part_b: String,
    pub ksu_slot_a_installed: Option<bool>,
    pub ksu_slot_b_installed: Option<bool>,
    pub ksu_detected_lkm: Option<String>,
    pub ksu_patching: bool,
    pub ksu_result: Option<Result<String, String>>,
    pub pending_requests: Vec<RuntimeRequest>,
    pub reflash: Option<Reflash>,
    pub mounts: Result<Vec<MountRow>, String>,
    pub mount_failure: Option<MountFailure>,
    pub backup: [bool; 5],
    pub backup_to: Place,
    pub compress: bool,
    pub verify: bool,
    pub backup_name: Option<String>,
    pub backup_note: Option<String>,
    pub naming: Option<Naming>,
    pub backups: Vec<BackupEntry>,
    pub restore: Option<(BackupEntry, [bool; 5])>,
    pub backup_job: Option<BackupJob>,
    pub logs: [bool; LOGS.len()],
    pub log_sources: LogSources,
    pub logs_to: usize,
    pub boot_slots: Option<Result<BootSlots, String>>,
    pub next_slot: Option<Slot>,
    pub dual_boot: bool,
    pub systems: Option<Result<Overview, String>>,
    pub system_pick: Option<Who>,
    pub systems_work: Option<SystemsWork>,
    pub system_notice: Option<String>,
    pub data: Data,
    pub code: String,
    pub turned_down: Option<TurnedDown>,
    pub search: Line,
    pub layer: Layer,
    pub held: Vec<Action>,
    pub files: Folder,
    pub storage: Folder,
    pub usb_drive: Option<UsbDrive>,
    pub drive: Folder,
    pub file: Option<FileRow>,
    pub fastboot: Fastboot,
    pub erase: Erase,
    pub asked: Asked,
    pub ticked: Option<BTreeSet<String>>,
    pub folder_menu: bool,
    pub clip: Option<Clip>,
    pub new_name: Line,
    pub editor: Option<Editor>,
    pub text_clip: Option<String>,
    pub asking_delete: bool,
    pub clash: Option<Clash>,
    pub job: Option<FileJob>,
    pub relabel: Option<RelabelJob>,
    pub filesystems: Option<Result<Vec<FsRow>, String>>,
    pub fs_chosen: usize,
    pub fs_action: FsAction,
    pub part_work: Option<PartWork>,
    pub update: Standing,
    pub can_retire: bool,
    pub update_source: Option<Slot>,
    pub wlan: Option<Wlan>,
    pub wlan_on: bool,
    pub saved: SavedNetworks,
    pub left: Vec<Vec<u8>>,
    pub asked_join: Option<AskedJoin>,
    pub joining: Option<Network>,
    pub details: Option<Network>,
    pub adding: Option<Adding>,
    pub password: Line,
    pub show_password: bool,
    pub update_server: bool,
    pub check: Check,
    pub have: Have,
    pub download: Option<DownloadJob>,
    pub skyward_check: SkywardCheck,
    pub skyward_job: Option<SkywardJob>,
    pub traffic: Traffic,
}

impl Default for State {
    fn default() -> Self {
        State {
            lang: Lang::Hans,
            language_chosen: false,
            dark: true,
            brightness: START_BRIGHTNESS,
            screen_off: 3,
            follow_system_zone: true,
            time_zone: listed(FIRST_ZONE).expect("the first zone is one listed"),
            system_zone: None,
            now: 0,
            vibrate: true,
            vibration: SLIDER_START,
            double_tap_wake: true,
            file_transfer: true,
            adb: true,
            reboot: 0,
            wipe: [false; WIPES.len()],
            keep_backups: true,
            reset_keep: None,
            keep_systems: true,
            reset_hold: None,
            reset_unfinished: false,
            sizes: Sizes::default(),
            missing: Vec::new(),
            cache_partition: false,
            phone_logs: 0,
            pattern: Vec::new(),
            confirm: 0.0,
            install: Install::Idle,
            source: Source::Computer,
            package_name: None,
            script_output: Vec::new(),
            check_signature: false,
            recovery_partitions: false,
            keep_recovery: true,
            auto_install_ksu: true,
            auto_ksu_note: None,
            auto_ksu_failed: false,
            fstab_partitions: Vec::new(),
            ksu_slot_b: false,
            ksu_builtin_ready: false,
            ksu_part_a: "boot_a".into(),
            ksu_part_b: "boot_b".into(),
            ksu_slot_a_installed: None,
            ksu_slot_b_installed: None,
            ksu_detected_lkm: None,
            ksu_patching: false,
            ksu_result: None,
            pending_requests: Vec::new(),
            reflash: None,
            mounts: Ok(Vec::new()),
            mount_failure: None,
            backup: [true, true, false, false, true],
            backup_to: Place::Storage,
            compress: false,
            verify: true,
            backup_name: None,
            backup_note: None,
            naming: None,
            backups: Vec::new(),
            restore: None,
            backup_job: None,
            logs: [true; LOGS.len()],
            log_sources: LogSources::default(),
            logs_to: 0,
            boot_slots: None,
            next_slot: None,
            dual_boot: false,
            systems: None,
            system_pick: None,
            systems_work: None,
            system_notice: None,
            data: Data::Closed,
            code: String::new(),
            turned_down: None,
            search: Line::default(),
            layer: Layer::Letters,
            held: Vec::new(),
            files: Folder::new("/"),
            storage: Folder::new(""),
            usb_drive: None,
            drive: Folder::new(""),
            file: None,
            fastboot: Fastboot { running: false, link: UsbLink::Unplugged },
            erase: Erase::default(),
            asked: Asked::default(),
            ticked: None,
            folder_menu: false,
            clip: None,
            new_name: Line::default(),
            editor: None,
            text_clip: None,
            asking_delete: false,
            clash: None,
            job: None,
            relabel: None,
            filesystems: None,
            fs_chosen: 0,
            fs_action: FsAction::Repair,
            part_work: Option::None,
            update: Standing::None,
            can_retire: false,
            update_source: None,
            wlan: None,
            wlan_on: false,
            saved: SavedNetworks::default(),
            left: Vec::new(),
            asked_join: None,
            joining: None,
            details: None,
            adding: None,
            password: Line::default(),
            show_password: false,
            update_server: false,
            check: Check::Idle,
            have: Have::Nothing,
            download: None,
            skyward_check: SkywardCheck::Idle,
            skyward_job: None,
            traffic: Traffic::default(),
        }
    }
}

impl State {
    pub fn storage_backups(&self) -> (usize, u64) {
        let there = self.backups.iter().filter(|b| b.place == Place::Storage);
        there.fold((0, 0), |(n, bytes), b| (n + 1, bytes + b.held.as_ref().map_or(0, |h| h.size)))
    }

    pub fn keeps_backups(&self) -> bool {
        self.keep_backups && self.storage_backups().0 > 0
    }

    pub fn second_system(&self) -> Option<&Other> {
        match &self.systems {
            Some(Ok(Overview { other: Some(other), .. })) => Some(other),
            _ => None,
        }
    }

    pub fn keeps_systems(&self) -> bool {
        self.keep_systems && self.second_system().is_some() && matches!(self.reset_keep, Some(Keep::Storage | Keep::Backups))
    }

    pub fn reset_waits(&self) -> Option<ResetWaits> {
        match self.reset_keep {
            None => Some(ResetWaits::Choice),
            Some(_) if self.reset_hold.is_some() => Some(ResetWaits::Update),
            Some(Keep::Storage | Keep::Backups) if !self.data.storage_open() => Some(ResetWaits::Decrypt),
            Some(_) => None,
        }
    }

    pub fn wipe_chosen(&self) -> (usize, u64) {
        let chosen = WIPES.iter().zip(self.wipe).filter(|(_, on)| *on);
        chosen.fold((0, 0), |(n, bytes), (&w, _)| (n + 1, bytes + self.wipe_size(w).unwrap_or(0)))
    }

    pub fn wipe_size(&self, w: Wipe) -> Option<u64> {
        let bytes = self.sizes.of(w.part())?;
        Some(match w {
            Wipe::Media if self.keeps_backups() => bytes.saturating_sub(self.storage_backups().1),
            _ => bytes,
        })
    }

    pub fn logs_offered(&self) -> Vec<Log> {
        let there = |log: &Log| match log {
            Log::Recovery | Log::Kernel => true,
            Log::System => self.log_sources.system,
            Log::LastStart => self.log_sources.kept > 0,
        };
        LOGS.into_iter().filter(there).collect()
    }

    pub fn logs_chosen(&self) -> Vec<Log> {
        let ticked = |log: &Log| LOGS.iter().zip(self.logs).any(|(l, on)| l == log && on);
        self.logs_offered().into_iter().filter(ticked).collect()
    }

    pub fn keys_held(&self) -> Vec<Cap> {
        self.held
            .iter()
            .filter_map(|action| match action {
                Action::Type(cap) => Some(*cap),
                _ => None,
            })
            .collect()
    }

    pub fn folder(&self, screen: Screen) -> &Folder {
        match screen {
            Screen::Files => &self.files,
            Screen::Choose(Place::Storage) => &self.storage,
            Screen::Choose(Place::UsbDrive) => &self.drive,
            other => unreachable!("{other:?} lists no folder"),
        }
    }

    pub(super) fn folder_mut(&mut self, screen: Screen) -> &mut Folder {
        match screen {
            Screen::Files => &mut self.files,
            Screen::Choose(Place::Storage) => &mut self.storage,
            Screen::Choose(Place::UsbDrive) => &mut self.drive,
            other => unreachable!("{other:?} lists no folder"),
        }
    }

    pub fn place_open(&self, place: Place) -> bool {
        match place {
            Place::Storage => self.data.storage_open(),
            Place::UsbDrive => self.usb_drive == Some(UsbDrive::Shown),
        }
    }

    pub fn online(&self) -> bool {
        matches!(&self.wlan, Some(Wlan { joined: Some(j), .. }) if matches!(j.stage, Joining::Connected(_)))
    }

    pub fn newest(&self) -> Option<&Release> {
        match &self.check {
            Check::Answered(Some(r)) => Some(r),
            _ => None,
        }
    }

    pub fn downloading(&self) -> bool {
        self.download.as_ref().is_some_and(|d| d.outcome.is_none())
    }

    pub fn skyward_newest(&self) -> Option<&Newest> {
        match &self.skyward_check {
            SkywardCheck::Answered(n) => Some(n),
            _ => None,
        }
    }

    pub fn updating_skyward(&self) -> bool {
        self.skyward_job.as_ref().is_some_and(|j| j.outcome.is_none())
    }

    pub fn folder_menu_items(&self) -> Vec<Action> {
        let listed = self.files.entries.as_ref().is_ok_and(|entries| !entries.is_empty());
        let tick = (listed && self.clip.is_none()).then_some(Action::TickEntries);
        tick.into_iter().chain([Action::NewFolder, Action::NewFile]).collect()
    }

    pub fn editor_menu_items(&self) -> Vec<EditAct> {
        let paste = self.text_clip.is_some().then_some(EditAct::Paste);
        [EditAct::Find, EditAct::Goto, EditAct::SelectAll].into_iter().chain(paste).collect()
    }

    pub fn offers(&self, screen: Screen) -> bool {
        match screen {
            Screen::Wlan => self.wlan.is_some(),
            Screen::SkywardUpdate => self.wlan.is_some() && self.recovery_partitions,
            Screen::Systems => self.dual_boot,
            _ => true,
        }
    }
}
