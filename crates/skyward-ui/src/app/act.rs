//! What a control does once it is tapped, typed on or swiped.

use super::*;

impl App {
    pub(super) fn act(&mut self, action: Action, now: u64) -> Vec<Effect> {
        let l = self.state.lang;
        match action {
            Action::Open(s) => {
                if s == Screen::Install && self.screen() == Screen::Installing && matches!(self.state.install, Install::Finished { .. }) {
                    self.state.install = Install::Idle;
                }
                if s == Screen::Search && self.screen() == Screen::Home && !self.split_active() {
                    if let Some((rest, _)) = self.seek.take() {
                        self.top_mut().1 = rest;
                    }
                    self.start_morph(true, now);
                    self.push(s);
                } else {
                    self.open(s);
                }
                return self.arrive_at(s);
            }
            Action::OpenData => return self.open_data(),
            Action::Skip => {
                if self.stack.len() > self.min_stack() {
                    self.leave(true);
                    self.stack.pop();
                    self.settle_page();
                    self.refresh();
                } else if self.split_active() {
                    self.leave(true);
                    *self.top_mut() = (Screen::About, 0.0, Focus::Unset);
                    self.settle_page();
                    self.refresh();
                } else {
                    if self.split.is_none() {
                        self.leave(true);
                    }
                    self.go_home();
                }
            }
            Action::Back | Action::CloseSearch | Action::CloseCustomScreen => return self.back(now),
            Action::OpenFormatData => {
                self.open(Screen::FormatData);
                return self.arrive_at(Screen::FormatData);
            }
            Action::OpenKsuLkm => {
                self.open(Screen::KsuLkm);
                return self.arrive_at(Screen::KsuLkm);
            }
            Action::SelectKsuSlot(slot_b) => {
                if !self.state.ksu_patching {
                    self.state.ksu_slot_b = slot_b;
                    self.refresh();
                }
            }
            Action::ToggleFstabPart(idx) => {
                if let Some(part) = self.state.fstab_partitions.get_mut(idx) {
                    part.selected = !part.selected;
                    self.refresh();
                }
            }
            Action::SelectAllFstabParts(select_all) => {
                for part in &mut self.state.fstab_partitions {
                    part.selected = select_all;
                }
                self.refresh();
            }
            Action::Theme { dark } => {
                if self.state.dark != dark {
                    self.state.dark = dark;
                    self.refresh();
                }
            }
            Action::Toggle(Switch::Wlan) => {
                let Some(w) = self.state.wlan.as_mut() else { return Vec::new() };
                let on = matches!(w.power, Power::Off | Power::Failed(_));
                *w = Wlan { power: if on { Power::Starting } else { Power::Off }, ..Wlan::default() };
                self.state.wlan_on = on;
                self.state.asked_join = None;
                self.refresh();
                return vec![Effect::Wlan(on)];
            }
            Action::Toggle(Switch::SystemTimeZone) => {
                if self.state.follow_system_zone
                    && let Some(at) = self.state.zone_listed()
                {
                    self.state.time_zone = at;
                }
                self.state.follow_system_zone.toggle();
                self.refresh();
            }
            Action::Toggle(switch) => {
                let on = match switch {
                    Switch::Vibrate => &mut self.state.vibrate,
                    Switch::FileTransfer => &mut self.state.file_transfer,
                    Switch::Adb => &mut self.state.adb,
                    Switch::Compress => &mut self.state.compress,
                    Switch::Verify => &mut self.state.verify,
                    Switch::Signature => &mut self.state.check_signature,
                    Switch::KeepRecovery => &mut self.state.keep_recovery,
                    Switch::ShowPassword => &mut self.state.show_password,
                    Switch::KeepBackups => &mut self.state.keep_backups,
                    Switch::KeepSystems => &mut self.state.keep_systems,
                    Switch::DoubleTapWake => &mut self.state.double_tap_wake,
                    Switch::AutoInstallKsu => &mut self.state.auto_install_ksu,
                    Switch::Wlan | Switch::SystemTimeZone => unreachable!("the switch is turned above"),
                };
                *on = !*on;
                let now_on = *on;
                self.refresh();
                match switch {
                    Switch::FileTransfer => return vec![Effect::FileTransfer(now_on)],
                    Switch::Adb => return vec![Effect::Adb(now_on)],
                    Switch::DoubleTapWake => {
                        self.state.pending_requests.push(RuntimeRequest::WakeGestures {
                            double_tap: self.state.double_tap_wake,
                        });
                    }
                    _ => {}
                }
            }
            Action::MountToggle(i) => {
                if self.state.mount_failure.take().is_some() {
                    self.refresh();
                }
                let Ok(mounts) = &self.state.mounts else { return Vec::new() };
                let Some(row) = mounts.get(i) else { return Vec::new() };
                let base = row.base.clone();
                return vec![if row.mounted { Effect::Unmount(base) } else { Effect::Mount(base) }];
            }
            Action::RebootTarget(i) => {
                let Some(&target) = TARGETS.get(i) else { return Vec::new() };
                self.state.reboot = i;
                let which = reboot_confirm(target);
                if which == Confirm::Edl {
                    self.bring = Some((Action::Confirm(which), Some(now)));
                }
                self.refresh();
            }
            Action::WipeItem(item) => {
                let k = WIPES.iter().position(|&w| w == item).expect("the page offers only what it lists");
                self.state.wipe[k] = !self.state.wipe[k];
                self.refresh();
            }
            Action::ResetKeep(keep) => {
                self.state.reset_keep = Some(keep);
                self.refresh();
            }
            Action::Confirm(Confirm::FactoryReset) if self.reset_waits(now) => {}
            Action::Confirm(_) => self.say(l.pick(texts::toast::SLIDE_RIGHT), now),
            Action::Slider(_) | Action::Pattern => {}
            Action::Sideload => match self.state.install {
                Install::Idle | Install::Finished { .. } => {
                    self.begin_install(Install::Starting, Source::Computer, None);
                    if self.screen() == Screen::Installing {
                        self.refresh();
                    } else {
                        self.open(Screen::Installing);
                    }
                    return vec![Effect::Sideload];
                }
                _ => self.say(l.pick(INSTALL_UNFINISHED), now),
            },
            Action::FlashPartition(k) => {
                if let Install::Choosing(choice) = &mut self.state.install
                    && choice.partitions.get(k).is_some_and(|p| p.fits)
                {
                    choice.partition = Some(k);
                    self.refresh();
                }
            }
            Action::FlashSlots(pick) => {
                if let Install::Choosing(choice) = &mut self.state.install {
                    choice.pick = pick;
                    self.refresh();
                }
            }
            Action::SystemSize(k) => {
                if let Install::SystemChoosing(choice) = &mut self.state.install
                    && k < choice.sizes.len()
                {
                    choice.size = k;
                    self.refresh();
                }
            }
            Action::PickSystem(who) => {
                if self.state.systems_work.is_none() {
                    self.state.system_pick = Some(who);
                    self.state.asking_delete = false;
                    self.state.confirm = 0.0;
                    self.refresh();
                }
            }
            Action::RebootTo(target) => return vec![Effect::Reboot(target)],
            Action::EnterRecovery => return vec![Effect::EnterRecovery],
            Action::Dismiss => {
                self.go_home();
                return vec![Effect::Dismiss];
            }
            Action::PickEntry(op) => {
                let path = self.entry_path();
                self.state.clip = Some(Clip { op, paths: vec![path] });
                return self.back(now);
            }
            Action::OpenFolderMenu => {
                self.state.folder_menu = true;
                self.refresh();
            }
            Action::TickEntries => {
                self.close_menu();
                self.set_ticking(true);
            }
            Action::NewFolder | Action::NewFile => {
                self.close_menu();
                self.state.new_name.clear();
                self.state.layer = Layer::Letters;
                self.open(if action == Action::NewFolder { Screen::NewFolder } else { Screen::NewFile });
            }
            Action::TickEntry(i) => {
                let Some(name) = self.state.files.entries.as_ref().ok().and_then(|e| e.get(i)).map(|e| e.name.clone()) else {
                    return Vec::new();
                };
                let Some(ticked) = self.state.ticked.as_mut() else { return Vec::new() };
                if !ticked.remove(&name) {
                    ticked.insert(name);
                }
                self.refresh();
            }
            Action::TickAll => {
                let (Ok(entries), Some(ticked)) = (&self.state.files.entries, self.state.ticked.as_mut()) else {
                    return Vec::new();
                };
                if ticked.len() == entries.len() {
                    ticked.clear();
                } else {
                    ticked.extend(entries.iter().map(|e| e.name.clone()));
                }
                self.refresh();
            }
            Action::PickTicked(op) => {
                let paths = self.ticked_paths();
                if paths.is_empty() {
                    self.say(l.pick(texts::toast::CHOOSE_ENTRIES), now);
                } else {
                    self.state.clip = Some(Clip { op, paths });
                    self.set_ticking(false);
                }
            }
            Action::DeleteTicked => {
                if self.ticked_paths().is_empty() {
                    self.say(l.pick(texts::toast::CHOOSE_ENTRIES), now);
                } else {
                    self.state.confirm = 0.0;
                    self.open(Screen::DeleteEntries);
                }
            }
            Action::Paste => {
                let Some(clip) = self.state.clip.clone() else { return Vec::new() };
                let folder = std::path::Path::new(&self.state.files.path);
                let named = |path: &String| file_name(path).unwrap_or_else(|| path.clone());
                let staying = clip.op == FileOp::Move && clip.paths.iter().all(|p| std::path::Path::new(p).parent() == Some(folder));
                if let Some(around) = clip.paths.iter().find(|p| folder.starts_with(p)) {
                    self.say(&texts::toast::inside_itself(l, named(around)), now);
                } else if let (true, [one]) = (staying, &clip.paths[..]) {
                    self.say(&texts::toast::already_there(l, named(one)), now);
                } else if staying {
                    self.say(l.pick(texts::toast::ALL_ALREADY_THERE), now);
                } else {
                    return vec![Effect::Paste { op: clip.op, paths: clip.paths, into: self.state.files.path.clone(), clash: None }];
                }
            }
            Action::Unpick => {
                self.state.clip = None;
                self.refresh();
            }
            Action::RenameEntry => {
                let Some(file) = self.state.file.as_ref() else { return Vec::new() };
                self.state.new_name = file.name.as_str().into();
                self.state.layer = Layer::Letters;
                self.open(Screen::Rename);
            }
            Action::EditEntry => {
                if self.state.file.is_none() {
                    return Vec::new();
                }
                return vec![Effect::OpenText(self.entry_path())];
            }
            Action::InstallEntry => {
                let Some(file) = self.state.file.as_ref() else { return Vec::new() };
                let size = file.size;
                return self.install_opened(self.entry_path(), size, now);
            }
            Action::SaveText | Action::LeaveEditor { save: true } => {
                let Some(ed) = self.state.editor.as_ref() else { return Vec::new() };
                self.leaving_saved = action != Action::SaveText;
                return vec![Effect::SaveText { path: ed.path.clone(), bytes: ed.bytes() }];
            }
            Action::LeaveEditor { save: false } => self.leave_editor(),
            Action::OpenPermissions => self.open(Screen::Permissions),
            Action::ModeBit(bit) => {
                let Some(file) = self.state.file.as_ref() else { return Vec::new() };
                let mode = file.mode;
                return vec![Effect::SetMode { path: self.entry_path(), mode: (mode ^ bit) & 0o7777 }];
            }
            Action::AskDelete => {
                self.state.asking_delete = true;
                self.state.confirm = 0.0;
                self.refresh();
            }
            Action::Resolve(choice) => {
                let Some(Clash { clip, into, taken, .. }) = self.state.clash.take() else { return Vec::new() };
                self.leave(true);
                self.stack.pop();
                self.settle_page();
                self.refresh();
                if choice == ClashChoice::Skip && taken.len() == clip.paths.len() {
                    self.state.clip = None;
                    return Vec::new();
                }
                return vec![Effect::Paste { op: clip.op, paths: clip.paths, into, clash: Some(choice) }];
            }
            Action::StopJob => {
                let Some(job) = self.state.job.as_mut() else { return Vec::new() };
                if job.outcome.is_none() && !job.stopping {
                    job.stopping = true;
                    self.refresh();
                    return vec![Effect::StopJob];
                }
            }
            Action::StopRelabel => {
                let Some(job) = self.state.relabel.as_mut() else { return Vec::new() };
                if job.outcome.is_none() && !job.stopping {
                    job.stopping = true;
                    self.refresh();
                    return vec![Effect::StopRelabel];
                }
            }
            Action::OpenFilesystem(k) => {
                self.state.fs_chosen = k;
                self.state.fs_action = FsAction::Repair;
                self.open(Screen::Filesystem);
            }
            Action::ChooseFs(choice) => {
                let Some(row) = self.fs_row() else { return Vec::new() };
                let action = match choice {
                    FsChoice::Repair => FsAction::Repair,
                    FsChoice::Remake(k) => {
                        let Some(fs) = row.others.get(k) else { return Vec::new() };
                        FsAction::Remake(fs.clone())
                    }
                };
                self.state.fs_action = action;
                self.refresh();
            }
            Action::ScreenOff(k) => {
                self.state.screen_off = k;
                self.refresh();
            }
            Action::TimeZone(k) => {
                self.state.time_zone = k;
                self.state.follow_system_zone = false;
                self.refresh();
            }
            Action::Language(l) => {
                self.state.lang = l;
                self.state.language_chosen = true;
                self.refresh();
            }
            Action::BackupPart(k) => {
                self.state.backup[k].toggle();
                self.refresh();
            }
            Action::BackupTo(place) => {
                self.state.backup_to = place;
                self.refresh();
            }
            Action::OpenBackup(i) => {
                let Some(entry) = self.state.backups.get(i).cloned() else { return Vec::new() };
                let parts = entry.held.as_ref().map_or([false; 5], |h| h.parts);
                self.state.restore = Some((entry, parts));
                self.state.asking_delete = false;
                self.open(Screen::RestoreBackup);
            }
            Action::RestorePart(k) => {
                let Some((_, parts)) = self.state.restore.as_mut() else { return Vec::new() };
                if let Some(p) = parts.get_mut(k) {
                    p.toggle();
                    self.refresh();
                }
            }
            Action::NameBackup(field) => self.name_backup(field),
            Action::TypeIntoBackup(field) => {
                let Some(naming) = self.state.naming.as_mut() else { return Vec::new() };
                if naming.field != field {
                    naming.field = field;
                    self.refresh();
                }
            }
            Action::StopBackup => {
                let Some(job) = self.state.backup_job.as_mut() else { return Vec::new() };
                if job.outcome.is_none() && !job.stopping {
                    job.stopping = true;
                    self.refresh();
                    return vec![Effect::StopBackup];
                }
            }
            Action::LogPart(k) => {
                self.state.logs[k].toggle();
                self.refresh();
            }
            Action::LogsTo(k) => {
                self.state.logs_to = k;
                self.refresh();
            }
            Action::ExportLogs => {
                let (logs, storage) = (self.state.logs_chosen(), self.state.logs_to == 1);
                if logs.is_empty() {
                    self.say(l.pick(texts::toast::CHOOSE_LOGS), now);
                } else if storage && !self.state.data.storage_open() {
                    self.say(l.pick(DECRYPT_FIRST), now);
                } else {
                    return vec![Effect::ExportLogs { logs, storage }];
                }
            }
            Action::PickSlot(slot) => {
                self.state.next_slot = Some(slot);
                self.refresh();
            }
            Action::Type(_) if self.screen() == Screen::Decrypt && !self.lock_takes() => {}
            Action::Type(cap) if self.screen() == Screen::Terminal => return self.term_typed(cap),
            Action::Type(cap) if self.screen() == Screen::Editor => self.edit_typed(cap),
            Action::Type(cap) => return self.type_key(cap, now),
            Action::Edit(part) => self.edit_part(part, now),
            Action::TermKey(key) => {
                let Some(term) = self.term.as_mut() else { return Vec::new() };
                let bytes = term.key(key);
                let running = term.running;
                self.refresh();
                if running && !bytes.is_empty() {
                    return vec![Effect::TermInput(bytes)];
                }
            }
            Action::ClearSearch => {
                self.state.search.clear();
                self.edits += 1;
                self.refresh();
            }
            Action::OpenEntry(i) => {
                let Some(entry) = self.state.files.entries.as_ref().ok().and_then(|e| e.get(i)).cloned() else {
                    return Vec::new();
                };
                match entry.kind {
                    FileKind::Folder { .. } | FileKind::Link { folder: true, .. } => {
                        let scroll = self.top().1;
                        self.state.files.leave(scroll);
                        return vec![Effect::ReadDir(self.state.files.inside(&entry.name))];
                    }
                    FileKind::File if matches!(files::file_type(&entry.name), FileType::Text | FileType::Code) => {
                        return vec![Effect::OpenText(self.state.files.inside(&entry.name))];
                    }
                    _ if installs(&entry) => {
                        let path = self.state.files.inside(&entry.name);
                        return self.install_opened(path, entry.size, now);
                    }
                    FileKind::File | FileKind::Link { folder: false, .. } | FileKind::Special => {
                        self.state.file = Some(entry);
                        self.open(Screen::FileInfo);
                    }
                }
            }
            Action::TerminalHere => {
                let folder = self.state.files.path.clone();
                let running = self.term.as_ref().is_some_and(|term| term.running);
                self.open(Screen::Terminal);
                self.state.layer = Layer::Letters;
                if running {
                    return vec![Effect::ShellTo(folder)];
                }
                self.shell_folder = folder.clone();
                return vec![Effect::StartShell(folder)];
            }
            Action::ChooseEntry(i) => {
                let screen = self.screen();
                let Screen::Choose(place) = screen else { return Vec::new() };
                let folder = self.state.folder(screen);
                let Some(entry) = folder.entries.as_ref().ok().and_then(|e| e.get(i)).cloned() else {
                    return Vec::new();
                };
                let path = folder.inside(&entry.name);
                match entry.kind {
                    FileKind::Folder { .. } | FileKind::Link { folder: true, .. } => {
                        let scroll = self.top().1;
                        self.state.folder_mut(screen).leave(scroll);
                        return vec![Effect::ReadPlace(place, path)];
                    }
                    FileKind::File | FileKind::Link { folder: false, .. } => return self.install_file(place, path, entry.size, now),
                    FileKind::Special => return Vec::new(),
                }
            }
            Action::OpenAncestor(depth) => {
                let screen = self.screen();
                if let Some(path) = self.state.folder(screen).ancestor(depth) {
                    return vec![match screen {
                        Screen::Choose(place) => Effect::ReadPlace(place, path),
                        _ => Effect::ReadDir(path),
                    }];
                }
            }
            Action::JoinNetwork(i) => {
                let Some(w) = self.state.wlan.as_ref() else { return Vec::new() };
                let Some(network) = w.networks.get(i).cloned() else { return Vec::new() };
                if w.joined.as_ref().is_some_and(|j| j.ssid == network.ssid) {
                    return self.act(Action::OpenJoined, now);
                }
                let kept = self.state.saved.of(&network).map(|n| n.password.clone());
                match (network.security, kept) {
                    (Security::Wep, _) => self.say(l.pick(texts::toast::WEP_UNSUPPORTED), now),
                    (Security::Enterprise, _) => self.say(l.pick(texts::toast::ENTERPRISE_UNSUPPORTED), now),
                    (_, Some(password)) => return vec![self.join_wlan(network.ssid, network.name, network.security, password, true)],
                    (s, None) if s.password() => self.ask_password(network),
                    (_, None) => return vec![self.join_wlan(network.ssid, network.name, network.security, Secret::default(), false)],
                }
            }
            Action::NetworkDetails(i) => {
                let Some(w) = self.state.wlan.as_ref() else { return Vec::new() };
                let Some(network) = w.networks.get(i).cloned() else { return Vec::new() };
                self.state.details = Some(network);
                self.open(Screen::WlanNetwork);
            }
            Action::SavedDetails(i) => {
                let Some(kept) = self.state.saved.all().get(i) else { return Vec::new() };
                self.state.details =
                    Some(Network { ssid: kept.ssid.clone(), name: kept.name(), signal: 0, frequency: 0, bands: Default::default(), security: kept.security });
                self.open(Screen::WlanNetwork);
            }
            Action::OpenJoined | Action::JoinedDetails => {
                let Some(w) = self.state.wlan.as_ref() else { return Vec::new() };
                let Some(j) = w.joined.clone() else { return Vec::new() };
                let found = w.networks.iter().find(|n| n.ssid == j.ssid).cloned();
                let network = found.unwrap_or(Network {
                    ssid: j.ssid,
                    name: j.name,
                    signal: 0,
                    frequency: 0,
                    bands: Default::default(),
                    security: j.security,
                });
                if action == Action::OpenJoined && j.stage == Joining::WrongPassword {
                    self.ask_password(network);
                } else {
                    self.state.details = Some(network);
                    self.open(Screen::WlanNetwork);
                }
            }
            Action::LeaveNetwork => {
                let Some(w) = self.state.wlan.as_ref() else { return Vec::new() };
                let Some(ssid) = w.joined.as_ref().map(|j| j.ssid.clone()) else { return Vec::new() };
                if !self.state.left.contains(&ssid) {
                    self.state.left.push(ssid);
                }
                self.state.asked_join = None;
                let mut fx = self.back(now);
                fx.push(Effect::LeaveWlan);
                return fx;
            }
            Action::ForgetNetwork => {
                let (Some(details), Some(w)) = (self.state.details.as_ref(), self.state.wlan.as_ref()) else {
                    return Vec::new();
                };
                let ssid = details.ssid.clone();
                let joined = w.joined.as_ref().is_some_and(|j| j.ssid == ssid);
                self.state.saved.forget(&ssid);
                self.state.left.retain(|left| *left != ssid);
                let mut fx = self.back(now);
                if joined {
                    self.state.asked_join = None;
                    fx.push(Effect::LeaveWlan);
                }
                return fx;
            }
            Action::Rescan => return vec![Effect::ScanWlan],
            Action::AddNetwork => {
                self.state.adding = Some(Adding { name: Line::default(), security: Security::Open, field: Field::Name, choosing: false });
                self.state.password.clear();
                self.state.show_password = false;
                self.state.layer = Layer::Letters;
                self.open(Screen::WlanAdd);
            }
            Action::TypeInto(field) => {
                let Some(a) = self.state.adding.as_mut() else { return Vec::new() };
                if a.field != field {
                    a.field = field;
                    self.refresh();
                }
            }
            Action::ChooseSecurity => {
                let Some(a) = self.state.adding.as_mut() else { return Vec::new() };
                a.choosing = true;
                self.row_press = None;
                self.row_art = None;
                self.refresh();
            }
            Action::PickSecurity(security) => {
                let Some(a) = self.state.adding.as_mut() else { return Vec::new() };
                a.security = security;
                a.choosing = false;
                if !security.password() {
                    a.field = Field::Name;
                }
                self.refresh();
            }
            Action::Caret => {}
            Action::CloseChoices => {
                let Some(a) = self.state.adding.as_mut() else { return Vec::new() };
                a.choosing = false;
                self.refresh();
            }
            Action::CheckUpdate => {
                if !self.state.online() {
                    if self.state.offers(Screen::Wlan) {
                        self.open(Screen::Wlan);
                        return self.arrive_at(Screen::Wlan);
                    }
                    self.say(l.pick(texts::update::WLAN_FIRST), now);
                    return Vec::new();
                }
                if self.state.check != Check::Asking {
                    self.state.check = Check::Asking;
                    self.refresh();
                    return vec![Effect::CheckUpdate];
                }
            }
            Action::Download => {
                let Some(release) = self.state.newest().cloned() else { return Vec::new() };
                if !self.state.data.storage_open() {
                    self.open(Screen::Decrypt);
                    return self.arrive_at(Screen::Decrypt);
                }
                if !self.state.online() {
                    if self.state.offers(Screen::Wlan) {
                        self.open(Screen::Wlan);
                        return self.arrive_at(Screen::Wlan);
                    }
                    self.say(l.pick(texts::update::WLAN_FIRST), now);
                    return Vec::new();
                }
                if !self.state.downloading() {
                    self.state.download = Some(DownloadJob { progress: None, rate: 0, waiting: false, outcome: None, stopping: false });
                    self.refresh();
                    return vec![Effect::Download(release)];
                }
            }
            Action::StopDownload => {
                let Some(job) = self.state.download.as_mut() else { return Vec::new() };
                if job.outcome.is_none() && !job.stopping {
                    job.stopping = true;
                    self.refresh();
                    return vec![Effect::StopDownload];
                }
            }
            Action::InstallDownloaded => {
                let Some(name) = self.state.newest().map(|r| r.name.clone()) else { return Vec::new() };
                let Have::Whole(size) = self.state.have else { return Vec::new() };
                return self.install_file(Place::Storage, format!("{DOWNLOADS}/{name}"), size, now);
            }
            Action::CheckSkyward => {
                if !self.state.online() {
                    if self.state.offers(Screen::Wlan) {
                        self.open(Screen::Wlan);
                        return self.arrive_at(Screen::Wlan);
                    }
                    self.say(l.pick(texts::update::WLAN_FIRST), now);
                    return Vec::new();
                }
                if self.state.skyward_check != SkywardCheck::Asking {
                    self.state.skyward_check = SkywardCheck::Asking;
                    self.refresh();
                    return vec![Effect::CheckSkyward];
                }
            }
            Action::UpdateSkyward => {
                let Some(build) = self.state.skyward_newest().and_then(|n| n.build.clone()) else {
                    return Vec::new();
                };
                if !self.state.online() {
                    if self.state.offers(Screen::Wlan) {
                        self.open(Screen::Wlan);
                        return self.arrive_at(Screen::Wlan);
                    }
                    self.say(l.pick(texts::update::WLAN_FIRST), now);
                    return Vec::new();
                }
                if !matches!(self.state.install, Install::Idle | Install::Finished { .. }) {
                    self.say(l.pick(INSTALL_UNFINISHED), now);
                    return Vec::new();
                }
                if !self.state.updating_skyward() {
                    self.state.skyward_job = Some(SkywardJob { stage: None, rate: 0, waiting: false, outcome: None, stopping: false });
                    self.refresh();
                    return vec![Effect::UpdateSkyward(build)];
                }
            }
            Action::StopSkywardUpdate => {
                let Some(job) = self.state.skyward_job.as_mut() else { return Vec::new() };
                if job.outcome.is_none() && !job.stopping && !matches!(job.stage, Some(SkywardStage::Write { .. })) {
                    job.stopping = true;
                    self.refresh();
                    return vec![Effect::StopSkywardUpdate];
                }
            }
            Action::Unavailable(text) => self.say(text, now),
        }
        Vec::new()
    }

    pub(super) fn typing(&mut self) -> Option<&mut Line> {
        Some(match self.screen() {
            Screen::Search => &mut self.state.search,
            Screen::Editor => return self.state.editor.as_mut().and_then(Editor::bar_field),
            Screen::Rename | Screen::NewFolder | Screen::NewFile => &mut self.state.new_name,
            Screen::WlanPassword => &mut self.state.password,
            Screen::WlanAdd => {
                let a = self.state.adding.as_mut().expect("the page adds a network");
                match a.field {
                    Field::Name => &mut a.name,
                    Field::Password => &mut self.state.password,
                }
            }
            Screen::BackupName => {
                let naming = self.state.naming.as_mut().expect("the page names a backup");
                match naming.field {
                    BackupField::Name => &mut naming.name,
                    BackupField::Note => &mut naming.note,
                }
            }
            _ => return None,
        })
    }

    fn typed(&mut self, ch: Option<char>) {
        if self.screen() == Screen::Decrypt {
            match ch {
                Some(ch) => self.state.code.push(ch),
                None => {
                    self.state.code.pop();
                }
            }
        } else {
            let field = self.typing().expect("the keyboard types into a field");
            match ch {
                Some(ch) => field.insert(ch),
                None => {
                    field.backspace();
                }
            }
        }
        self.edits += 1;
    }

    fn type_key(&mut self, cap: Cap, now: u64) -> Vec<Effect> {
        let (l, layer) = (self.state.lang, self.state.layer);
        if self.screen() == Screen::Decrypt {
            self.entering();
        }
        match cap {
            Cap::Char(ch) => {
                let shifted = self.state.layer == Layer::Shifted;
                self.typed(Some(if shifted { ch.to_ascii_uppercase() } else { ch }));
                if shifted {
                    self.state.layer = Layer::Letters;
                }
            }
            Cap::Space => self.typed(Some(' ')),
            Cap::Backspace => self.typed(None),
            Cap::Shift => {
                self.state.layer = if self.state.layer == Layer::Shifted { Layer::Letters } else { Layer::Shifted };
            }
            Cap::Show(layer) => self.state.layer = layer,
            Cap::Enter => match self.screen() {
                Screen::Search => {
                    if let Some(first) = search::find_on(&self.state.search, l, |screen| self.state.offers(screen)).first() {
                        return self.act(Action::Open(first.screen), now);
                    }
                }
                Screen::Decrypt if self.state.code.is_empty() => self.say(l.pick(texts::toast::ENTER_LOCK), now),
                Screen::Decrypt => {
                    let code = std::mem::take(&mut self.state.code);
                    return self.unlock(code);
                }
                Screen::Rename => {
                    let name = self.state.new_name.to_string();
                    let current = &self.state.file.as_ref().expect("the file page shows an entry").name;
                    let taken = self.state.files.entries.as_ref().is_ok_and(|entries| entries.iter().any(|e| e.name == name));
                    match name.as_str() {
                        "" => self.say(l.pick(texts::toast::ENTER_NAME), now),
                        "." | ".." => self.say(l.pick(texts::toast::NAME_DOTS), now),
                        _ if name.contains('/') => self.say(l.pick(texts::toast::NAME_SLASH), now),
                        _ if name == *current => return self.back(now),
                        _ if taken => self.say_taken(now),
                        _ => return vec![Effect::Rename { path: self.entry_path(), name }],
                    }
                }
                screen @ (Screen::NewFolder | Screen::NewFile) => {
                    let name = self.state.new_name.to_string();
                    let taken = self.state.files.entries.as_ref().is_ok_and(|entries| entries.iter().any(|e| e.name == name));
                    let into = self.state.files.path.clone();
                    match name.as_str() {
                        "" => self.say(l.pick(texts::toast::ENTER_NAME), now),
                        "." | ".." => self.say(l.pick(texts::toast::NAME_DOTS), now),
                        _ if name.contains('/') => self.say(l.pick(texts::toast::NAME_SLASH), now),
                        _ if taken => self.say_taken(now),
                        _ if screen == Screen::NewFolder => return vec![Effect::MakeFolder { into, name }],
                        _ => return vec![Effect::MakeFile { into, name }],
                    }
                }
                Screen::BackupName => return self.backup_name_typed(now),
                Screen::WlanPassword => {
                    let network = self.state.joining.clone().expect("the password page is for a network");
                    match refused(l, network.security, &self.state.password) {
                        Some(why) => self.say(why, now),
                        None => {
                            let password = Secret(self.state.password.take());
                            let mut fx = self.back(now);
                            fx.push(self.join_wlan(network.ssid, network.name, network.security, password, false));
                            return fx;
                        }
                    }
                }
                Screen::WlanAdd => {
                    let a = self.state.adding.as_mut().expect("the page adds a network");
                    let (field, why) = match a.name.len() {
                        0 => (Field::Name, Some(l.pick(texts::toast::ENTER_NETWORK_NAME).to_string())),
                        n if n > SSID_MAX => (Field::Name, Some(texts::toast::network_name_long(l, SSID_MAX))),
                        _ if a.security.password() => (Field::Password, refused(l, a.security, &self.state.password).map(str::to_string)),
                        _ => (Field::Name, None),
                    };
                    match why {
                        Some(why) => {
                            if a.field != field {
                                a.field = field;
                                self.refresh();
                            }
                            self.say(&why, now)
                        }
                        None => {
                            let (name, security) = (a.name.to_string(), a.security);
                            let password = match security.password() {
                                true => Secret(self.state.password.take()),
                                false => Secret::default(),
                            };
                            let mut fx = self.back(now);
                            fx.push(self.join_wlan(name.clone().into_bytes(), name, security, password, false));
                            return fx;
                        }
                    }
                }
                other => unreachable!("{other:?} shows no keyboard"),
            },
        }
        if matches!(cap, Cap::Char(_) | Cap::Space | Cap::Backspace) && self.state.layer == layer {
            let t = self.theme();
            self.refresh_rows(0, (t.m.h as f32 - widgets::keyboard_height(&t)).floor() as u32);
        } else {
            self.refresh();
        }
        Vec::new()
    }

    pub(super) fn confirmed(&mut self, which: Confirm, now: u64) -> Vec<Effect> {
        let (l, mut fx) = (self.state.lang, Vec::new());
        match which {
            Confirm::Reboot | Confirm::Edl => {
                let target = TARGETS[self.state.reboot];
                if reboot_confirm(target) == which {
                    fx.push(Effect::Reboot(target));
                }
            }
            Confirm::FormatData => {
                self.state.pending_requests.push(RuntimeRequest::FormatData);
                self.refresh();
            }
            Confirm::Wipe => {
                let chosen: Vec<Wipe> = WIPES.iter().zip(self.state.wipe).filter(|(_, on)| *on).map(|(&w, _)| w).collect();
                match chosen.is_empty() {
                    true => self.say(l.pick(texts::toast::CHOOSE_WIPE), now),
                    false => fx.push(Effect::Wipe(chosen)),
                }
            }
            Confirm::Install | Confirm::InstallWipe => {
                if let Install::Confirming { version, .. } = &self.state.install {
                    self.state.install = Install::Updating { version: version.clone(), stage: None, overwriting: false };
                    fx.push(Effect::Install);
                    self.refresh();
                }
            }
            Confirm::PatchKsu => {
                if self.state.ksu_patching {
                    self.say(
                        l.among("正在修补引导分区，请等待完成", "正在修補引導分區，請等待完成", "Patching boot partition; please wait"),
                        now,
                    );
                } else if !self.state.ksu_builtin_ready && self.state.ksu_detected_lkm.is_none() {
                    self.say(
                        l.among("未检测到内置 KernelSU 模块", "未偵測到內建 KernelSU 模組", "Built-in KernelSU module not found"),
                        now,
                    );
                } else {
                    let slot_b = self.state.ksu_slot_b;
                    self.state.ksu_result = None;
                    self.state.pending_requests.push(RuntimeRequest::InstallKsuLkm { slot_b });
                    self.refresh();
                }
            }
            Confirm::RunScript => {
                if self.state.install == Install::ConfirmingScript {
                    self.state.install = Install::Scripting { stage: None, running: false };
                    fx.push(Effect::Install);
                    self.refresh();
                }
            }
            Confirm::Backup => {
                let s = &self.state;
                let any_fstab = s.fstab_partitions.iter().any(|p| p.selected);
                let fstab_needs_data = s.fstab_partitions.iter().any(|p| p.selected && p.is_userdata);
                let refused = if !s.backup.contains(&true) && !any_fstab {
                    Some(texts::toast::CHOOSE_BACKUP)
                } else if (s.backup[DATA_PART] || s.backup[MEDIA_PART] || fstab_needs_data) && s.data != Data::Open {
                    Some(texts::toast::DECRYPT_TO_BACK_UP)
                } else if s.place_open(s.backup_to) {
                    None
                } else {
                    Some(match (s.backup_to, &s.usb_drive) {
                        (Place::Storage, _) if s.data == Data::Erased => DATA_ERASED,
                        (Place::Storage, _) => DECRYPT_FIRST,
                        (Place::UsbDrive, Some(UsbDrive::Unreadable(_))) => USB_DRIVE_UNREADABLE,
                        (Place::UsbDrive, _) => USB_DRIVE_WANTED,
                    })
                };
                let (name, note) = (s.backup_name.clone(), s.backup_note.clone());
                let backup = Effect::Backup { parts: s.backup, place: s.backup_to, compress: s.compress, verify: s.verify, name, note };
                match refused {
                    Some(why) => self.say(l.pick(why), now),
                    None => fx.push(backup),
                }
            }
            Confirm::Restore => {
                let Some((entry, parts)) = self.state.restore.as_ref() else { return fx };
                let restore = Effect::Restore { place: entry.place, name: entry.name.clone(), parts: *parts };
                let files = parts[DATA_PART] || parts[MEDIA_PART];
                if !parts.contains(&true) {
                    self.say(l.pick(texts::toast::CHOOSE_RESTORE), now);
                } else if files && self.state.data == Data::Erased {
                    self.say(l.pick(texts::toast::RESTORE_ONCE_MADE), now);
                } else if files && self.state.data != Data::Open {
                    self.say(l.pick(texts::toast::DECRYPT_TO_RESTORE), now);
                } else {
                    fx.push(restore);
                }
            }
            Confirm::DeleteBackup => {
                let (entry, _) = self.state.restore.as_ref().expect("the restore page shows a backup");
                fx.push(Effect::DeleteBackup { place: entry.place, name: entry.name.clone() });
            }
            Confirm::Slot => match (&self.state.boot_slots, self.state.next_slot) {
                (Some(Ok(slots)), Some(pick)) if pick != slots.active => fx.push(Effect::SetSlot(pick)),
                (Some(Ok(slots)), _) => self.say(&texts::toast::slot_already_next(l, slots.active.letter()), now),
                _ => self.say(l.pick(texts::slot::UNREADABLE), now),
            },
            Confirm::FactoryReset => {
                if let (Some(keep), false) = (self.state.reset_keep, self.reset_waits(now)) {
                    fx.push(Effect::FactoryReset { keep, systems: self.state.keeps_systems() });
                }
            }
            Confirm::RetireEmpty => {
                if self.state.can_retire && self.state.update == Standing::Writing {
                    self.state.can_retire = false;
                    self.refresh();
                    fx.push(Effect::RetireEmpty);
                }
            }
            Confirm::Merge => {
                if self.state.update == Standing::Waiting {
                    self.state.update = Standing::Merging(0.0);
                    self.refresh();
                    fx.push(Effect::Merge);
                }
            }
            Confirm::DeleteEntry => fx.push(Effect::Delete(vec![self.entry_path()])),
            Confirm::DeleteEntries => fx.push(Effect::Delete(self.ticked_paths())),
            Confirm::Relabel => match self.state.data {
                Data::Open | Data::Locked { .. } => fx.push(Effect::Relabel),
                Data::Opening => self.say(l.pick(DATA_OPENING), now),
                Data::Erased => self.say(l.pick(DATA_ERASED), now),
                Data::Closed | Data::Failed(_) => self.say(l.pick(texts::toast::OPEN_DATA_FIRST), now),
            },
            Confirm::Filesystem => {
                let row = self.fs_row().expect("the page of a partition shows one that was read");
                let data = row.name == DATA_PARTITION;
                match (&self.state.fs_action, &self.state.data) {
                    (_, Data::Opening) if data => self.say(l.pick(DATA_OPENING), now),
                    (FsAction::Repair, Data::Erased) if data => self.say(l.pick(DATA_ERASED), now),
                    (action, _) => fx.push(Effect::Filesystem { name: row.name.clone(), action: action.clone() }),
                }
            }
            Confirm::Flash => {
                if let Install::Choosing(choice) = &self.state.install
                    && let Some(FlashTarget { name, place, .. }) = choice.chosen().cloned()
                {
                    fx.push(Effect::Flash { partition: name.clone(), place, pick: choice.pick });
                    self.state.install = Install::Flashing { partition: name, stage: None };
                    self.refresh();
                }
            }
            Confirm::SwitchSystem => {
                if let (Some(Ok(systems)), Some(pick)) = (&self.state.systems, self.state.system_pick)
                    && pick != starting(systems)
                {
                    fx.push(Effect::SwitchSystem(pick));
                    self.state.systems_work = Some(SystemsWork::Switching(pick));
                    self.state.system_pick = None;
                    self.refresh();
                }
            }
            Confirm::RemoveSystem => {
                fx.push(Effect::RemoveSystem);
                self.state.systems_work = Some(SystemsWork::Removing);
                self.state.asking_delete = false;
                self.state.system_pick = None;
                self.refresh();
            }
            Confirm::InstallSystem => {
                if let Install::SystemChoosing(choice) = &self.state.install {
                    fx.push(Effect::InstallSystem { size: choice.sizes[choice.size] });
                    self.state.install = Install::Systeming { name: choice.name.clone(), stage: None };
                    self.refresh();
                }
            }
        }
        fx
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::testing::*;

    #[test]
    fn search_finds_by_pinyin_typed_on_its_own_keyboard() {
        let (f, i) = (fonts(), info());
        let mut app = opened(Screen::Search, &f, &i);
        type_text(&mut app, &f, &i, "bf");
        assert_eq!(app.state.search, "bf");
        let opens: Vec<Action> = app.frame(&f, &i).hits.iter().map(|h| h.action).filter(|a| matches!(a, Action::Open(_))).collect();
        assert_eq!(opens, [Action::Open(Screen::Backup)]);
        tap(&mut app, &f, &i, Action::Type(Cap::Backspace));
        assert_eq!(app.state.search, "b");
        tap(&mut app, &f, &i, Action::ClearSearch);
        assert_eq!(app.state.search, "");
        type_text(&mut app, &f, &i, "xpsj");
        tap(&mut app, &f, &i, Action::Type(Cap::Enter));
        assert_eq!(app.screen(), Screen::ScreenOff, "return opens the first result");
        app.key(Key::Back, 0);
        assert_eq!(app.screen(), Screen::Search);
    }

    #[test]
    fn shift_makes_one_capital_and_the_layers_switch() {
        let (f, i) = (fonts(), info());
        let mut app = opened(Screen::Search, &f, &i);
        tap(&mut app, &f, &i, Action::Type(Cap::Shift));
        type_text(&mut app, &f, &i, "ab");
        assert_eq!(app.state.search, "Ab");
        tap(&mut app, &f, &i, Action::Type(Cap::Show(Layer::Digits)));
        type_text(&mut app, &f, &i, "1");
        tap(&mut app, &f, &i, Action::Type(Cap::Show(Layer::Symbols)));
        type_text(&mut app, &f, &i, "|");
        tap(&mut app, &f, &i, Action::Type(Cap::Space));
        assert_eq!(app.state.search, "Ab1| ");
        tap(&mut app, &f, &i, Action::Type(Cap::Show(Layer::Letters)));
        assert_eq!(app.state.layer, Layer::Letters);
    }

    #[test]
    fn a_key_shows_held_down_while_touched() {
        let (f, i) = (fonts(), info());
        let mut app = opened(Screen::Search, &f, &i);
        let (x, y) = spot(&mut app, &f, &i, Action::Type(Cap::Char('q')));
        app.touch(Touch::Down(0, x, y), &f, 0);
        assert_eq!(app.state.keys_held(), [Cap::Char('q')]);
        app.touch(Touch::Up(0), &f, 0);
        assert_eq!(app.state.held, []);
        assert_eq!(app.state.search, "q");
    }
}
