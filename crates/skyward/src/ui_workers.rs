use super::*;
use crate::relabel;
use crate::runtime_logic::{
    format_manual_ksu_result, select_auto_ksu_slots, should_rebind_usb_gadget, summarize_auto_ksu,
    ActiveWorkers, AutoKsuSlotResult, TextLocale, UsbGadgetAction,
};
use skyward_crypto::refused::Refused;
use skyward_install::ksu::EnsureKsuOutcome;
use skyward_net::download::Failure;
use skyward_net::release::Unanswered;
use skyward_net::wlan::Power as WlanPower;
use skyward_ui::app::{
    BackupAt, DownloadEnd, FileOp, FileTask, FsAction, FstabBackupPart, ItemState, MountFailure,
    NotUnlocked, RenameRefused, RuntimeRequest, SkywardEnd, SkywardStage, Touch, DATA_OPENING,
    INSTALL_UNFINISHED,
};
use skyward_vab::Merge;
use std::collections::VecDeque;

pub(super) enum KsuOutcome {
    Manual(Result<(String, String), String>),
    Auto {
        results: Vec<AutoKsuSlotResult>,
        leave_after: bool,
    },
}

fn text_locale(lang: Lang) -> TextLocale {
    lang.among(TextLocale::Hans, TextLocale::Hant, TextLocale::En)
}

fn busy_work_message(lang: Lang) -> &'static str {
    lang.among(
        "当前有其他存储或刷入任务正在运行，请等待完成",
        "目前有其他儲存或刷入任務正在執行，請等待完成",
        "Another storage or flashing task is running; please wait",
    )
}

fn fd_hung_up(fd: std::os::fd::RawFd) -> bool {
    let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
    rc > 0 && (pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0
}

impl Pages<'_> {
    pub(super) fn installer_told(&mut self, now: u64) -> Result<()> {
        use skyward_install::{Event as Told, Outcome};
        let mut told = self.installer.as_ref().map(Installer::events).unwrap_or_default();
        if told.is_empty()
            && self.installer.as_ref().is_some_and(|i| fd_hung_up(i.fd()))
        {
            // Re-check once in case a terminal event raced with pipe close.
            told = self.installer.as_ref().map(Installer::events).unwrap_or_default();
            if told.is_empty() {
                let _ = skyward_sys::kmsg("installer worker terminated unexpectedly");
                self.installer = None;
                self.sideloading = false;
                self.app.install(
                    Told::Finished(Outcome::Failed(skyward_install::Failure::Error(
                        "installer worker terminated unexpectedly".into(),
                    ))),
                    now,
                );
                if matches!(self.request.work, Work::Sideload { .. } | Work::Update(_) | Work::Rescue) {
                    self.done_with_request()?;
                }
                return Ok(());
            }
        }
        for ev in told {
            let finished = matches!(ev, Told::Finished(_));
            let installed = matches!(ev, Told::Finished(Outcome::Installed { .. } | Outcome::Ran { .. }));
            let auto_ksu_candidates: Vec<skyward_vab::Slot> = match &ev {
                Told::Finished(Outcome::Installed { slot, .. }) => vec![*slot],
                Told::Finished(Outcome::Ran { .. }) => {
                    let target = read_slots().ok().map(|b| b.active).or(self.info.slot);
                    target.into_iter().collect()
                }
                Told::Finished(Outcome::Flashed { partition, slots })
                    if matches!(partition.as_str(), "init_boot" | "boot") =>
                {
                    if slots.is_empty() {
                        self.info.slot.into_iter().collect()
                    } else {
                        slots.clone()
                    }
                }
                _ => Vec::new(),
            };
            let wipe_after = matches!(ev, Told::Finished(Outcome::Installed { wipe: true, .. }));
            let script_cache = matches!(ev, Told::Finished(Outcome::Ran { wipe_cache: true, .. }));
            if matches!(ev, Told::Done(Outcome::SystemInstalled { .. }) | Told::Finished(Outcome::SystemInstalled { .. })) {
                self.systems_worker.as_mut().context("a second system went in on a phone that cannot hold one")?.send(systems::Task::Read);
            }
            eprintln!("install {ev:?}");
            match &ev {
                Told::Wipe => {
                    ensure!(self.eraser.is_none(), "erasing is under way already");
                    if withhold(&mut self.transfer, &mut self.app, now)? {
                        self.eraser = Some(rescue_wipe(&mut self.app)?);
                        self.rescue_erasing = true;
                    } else {
                        self.installer.as_ref().context("rescue asked for erasing")?.wiped(false);
                    }
                }
                Told::Reboot(target) => self.rescue_leaves = Some(rescue_target(target)),
                _ => {}
            }
            self.app.install(ev, now);
            if finished {
                self.installer = None;
                self.sideloading = false;
                refresh_ksu_meta(&mut self.app);
                refresh_fstab_ui_state(&mut self.app, self.info.slot);
                if matches!(self.request.work, Work::Sideload { .. } | Work::Update(_) | Work::Rescue) {
                    self.done_with_request()?;
                }
                let (leaves, cache_after) = match &self.request.work {
                    Work::Sideload { auto_reboot } => (*auto_reboot, script_cache),
                    Work::Update(update) => (installed, script_cache || (installed && update.wipe_cache)),
                    _ => (false, script_cache),
                };
                if cache_after && !self.app.state.cache_partition {
                    skyward_sys::kmsg("the install asked for the cache partition to be erased, and the phone has none")?;
                }
                let auto_ksu_slots = select_auto_ksu_slots(
                    self.app.state.auto_install_ksu,
                    skyward_install::ksu::builtin_lkm_ready(),
                    &auto_ksu_candidates,
                );
                let mut auto_ksu_started = false;
                if !auto_ksu_slots.is_empty()
                    && !wipe_after
                    && !(cache_after && self.app.state.cache_partition)
                    && self.rescue_leaves.is_none()
                    && self.ksu_worker.is_none()
                {
                    let leave_after = leaves;
                    self.app.state.auto_ksu_failed = false;
                    self.app.state.auto_ksu_note = Some(
                        self.app
                            .state
                            .lang
                            .among(
                                "正在后台自动修补 KernelSU…",
                                "正在背景自動修補 KernelSU…",
                                "Auto-patching KernelSU in background…",
                            )
                            .into(),
                    );
                    self.app.refresh();
                    match skyward_sys::worker::Worker::start("ksu-auto", move |teller| {
                        let mut results = Vec::new();
                        if let Err(e) = skyward_systems::install::ensure_installed() {
                            let why = format!("{e:#}");
                            for slot in auto_ksu_slots {
                                results.push(AutoKsuSlotResult::Failed { slot, err: why.clone() });
                            }
                        } else {
                            let by_name = Path::new(skyward_block::BY_NAME);
                            for slot in auto_ksu_slots {
                                match skyward_install::ksu::ensure_builtin_ksu_on_slot(by_name, slot) {
                                    Ok(EnsureKsuOutcome::AlreadyInstalled { partition }) => {
                                        results.push(AutoKsuSlotResult::AlreadyInstalled { partition });
                                    }
                                    Ok(EnsureKsuOutcome::Patched { partition, lkm }) => {
                                        results.push(AutoKsuSlotResult::Patched { partition, lkm });
                                    }
                                    Err(e) => {
                                        results.push(AutoKsuSlotResult::Failed { slot, err: format!("{e:#}") });
                                    }
                                }
                            }
                        }
                        teller.tell(KsuOutcome::Auto { results, leave_after });
                    }) {
                        Ok(w) => {
                            self.ksu_worker = Some(w);
                            auto_ksu_started = true;
                        }
                        Err(e) => {
                            let _ = skyward_sys::kmsg(&format!("auto-KSU worker did not start: {e:#}"));
                            self.app.state.auto_ksu_note = Some(
                                self.app
                                    .state
                                    .lang
                                    .among(
                                        "自动修补 KernelSU 启动失败",
                                        "自動修補 KernelSU 啟動失敗",
                                        "Auto-patch KernelSU failed to start",
                                    )
                                    .into(),
                            );
                            self.app.state.auto_ksu_failed = true;
                            self.app.refresh();
                        }
                    }
                }
                if !auto_ksu_started {
                    self.start_ksu_probe();
                    if wipe_after {
                        ensure!(self.eraser.is_none(), "erasing is under way already");
                        self.eraser = Some(factory_reset(&mut self.app, false, false, None)?);
                        self.erase_leaves = leaves;
                    } else if cache_after && self.app.state.cache_partition {
                        ensure!(self.eraser.is_none(), "erasing is under way already");
                        self.eraser = Some(parts_wipe(&mut self.app, vec![Step::Cache], &self.cfg.wipe.logs, false, None, false)?);
                        self.erase_leaves = leaves;
                    } else if leaves {
                        self.leave_at = Some(now + LEAVE_AFTER_MS);
                    }
                }
                if let Some((target, again)) = self.rescue_leaves.take() {
                    if again {
                        bcb::write(&self.misc, &bcb::Bcb { command: "boot-rescue".into(), args: Vec::new() })?;
                    }
                    power(target)?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn eraser_told(&mut self, now: u64) -> Result<()> {
        let told = self.eraser.as_ref().map(Eraser::events).unwrap_or_default();
        let mut erased = false;
        for ev in told {
            match ev {
                wipe::Event::At(_) | wipe::Event::Progress(..) if self.rescue_erasing => {}
                wipe::Event::Size(_) if self.rescue_erasing => {}
                wipe::Event::At(step) => self.app.erase_at(part(step)),
                wipe::Event::Size(bytes) => self.app.erase_size(bytes),
                wipe::Event::Progress(done, total) => self.app.erase_progress(done, total),
                wipe::Event::Ended(outcome) if self.rescue_erasing => {
                    let said = outcome.as_ref().map_or_else(wipe::said, |_| "done".to_string());
                    skyward_sys::kmsg(&format!("erasing for rescue ended: {said}"))?;
                    self.installer.as_ref().context("rescue waits for erasing to end")?.wiped(outcome.is_ok());
                    self.app.rescue_wiped(outcome.map_err(erase_stop), now);
                    if self.app.state.data == Data::Erased {
                        self.closed.clear();
                    }
                    self.rescue_erasing = false;
                    erased = true;
                }
                wipe::Event::Opened(opening) => {
                    if let Some(mounted) = &opening.mounted {
                        log_mounted(mounted)?;
                    }
                    self.closed = opening.closed;
                    show_closed(&mut self.app, &self.closed, now)?;
                    follow_system_zone(&mut self.app, kept_time_zone()?.as_deref(), &self.info)?;
                }
                wipe::Event::Ended(outcome) => {
                    let said = outcome.as_ref().map_or_else(wipe::said, |_| "done".to_string());
                    skyward_sys::kmsg(&format!("erasing ended: {said}"))?;
                    let done = outcome.is_ok();
                    self.app.erase_ended(outcome.map_err(erase_stop), now);
                    self.done_with_request()?;
                    if done && self.app.state.erase.reset {
                        bcb::clear(&self.misc)?;
                    }
                    if done && self.erase_leaves {
                        self.leave_at = Some(now + LEAVE_AFTER_MS);
                    }
                    if self.app.state.data == Data::Erased {
                        self.closed.clear();
                    }
                    erased = true;
                }
            }
        }
        if erased {
            self.eraser = None;
            self.metadata_remade()?;
        } else if self.eraser.as_ref().is_some_and(Eraser::ended) {
            let _ = skyward_sys::kmsg("eraser worker terminated unexpectedly");
            self.eraser = None;
            let stop = EraseStop::Failed(Part::Data, "eraser worker terminated unexpectedly".into());
            if self.rescue_erasing {
                if let Some(i) = self.installer.as_ref() {
                    i.wiped(false);
                }
                self.app.rescue_wiped(Err(stop), now);
                self.rescue_erasing = false;
            } else {
                self.app.erase_ended(Err(stop), now);
            }
            self.metadata_remade()?;
        }
        Ok(())
    }

    fn metadata_remade(&mut self) -> Result<()> {
        if !self.fastboot
            && let Err(e) = wipe::ensure_metadata_mounted_ro()
        {
            let _ = skyward_sys::kmsg(&format!("remount /metadata after format: {e:#}"));
        }
        self.keeper.remade();
        let kept = settings::read_networks()?;
        if kept == Kept::Nothing {
            skyward_sys::kmsg("the file of networks is gone, and the networks kept with it")?;
            self.app.set_saved(SavedNetworks::default());
        }
        self.networks = Keeper::new(&kept);
        Ok(())
    }

    pub(super) fn files_told(&mut self, now: u64) -> Result<()> {
        let told = self.worker.as_ref().map(filework::Worker::events).unwrap_or_default();
        let mut worked = false;
        for ev in told {
            match ev {
                filework::Event::Progress(p) => self.app.file_progress((p.bytes, p.total_bytes), (p.entries, p.total_entries), p.finished),
                filework::Event::Relabeling(_) => unreachable!("work on files gives no labels"),
                filework::Event::Ended(end) => {
                    self.app.file_job_ended(job_end(end), now);
                    worked = true;
                }
            }
        }
        if worked {
            self.worker = None;
            let folder = self.app.state.files.path.clone();
            list(&mut self.app, folder)?;
        } else if self.worker.as_ref().is_some_and(filework::Worker::ended) {
            let _ = skyward_sys::kmsg("file worker terminated unexpectedly");
            self.worker = None;
            self.app.file_job_ended(JobEnd::Failed("file worker terminated unexpectedly".into()), now);
        }
        Ok(())
    }

    pub(super) fn relabel_told(&mut self, now: u64) {
        let told = self.relabeler.as_ref().map(filework::Worker::events).unwrap_or_default();
        let mut relabeled = false;
        for ev in told {
            match ev {
                filework::Event::Relabeling(p) => self.app.relabel_progress(p.checked, p.total, p.changed),
                filework::Event::Progress(_) => unreachable!("relabeling moves no bytes"),
                filework::Event::Ended(end) => {
                    self.app.relabel_ended(job_end(end), now);
                    relabeled = true;
                }
            }
        }
        if relabeled {
            self.relabeler = None;
        } else if self.relabeler.as_ref().is_some_and(filework::Worker::ended) {
            let _ = skyward_sys::kmsg("relabel worker terminated unexpectedly");
            self.relabeler = None;
            self.app.relabel_ended(JobEnd::Failed("relabel worker terminated unexpectedly".into()), now);
        }
    }

    pub(super) fn parts_told(&mut self, now: u64) -> Result<()> {
        let told = self.part_worker.as_ref().map(partwork::Worker::events).unwrap_or_default();
        let mut parted = false;
        for ev in told {
            match ev {
                partwork::Event::Listed(names) => self.app.part_listed(names),
                partwork::Event::At(index) => self.app.part_at(index),
                partwork::Event::Ended(index, item, said) => {
                    skyward_sys::kmsg(&format!("partition work: item {index} ended as {item:?}"))?;
                    self.app.part_ended(index, item_end(item), &said);
                }
                partwork::Event::Done(done) => {
                    skyward_sys::kmsg(&format!("partition work ended: {done:?}"))?;
                    let work = self.app.state.part_work.as_ref().context("partition work shows on its page")?;
                    let whole = done.is_ok() && !work.items.iter().any(|(_, s)| matches!(s, ItemState::Ended(ItemEnd::Failed(_))));
                    let data = work.items.iter().any(|(name, _)| name == DATA_PARTITION);
                    let asked = work.asked;
                    if asked {
                        self.done_with_request()?;
                        if whole {
                            self.leave_at = Some(now + LEAVE_AFTER_MS);
                        }
                    }
                    if data {
                        self.closed.clear();
                    }
                    self.app.part_work_ended(done.map_err(part_stop), now);
                    parted = true;
                }
            }
        }
        if parted {
            self.part_worker = None;
            self.metadata_remade()?;
        } else if self.part_worker.as_ref().is_some_and(partwork::Worker::ended) {
            let _ = skyward_sys::kmsg("partition worker terminated unexpectedly");
            self.part_worker = None;
            self.app.part_work_ended(Err(PartStop::Failed("partition worker terminated unexpectedly".into())), now);
            self.metadata_remade()?;
        }
        Ok(())
    }

    pub(super) fn backup_told(&mut self, now: u64) {
        let told = self.backuper.as_ref().map(backup::Worker::events).unwrap_or_default();
        let mut backed = false;
        for ev in told {
            match ev {
                backup::Event::Plan(plan) => self.app.backup_plan(plan),
                backup::Event::At { item, done, of, checking } => self.app.backup_at(BackupAt { item, done, of, checking }),
                backup::Event::Ended(end) => {
                    self.app.backup_ended(backup_end(end), now);
                    backed = true;
                }
            }
        }
        if backed {
            self.backuper = None;
        } else if self.backuper.as_ref().is_some_and(backup::Worker::ended) {
            let _ = skyward_sys::kmsg("backup worker terminated unexpectedly");
            self.backuper = None;
            self.app.backup_ended(BackupEnd::Failed("backup worker terminated unexpectedly".into()), now);
        }
    }

    pub(super) fn refresh_merge(&mut self, follow: bool) -> Result<()> {
        self.app.state.can_retire = false;
        if self.fastboot || self.merger.is_some() {
            return Ok(());
        }
        let Some(slot) = self.info.slot else {
            self.app.state.update_source = None;
            self.app.set_update(Standing::Unknown);
            return Ok(());
        };
        let (standing, source) = display_update(slot);
        self.app.state.update_source = source;
        if !follow && standing == Standing::Writing {
            match self.empty_update(false) {
                Ok(()) => self.app.state.can_retire = true,
                Err(e) => { let _ = skyward_sys::kmsg(&format!("OTA record protected: {e:#}")); }
            }
        }
        if follow && matches!(standing, Standing::Merging(_)) {
            skyward_sys::kmsg("the update's merge goes on")?;
            self.merger = Some(merge::Merger::start(slot, false)?);
        }
        self.app.set_update(standing);
        self.app.refresh();
        Ok(())
    }

    pub(super) fn merge_told(&mut self, now: u64) -> Result<()> {
        let Some(m) = &self.merger else { return Ok(()) };
        let slot = self.info.slot.context("only an A/B phone merges an update")?;
        for ev in m.events() {
            match ev {
                merge::Event::Looked(look) => {
                    eprintln!("merge {look:?}");
                    let standing = match look {
                        Merge::Going(done) => Standing::Merging(done),
                        Merge::Done => Standing::Merged,
                        Merge::NeedsReboot => Standing::NeedsReboot,
                        Merge::Failed(code) => Standing::Failed(code),
                        Merge::Cancelled | Merge::Idle(_) => {
                            let (standing, source) = display_update(slot);
                            self.app.state.update_source = source;
                            standing
                        }
                    };
                    self.app.set_update(standing);
                }
                merge::Event::Failed(why) => {
                    skyward_sys::kmsg(&format!("the update did not merge: {why}"))?;
                    self.app.report(&skyward_ui::fmt::merge_failed(self.app.state.lang, &why), now);
                    let (standing, source) = display_update(slot);
                    self.app.state.update_source = source;
                    self.app.set_update(standing);
                }
            }
        }
        if m.ended() {
            self.merger = None;
            self.read_at = Instant::now();
            read_details(self.cfg, &mut self.info, &mut self.unread.details, &mut self.app)?;
            self.app.refresh();
        }
        Ok(())
    }

    pub(super) fn systems_told(&mut self, now: u64) -> Result<()> {
        let Some(worker) = &mut self.systems_worker else { return Ok(()) };
        for ev in worker.events() {
            let lang = self.app.state.lang;
            match ev {
                systems::Event::Resumed(to) => {
                    skyward_sys::kmsg(&format!("a switch cut off before is finished, and the {to:?} system starts next"))?;
                    self.app.report(skyward_ui::fmt::switch_resumed(lang), now);
                }
                systems::Event::NotResumed(why) => {
                    skyward_sys::kmsg(&format!("a switch cut off before is not finished: {why}"))?;
                    self.app.report(&skyward_ui::fmt::switch_unfinished(lang, &why), now);
                }
                systems::Event::Switched(to) => {
                    skyward_sys::kmsg(&format!("the {to:?} system starts next"))?;
                    if self.switch_asked {
                        self.done_with_request()?;
                    }
                    self.switch_asked = false;
                    self.switched = true;
                    power(Target::System)?;
                }
                systems::Event::Failed(why) => {
                    skyward_sys::kmsg(&format!("work on the systems failed: {why}"))?;
                    if self.switch_asked {
                        self.done_with_request()?;
                    }
                    self.switch_asked = false;
                    self.app.systems_work_failed(&why, now);
                }
                systems::Event::Read(read) => {
                    if !self.switched {
                        self.app.set_systems(read);
                    }
                }
            }
        }
        if self.systems_worker.as_ref().is_some_and(systems::Worker::ended) {
            let _ = skyward_sys::kmsg("systems worker terminated unexpectedly");
            self.systems_worker = None;
            if self.switch_asked {
                self.done_with_request()?;
                self.switch_asked = false;
            }
            self.app.systems_work_failed("systems worker terminated unexpectedly", now);
        }
        Ok(())
    }

    pub(super) fn wlan_told(&mut self, now: u64) -> Result<()> {
        if let Some(said) = self.wlan.as_ref().map(wlan::Worker::told) {
            for network in said.joined {
                skyward_sys::kmsg(&format!("joined {}, which is kept", network.name()))?;
                self.app.wlan_joined(network);
            }
            if let Some(w) = said.wlan {
                let effects = self.app.set_wlan(w, now);
                self.carry_out(effects, now)?;
            }
            if let Some(t) = said.traffic {
                self.app.set_traffic(t);
            }
            if said.clock_set {
                self.read_clock()?;
            }
        }
        if self.wlan.as_ref().is_some_and(wlan::Worker::ended) {
            let _ = skyward_sys::kmsg("WLAN worker terminated unexpectedly");
            self.wlan = None;
            if self.app.state.wlan.is_some() {
                let failed = Wlan {
                    power: WlanPower::Failed("WLAN worker terminated unexpectedly".into()),
                    ..Default::default()
                };
                let effects = self.app.set_wlan(failed, now);
                self.carry_out(effects, now)?;
            }
        }
        if let Some(worker) = &self.wlan {
            let named = self.app.state.saved.hidden();
            if named != self.named {
                worker.send(wlan::Command::Named(named.clone()));
                self.named = named;
            }
        }
        let wlan_on = self.app.state.wlan.as_ref().is_some_and(|w| w.power == WlanPower::On);
        if self.app.screen() == Screen::Wlan && wlan_on && self.scanned_at.elapsed() >= SCAN_EVERY {
            self.scanned_at = Instant::now();
            if let Some(worker) = &self.wlan {
                worker.send(wlan::Command::Scan);
            }
        }
        Ok(())
    }

    fn active_workers(&self) -> ActiveWorkers {
        ActiveWorkers {
            installer: self.installer.is_some(),
            eraser: self.eraser.is_some(),
            backuper: self.backuper.is_some(),
            part_worker: self.part_worker.is_some(),
            file_worker: self.worker.is_some(),
            relabeler: self.relabeler.is_some(),
            merger: self.merger.is_some(),
            ksu_worker: self.ksu_worker.is_some(),
            downloader: self.downloader.is_some(),
            skyward_updater: self.skyward_updater.is_some(),
            systems_busy: self.systems_worker.as_ref().is_some_and(systems::Worker::busy),
        }
    }

    pub(super) fn any_storage_work_busy(&self) -> bool {
        self.active_workers().any_storage_busy()
    }

    pub(super) fn metadata_busy(&self) -> bool {
        self.fastboot
            || self.installer.is_some()
            || self.merger.is_some()
            || self.eraser.is_some()
            || self.backuper.is_some()
            || self.part_worker.is_some()
            || self.ksu_worker.is_some()
            || self.systems_worker.as_ref().is_some_and(systems::Worker::busy)
    }

    fn empty_update(&self, commit: bool) -> Result<()> {
        ensure!(self.cfg.device.codename == "marble" && !self.metadata_busy(), "recovery busy or unsupported device");
        let systems = skyward_systems::install::state()?;
        ensure!(systems.occupied.is_none() && systems.switching.is_none(), "dual boot in use");
        let slot = self.info.slot.context("missing boot slot")?;
        let binder = skyward_binder::driver::Binder::open()?;
        let hardware = skyward_binder::driver::Binder::hardware()?;
        let control = skyward_vab::boot::BootControl::open(&binder, &hardware)?;
        let check = || skyward_vab::snapshots::Snapshots::empty_update(slot, commit, &control);
        if !commit { return check(); }
        skyward_vab::metadata_writable(true)?;
        let result = check();
        skyward_vab::metadata_writable(false).context("restore read-only metadata")?;
        result
    }

    pub(super) fn keep_settings(&mut self, now: u64) -> Result<()> {
        if self.metadata_busy() {
            return Ok(());
        }
        if let Some(due) = self.keeper.due(self.app.settings(), now) {
            match settings::write(&due) {
                Ok(()) => {
                    skyward_sys::kmsg("the settings are kept")?;
                    self.keeper.written(due);
                }
                Err(e) => {
                    skyward_sys::kmsg(&format!("the settings were not kept: {e:#}"))?;
                    self.keeper.failed();
                }
            }
        }
        if let Some(due) = self.networks.due(self.app.state.saved.clone(), now) {
            match settings::write_networks(&due) {
                Ok(()) => {
                    skyward_sys::kmsg(&format!("{} networks are kept", due.all().len()))?;
                    self.networks.written(due);
                }
                Err(e) => {
                    skyward_sys::kmsg(&format!("the networks were not kept: {e:#}"))?;
                    self.networks.failed();
                }
            }
        }
        Ok(())
    }

    pub(super) fn updates_told(&mut self, now: u64) -> Result<()> {
        let told = self.checker.as_ref().map(updates::Worker::events).unwrap_or_default();
        let mut checked = false;
        for ev in told {
            let updates::Event::Checked(answer) = ev else { unreachable!("asking the server downloads nothing") };
            let have = match &answer {
                Ok(Some(release)) => have(&self.app, release),
                _ => Have::Nothing,
            };
            self.app.update_checked(answer, have);
            checked = true;
        }
        if checked {
            self.checker = None;
        } else if self.checker.as_ref().is_some_and(updates::Worker::ended) {
            let _ = skyward_sys::kmsg("update checker worker terminated unexpectedly");
            self.checker = None;
            self.app.update_checked(Err(Unanswered::Failed("update checker terminated unexpectedly".into())), Have::Nothing);
        }
        let told = self.downloader.as_ref().map(updates::Worker::events).unwrap_or_default();
        let mut fetched = false;
        for ev in told {
            match ev {
                updates::Event::Progress(progress, rate) => self.app.download_progress(progress, rate),
                updates::Event::Waiting(waiting) => self.app.download_waiting(waiting),
                updates::Event::Ended(end) => {
                    let release = self.app.state.newest().context("a download is of the newest system")?.clone();
                    let end = match end {
                        updates::End::Downloaded => DownloadEnd::Downloaded,
                        updates::End::Stopped => DownloadEnd::Stopped,
                        updates::End::Failed(why) => DownloadEnd::Failed(why),
                        updates::End::Updated(_) | updates::End::LowCharge(_) | updates::End::NotWritten(_) | updates::End::WriteFailed(..) => {
                            unreachable!("a system's full package is only downloaded")
                        }
                    };
                    skyward_sys::kmsg(&format!("downloading {} ended: {end:?}", release.name))?;
                    let have = have(&self.app, &release);
                    self.app.download_ended(end, have, now);
                    fetched = true;
                }
                updates::Event::Checked(_) | updates::Event::SkywardChecked(_) | updates::Event::Writing { .. } => {
                    unreachable!("a download asks nothing of its own, and writes nothing")
                }
            }
        }
        if fetched {
            self.downloader = None;
        } else if self.downloader.as_ref().is_some_and(updates::Worker::ended) {
            let _ = skyward_sys::kmsg("download worker terminated unexpectedly");
            self.downloader = None;
            let have = self.app.state.newest().map(|r| have(&self.app, r)).unwrap_or(Have::Nothing);
            self.app.download_ended(DownloadEnd::Failed(Failure::Other("download worker terminated unexpectedly".into())), have, now);
        }
        Ok(())
    }

    pub(super) fn skyward_told(&mut self, now: u64) -> Result<()> {
        let told = self.skyward_checker.as_ref().map(updates::Worker::events).unwrap_or_default();
        let mut asked = false;
        for ev in told {
            let updates::Event::SkywardChecked(answer) = ev else { unreachable!("asking GitHub downloads nothing") };
            skyward_sys::kmsg(&format!("GitHub told of Skyward's newest release: {answer:?}"))?;
            self.app.skyward_checked(answer);
            asked = true;
        }
        if asked {
            self.skyward_checker = None;
        } else if self.skyward_checker.as_ref().is_some_and(updates::Worker::ended) {
            let _ = skyward_sys::kmsg("Skyward update checker terminated unexpectedly");
            self.skyward_checker = None;
            self.app.skyward_checked(Err(Unanswered::Failed("update checker terminated unexpectedly".into())));
        }
        let told = self.skyward_updater.as_ref().map(updates::Worker::events).unwrap_or_default();
        let mut updated = false;
        for ev in told {
            match ev {
                updates::Event::Progress(progress, rate) => self.app.skyward_progress(SkywardStage::Download(progress), rate),
                updates::Event::Waiting(waiting) => self.app.skyward_waiting(waiting),
                updates::Event::Writing { done, total } => self.app.skyward_progress(SkywardStage::Write { done, total }, 0),
                updates::Event::Ended(end) => {
                    let end = match end {
                        updates::End::Updated(slots) => SkywardEnd::Updated(slots),
                        updates::End::Stopped => SkywardEnd::Stopped,
                        updates::End::Failed(why) => SkywardEnd::Download(why),
                        updates::End::LowCharge(low) => SkywardEnd::LowCharge { level: low.level, charging: low.charging },
                        updates::End::NotWritten(why) => SkywardEnd::NotWritten(why),
                        updates::End::WriteFailed(slots, why) => SkywardEnd::WriteFailed(slots, why),
                        updates::End::Downloaded => unreachable!("Skyward's build is written once it is downloaded"),
                    };
                    skyward_sys::kmsg(&format!("updating Skyward ended: {end:?}"))?;
                    self.app.skyward_ended(end, now);
                    updated = true;
                }
                updates::Event::Checked(_) | updates::Event::SkywardChecked(_) => unreachable!("an update asks nothing of its own"),
            }
        }
        if updated {
            self.skyward_updater = None;
        } else if self.skyward_updater.as_ref().is_some_and(updates::Worker::ended) {
            let _ = skyward_sys::kmsg("Skyward updater worker terminated unexpectedly");
            self.skyward_updater = None;
            self.app.skyward_ended(SkywardEnd::NotWritten("update worker terminated unexpectedly".into()), now);
        }
        Ok(())
    }

    pub(super) fn decrypt_told(&mut self, now: u64) -> Result<()> {
        let Some(ended) = self.decryptor.as_ref().and_then(Decryptor::ended) else {
            if self.decryptor.as_ref().is_some_and(Decryptor::worker_ended) {
                let _ = skyward_sys::kmsg("decrypt worker terminated unexpectedly");
                self.decryptor = None;
                self.auto_decrypt_boot = false;
                let why = "decrypt worker terminated unexpectedly".to_string();
                if self.pending.take().is_some() {
                    let failed = skyward_install::Outcome::Failed(skyward_install::Failure::Unreadable(why.clone()));
                    self.app.install(skyward_install::Event::Finished(failed), now);
                    self.done_with_request()?;
                }
                if matches!(self.app.state.data, Data::Locked { .. }) {
                    self.app.unlock_failed(NotUnlocked::Failed(why), now);
                } else {
                    self.app.data_failed(why);
                }
            }
            return Ok(());
        };
        self.decryptor = None;
        let auto_boot = std::mem::take(&mut self.auto_decrypt_boot);
        match ended {
            decrypt::Ended::Opened(Ok(opening)) => {
                if let Some(mounted) = &opening.mounted {
                    log_mounted(mounted)?;
                }
                self.closed = opening.closed;
                show_closed(&mut self.app, &self.closed, now)?;
                follow_system_zone(&mut self.app, kept_time_zone()?.as_deref(), &self.info)?;
                refresh_fstab_ui_state(&mut self.app, self.info.slot);
                if auto_boot && matches!(self.app.state.data, Data::Locked { .. }) && self.app.screen() == Screen::Home {
                    self.app.show_decrypt();
                }
                if self.app.state.data.storage_open() {
                    self.reassert_mtp_adb(now)?;
                }
            }
            decrypt::Ended::Opened(Err(why)) => {
                skyward_sys::kmsg(&format!("the data partition stays closed: {why}"))?;
                if self.pending.take().is_some() {
                    let failed = skyward_install::Outcome::Failed(skyward_install::Failure::Unreadable(why.clone()));
                    self.app.install(skyward_install::Event::Finished(failed), now);
                    self.done_with_request()?;
                }
                self.app.data_failed(why);
            }
            decrypt::Ended::Unlocked { still: Ok(still), .. } => {
                self.closed = still;
                show_closed(&mut self.app, &self.closed, now)?;
                refresh_fstab_ui_state(&mut self.app, self.info.slot);
                if self.app.state.data.storage_open() {
                    self.reassert_mtp_adb(now)?;
                }
            }
            decrypt::Ended::Unlocked { user, still: Err(decrypt::NotOpened::Refused { how, at }) } => {
                skyward_sys::kmsg(&format!("what was entered did not open the files of user {user}: {how}"))?;
                let why = match how {
                    Refused::Wrong => NotUnlocked::Wrong,
                    Refused::HoldingOff(None) => NotUnlocked::HeldOff(None),
                    Refused::HoldingOff(Some(wait)) => {
                        let until = at + wait.as_millis() as u64;
                        if let Err(e) = decrypt::hold_off(user, until) {
                            let _ = skyward_sys::kmsg(&format!("throttle timestamp not persisted: {e:#}"));
                        }
                        NotUnlocked::HeldOff(Some(until.saturating_sub(decrypt::boottime_ms())))
                    }
                };
                self.app.unlock_failed(why, now);
            }
            decrypt::Ended::Unlocked { user, still: Err(decrypt::NotOpened::Failed(why)) } => {
                skyward_sys::kmsg(&format!("what was entered did not open the files of user {user}: {why}"))?;
                self.app.unlock_failed(NotUnlocked::Failed(why), now);
            }
        }
        if self.app.state.place_open(Place::Storage)
            && let Err(e) = keep_held_screenshots()
        {
            let why = format!("{e:#}");
            skyward_sys::kmsg(&format!("the screenshots held did not go into the gallery's: {why}"))?;
            self.app.screenshots_not_kept(&why, now);
        }
        if let Some(wanted) = self.pending.take() {
            match wanted.needs {
                Needs::User(user) if self.closed.iter().any(|c| c.user == user) => {
                    self.app.asked_locked(user, now);
                    self.pending = Some(wanted);
                }
                _ => self.installer = Some(install_asked(self.programs, &self.app, wanted)?),
            }
        }
        Ok(())
    }

    pub(super) fn shell_told(&mut self) -> Result<()> {
        let Some(sh) = &mut self.shell else { return Ok(()) };
        let wrote = sh.read()?;
        if !wrote.is_empty() {
            self.app.term_output(&wrote);
        }
        if let Some(status) = sh.ended()? {
            let last = sh.read()?;
            if !last.is_empty() {
                self.app.term_output(&last);
            }
            self.app.term_ended(pty::how(status));
            self.shell = None;
        }
        Ok(())
    }

    pub(super) fn offer_storage(&mut self, now: u64) -> Result<()> {
        let kept = match &mut self.transfer {
            Some(t) if !t.service.running() => Err(anyhow!("the file transfer service ended")),
            Some(t) => {
                let offer = self.app.state.data.storage_open() && self.eraser.is_none() && self.installer.is_none();
                t.offer(offer, self.app.state.lang).and_then(|()| {
                    if &t.zone != self.app.state.zone() {
                        t.zone = self.app.state.zone().clone();
                        t.service.set_zone(t.zone.clone())?;
                    }
                    Ok(())
                })
            }
            None => Ok(()),
        };
        if let Err(e) = kept {
            let rests = !self.fastboot && !self.sideloading && !self.usb_host_active();
            let why = match self.transfer.take().expect("only file transfer that runs fails").stop(rests) {
                Err(cause) => cause,
                Ok(()) => e,
            };
            skyward_sys::kmsg(&format!("file transfer stops: {why:#}"))?;
            self.app.file_transfer_failed(false, &skyward_ui::fmt::transfer_stopped(self.app.state.lang, &format!("{why:#}")), now);
        }
        Ok(())
    }

    fn usb_gadget_status(&self) -> (bool, bool) {
        let Some(controller) = skyward_sys::prop("sys.usb.controller")
            .map(|c| c.trim().to_string())
            .filter(|c| !c.is_empty())
        else {
            return (false, false);
        };
        let udc_exists = Path::new("/sys/class/udc").join(&controller).exists();
        let gadget_bound = fs::read_to_string("/config/usb_gadget/g1/UDC")
            .ok()
            .is_some_and(|u| {
                let t = u.trim();
                !t.is_empty() && t == controller
            });
        (udc_exists, gadget_bound)
    }

    fn ensure_marble_udc_ready(&self) {
        if self.cfg.device.codename != "marble"
            || self.usb_host_active()
            || skyward_sys::usb::resting() == "none"
        {
            return;
        }
        let (udc_exists, _) = self.usb_gadget_status();
        if !udc_exists
            && let Err(e) = crate::ensure_marble_peripheral_udc(Duration::from_secs(2))
        {
            let _ = skyward_sys::kmsg(&format!("Marble peripheral UDC bring-up deferred: {e:#}"));
        }
    }

    pub(super) fn check_usb_host_edge(&mut self, now: u64) {
        let is_host = self.usb_host_active();
        let (udc_exists, gadget_bound) = self.usb_gadget_status();
        let resting_enabled = skyward_sys::usb::resting() != "none"
            && !matches!(
                skyward_sys::prop("sys.usb.config").as_deref(),
                Some("sideload" | "fastboot")
            );
        match should_rebind_usb_gadget(
            &mut self.was_usb_host,
            is_host,
            self.fastboot,
            self.sideloading,
            resting_enabled,
            udc_exists,
            gadget_bound,
            now,
            &mut self.usb_rebind_at,
        ) {
            UsbGadgetAction::None => {}
            UsbGadgetAction::RestoreAfterHost => {
                let _ = skyward_sys::kmsg("USB OTG host mode exited; restoring peripheral gadget");
                self.restore_peripheral_usb();
            }
            UsbGadgetAction::RebindUnbound => {
                let _ = skyward_sys::kmsg("USB UDC present with unbound gadget; rebinding peripheral gadget");
                self.restore_peripheral_usb();
            }
        }
    }

    fn restore_peripheral_usb(&self) {
        skyward_sys::usb::set_adb(self.app.state.adb);
        skyward_sys::usb::set_mtp(self.transfer.is_some() && self.app.state.file_transfer);
        self.ensure_marble_udc_ready();
        if self.usb_host_active() {
            return;
        }
        if let Err(e) = skyward_sys::usb::switch(skyward_sys::usb::resting(), USB_TIMEOUT) {
            let _ = skyward_sys::kmsg(&format!("USB gadget restore failed: {e:#}"));
        }
    }
}

impl Pages<'_> {
    pub(super) fn take_in(&mut self, drive_told: Option<DriveEvent>, now: u64) -> Result<()> {
        let requests = match &self.control {
            Some(c) => match c.requests() {
                Ok(reqs) => reqs,
                Err(e) => {
                    let _ = skyward_sys::kmsg(&format!("recovery control socket read failed: {e:#}"));
                    Vec::new()
                }
            },
            None => Vec::new(),
        };
        let incoming = self
            .arriving
            .take()
            .into_iter()
            .chain(drive_told.map(Incoming::Drive))
            .chain(requests.into_iter().map(Incoming::Asked))
            .chain(self.inputs.read_with_display(self.app.display_on())?.into_iter().map(Incoming::Input));
        for came in incoming {
            let effects = match came {
                Incoming::Arrived => self.app.arrive(),
                Incoming::Drive(drive) => self.apply_drive_event(drive),
                Incoming::Asked(asked) => {
                    skyward_sys::kmsg(&format!("asked on the recovery socket: {asked:?}"))?;
                    answer(asked, self.fastboot)
                }
                Incoming::Input(Event::Touch(t, at)) => {
                    if self.app.display_on() && matches!(t, Touch::Down(..)) {
                        self.app.frame(&self.fonts, &self.info);
                    }
                    self.app.touch(t, &self.fonts, at)
                }
                Incoming::Input(Event::Wake) => {
                    if !self.app.display_on() {
                        self.app.wake(now);
                        self.app.redraw();
                    }
                    Vec::new()
                }
                Incoming::Input(Event::Key(k, true)) => self.app.key(k, now),
                Incoming::Input(Event::Key(k, false)) => self.app.key_up(k, now),
            };
            self.carry_out(effects, now)?;
        }
        Ok(())
    }

    pub(super) fn carry_out(&mut self, effects: Vec<Effect>, now: u64) -> Result<()> {
        let mut queue = VecDeque::from(effects);
        while let Some(fx) = queue.pop_front() {
            eprintln!("effect {fx:?}");
            queue.extend(self.effect(fx, now)?);
        }
        for req in self.app.take_requests() {
            self.handle_runtime_request(req, now)?;
        }
        Ok(())
    }

    pub(super) fn resume_wlan(&mut self) -> Result<()> {
        let effects = self.app.resume_wlan();
        self.carry_out(effects, monotonic_ms())
    }

    fn effect(&mut self, fx: Effect, now: u64) -> Result<Vec<Effect>> {
        let cfg = self.cfg;
        match fx {
            Effect::Reboot(target) => {
                if self.ksu_worker.is_some() {
                    self.app.report(
                        self.app.state.lang.among(
                            "正在修补 KernelSU，请等待完成后再重启",
                            "正在修補 KernelSU，請等待完成後再重啟",
                            "Patching KernelSU; wait for it to finish before rebooting",
                        ),
                        now,
                    );
                    return Ok(Vec::new());
                }
                self.done_with_request()?;
                power(target)?
            }
            Effect::Dismiss => self.done_with_request()?,
            Effect::FactoryReset { keep, systems } => self.reset(keep, systems, now)?,
            Effect::Wipe(chosen) => self.wipe(chosen, now)?,
            Effect::MeasureWipe => self.measure_wipe()?,
            Effect::Install => self.installer.as_ref().context("no installer holds an update")?.install(),
            Effect::StartShell(folder) => self.start_shell(&folder, now)?,
            Effect::TermInput(bytes) => {
                let sh = self.shell.as_mut().context("keys went to a shell that has ended")?;
                if let Err(e) = sh.write(&bytes) {
                    self.app.report(&format!("{e:#}"), now);
                }
            }
            Effect::ShellTo(folder) => self.shell_to(&folder, now)?,
            Effect::Haptic => self.click()?,
            Effect::Ticks => self.ticks()?,
            Effect::Screenshot { storage } => {
                let t0 = Instant::now();
                let saved = save_screenshot(&self.screen, storage, self.app.state.zone()).map_err(|e| format!("{e:#}"));
                eprintln!("screenshot {saved:?} in {} ms", t0.elapsed().as_millis());
                self.app.screenshot_saved(saved, now);
            }
            Effect::Sideload => {
                if self.may_install(now)? {
                    self.installer = Some(Installer::start(detach(self.programs.to_vec()), install_options(&self.app))?);
                    self.sideloading = true;
                }
            }
            Effect::InstallFile(place, path) => {
                if self.may_install(now)? {
                    self.installer = Some(Installer::open(in_place(place, &path), detach(self.programs.to_vec()), install_options(&self.app))?);
                }
            }
            Effect::InstallPath(path) => {
                if self.may_install(now)? {
                    self.installer = Some(Installer::open(PathBuf::from(path), detach(self.programs.to_vec()), install_options(&self.app))?);
                }
            }
            Effect::Flash { partition, place, pick } => {
                let slot = skyward_vab::current_slot()?.context("not an A/B phone")?;
                self.installer.as_ref().context("no installer holds an image")?.flash(partition, pick.slots(place, slot));
            }
            Effect::Cancel => self.cancel_install(now)?,
            Effect::ReadMounts => self.app.set_mounts(self.mounts()),
            Effect::ReadSlots => {
                self.app.set_boot_slots(read_slots());
                self.start_ksu_probe();
            }
            Effect::SetSlot(slot) => {
                self.app.slot_switched(set_slot(slot), now);
                refresh_fstab_ui_state(&mut self.app, self.info.slot);
            }
            Effect::ReadSystems => self.systems()?.send(systems::Task::Read),
            Effect::SwitchSystem(to) => {
                if self.installer.is_some() || self.ksu_worker.is_some() {
                    self.app.systems_work_failed(self.app.state.lang.pick(INSTALL_UNFINISHED), now);
                } else {
                    skyward_sys::kmsg(&format!("switching to the {to:?} system, as the systems page asked"))?;
                    self.systems()?.send(systems::Task::Switch(to));
                }
            }
            Effect::RemoveSystem => {
                if self.installer.is_some() || self.ksu_worker.is_some() {
                    self.app.systems_work_failed(self.app.state.lang.pick(INSTALL_UNFINISHED), now);
                } else {
                    skyward_sys::kmsg("removing the second system, as the systems page asked")?;
                    self.systems()?.send(systems::Task::Remove);
                }
            }
            Effect::InstallSystem { size } => self.installer.as_ref().context("no installer holds a system")?.install_system(size),
            Effect::OpenData => {
                ensure!(self.decryptor.is_none(), "the data partition is being opened already");
                self.decryptor = Some(Decryptor::start(decrypt::Job::Open)?);
            }
            Effect::Unlock { user, code } => {
                ensure!(self.decryptor.is_none(), "the data partition is being opened already");
                let job = decrypt::Job::Unlock { closed: self.closed.clone(), user, credential: code.into_bytes() };
                self.decryptor = Some(Decryptor::start(job)?);
            }
            Effect::ReadDir(folder) => list(&mut self.app, folder)?,
            Effect::ReadPlace(place, folder) => list_place(&mut self.app, place, folder)?,
            Effect::Paste { op, paths, into, clash } => self.paste(op, paths, into, clash, now)?,
            Effect::Delete(paths) => {
                ensure!(self.worker.is_none(), "work on files is under way already");
                let targets: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
                let usb_remount = self.usb_mount().map(|m| usb_parts_for_paths(m, &targets)).unwrap_or_default();
                self.worker = Some(filework::Worker::start(filework::Task::Delete { paths: targets, usb_remount })?);
                self.app.file_job_started(FileTask::Delete { paths });
            }
            Effect::StopJob => self.worker.as_ref().context("there is no work on files to stop")?.stop(),
            Effect::Relabel => self.relabel(now)?,
            Effect::StopRelabel => self.relabeler.as_ref().context("there is no relabeling to stop")?.stop(),
            Effect::ReadFilesystems => self.app.set_filesystems(read_filesystems().map_err(|e| format!("{e:#}"))),
            Effect::Filesystem { name, action } => self.filesystem(&name, action, now)?,
            Effect::Backup { parts, place, compress, verify, name, note } => self.back_up(parts, place, compress, verify, (name, note), now)?,
            Effect::Restore { place, name, parts } => self.restore(place, &name, parts, now)?,
            Effect::FindBackups { storage, usb } => {
                refresh_fstab_ui_state(&mut self.app, self.info.slot);
                let usb_mount = self.usb_mount().cloned();
                find_backups(&mut self.app, usb_mount.as_ref(), storage, usb, now);
            }
            Effect::DeleteBackup { place, name } => {
                let folder = self.resolve_backup_folder(place, &name);
                let deleted = delete_backup(place, self.usb_mount(), &folder).map_err(|e| format!("{e:#}"));
                return Ok(self.app.backup_deleted(deleted, now));
            }
            Effect::NameBackup { place, folder, name, note } => {
                let path = self.resolve_backup_folder(place, &folder);
                let named = name_backup(place, self.usb_mount(), &path, name.as_deref(), note.as_deref()).map_err(|e| format!("{e:#}"));
                self.app.backup_named(named, now);
            }
            Effect::StopBackup => self.backuper.as_ref().context("there is no backup or restore to stop")?.stop(),
            Effect::ReadUpdate => {
                self.refresh_merge(false)?;
                self.app.set_boot_slots(read_slots());
            }
            Effect::RetireEmpty => {
                if let Err(e) = self.empty_update(true) {
                    self.app.report(&format!("{e:#}"), now);
                } else {
                    let _ = skyward_sys::kmsg("empty OTA record archived in /metadata/ota/skyward-initiated-backup/state");
                }
                self.refresh_merge(false)?;
                read_details(self.cfg, &mut self.info, &mut self.unread.details, &mut self.app)?;
            }
            Effect::Merge => {
                ensure!(self.merger.is_none(), "the update is being merged already");
                let slot = self.info.slot.context("only an A/B phone merges an update")?;
                ensure!(!self.fastboot && display_update(slot).0 == Standing::Waiting, "update state changed or snapshots are not mapped");
                skyward_sys::kmsg("merging the update, as the update page asked")?;
                self.merger = Some(merge::Merger::start(slot, true)?);
            }
            Effect::Wlan(on) => wlan_worker(&self.wlan)?.send(if on { wlan::Command::On } else { wlan::Command::Off }),
            Effect::ScanWlan => {
                self.scanned_at = Instant::now();
                wlan_worker(&self.wlan)?.send(wlan::Command::Scan);
            }
            Effect::JoinWlan { ssid, name, security, password, hidden } => {
                wlan_worker(&self.wlan)?.send(wlan::Command::Join { ssid, name, security, password, hidden })
            }
            Effect::LeaveWlan => wlan_worker(&self.wlan)?.send(wlan::Command::Leave),
            Effect::CheckUpdate => self.check_update()?,
            Effect::Download(release) => self.download(release, now)?,
            Effect::StopDownload => self.downloader.as_ref().context("there is no download to stop")?.stop(),
            Effect::CheckSkyward => {
                ensure!(self.skyward_checker.is_none(), "GitHub is being asked already");
                let probe = cfg.wlan.as_ref().context("the phone's WLAN is not brought up")?.probe.clone();
                let task = updates::Task::CheckSkyward { probe, codename: cfg.device.codename.clone() };
                self.skyward_checker = Some(updates::Worker::start(task, self.servers.clone())?);
            }
            Effect::UpdateSkyward(build) => {
                ensure!(self.skyward_updater.is_none(), "Skyward is being updated already");
                ensure!(self.installer.is_none(), "an installer is running already");
                skyward_sys::kmsg(&format!("updating Skyward to {}", build.name))?;
                let path = Path::new(skyward_sys::RUN).join(&build.name);
                let probe = cfg.wlan.as_ref().context("the phone's WLAN is not brought up")?.probe.clone();
                let task = updates::Task::UpdateSkyward { build, probe, codename: cfg.device.codename.clone(), path };
                self.skyward_updater = Some(updates::Worker::start(task, self.servers.clone())?);
            }
            Effect::StopSkywardUpdate => self.skyward_updater.as_ref().context("Skyward is not being updated")?.stop(),
            Effect::ExportLogs { logs, storage } => {
                let into = match storage {
                    true => Path::new(skyward_crypto::data::SDCARD).join(STORAGE_LOGS),
                    false => PathBuf::from(TMP_LOGS),
                };
                let device = self.info.report(&skyward_info::reported_props());
                match export_logs(&logs, &device, &into, self.app.state.zone()) {
                    Ok(folder) => self.app.report(&skyward_ui::fmt::exported(self.app.state.lang, &folder.display().to_string()), now),
                    Err(e) => self.app.report(&skyward_ui::fmt::export_failed(self.app.state.lang, &format!("{e:#}")), now),
                }
            }
            Effect::ReadLogSources => match log_sources() {
                Ok(sources) => self.app.set_log_sources(sources),
                Err(e) => {
                    skyward_sys::kmsg(&format!("the logs the phone has besides its own and the kernel's were not found: {e:#}"))?;
                    self.app.set_log_sources(LogSources::default());
                }
            },
            Effect::SetMode { path, mode } => {
                let target = Path::new(&path);
                let outcome = with_usb_writable(self.usb_mount(), target, || skyward_files::set_mode(target, mode)).map_err(|e| format!("{e:#}"));
                self.app.mode_set(mode, outcome, now);
            }
            Effect::OpenText(path) => {
                let read = skyward_files::read_up_to(Path::new(&path), skyward_ui::editor::MAX_BYTES).map_err(|e| format!("{e:#}"));
                self.app.text_opened(&self.fonts, path, read, now);
            }
            Effect::SaveText { path, bytes } => {
                let target = Path::new(&path);
                match with_usb_writable(self.usb_mount(), target, || skyward_files::replace(target, &bytes)) {
                    Ok(()) => {
                        self.app.text_saved(Ok(()), now);
                        let folder = self.app.state.files.path.clone();
                        list(&mut self.app, folder)?;
                    }
                    Err(e) => self.app.text_saved(Err(format!("{e:#}")), now),
                }
            }
            Effect::Rename { path, name } => {
                let target = Path::new(&path);
                match with_usb_writable(self.usb_mount(), target, || skyward_files::rename(target, &name)) {
                    Ok(_) => {
                        self.app.renamed(Ok(()), now);
                        let folder = self.app.state.files.path.clone();
                        list(&mut self.app, folder)?;
                    }
                    Err(e) if e.is::<skyward_files::Taken>() => self.app.renamed(Err(RenameRefused::Taken), now),
                    Err(e) => self.app.renamed(Err(RenameRefused::Failed(format!("{e:#}"))), now),
                }
            }
            Effect::MakeFolder { into, name } => {
                let at = Path::new(&into);
                match with_usb_writable(self.usb_mount(), at, || {
                    ownership(at).and_then(|ownership| skyward_files::make_folder(at, &name, ownership))
                }) {
                    Ok(_) => {
                        list(&mut self.app, into)?;
                        self.app.folder_made(Ok(name), now);
                    }
                    Err(e) => self.app.folder_made(Err(folder_refused(&e)), now),
                }
            }
            Effect::MakeFile { into, name } => {
                let at = Path::new(&into);
                match with_usb_writable(self.usb_mount(), at, || {
                    ownership(at).and_then(|ownership| skyward_files::new_file(at, &name, ownership))
                }) {
                    Ok(_) => {
                        list(&mut self.app, into)?;
                        self.app.file_made(&self.fonts, Ok(name), now);
                    }
                    Err(e) => self.app.file_made(&self.fonts, Err(folder_refused(&e)), now),
                }
            }
            Effect::Mount(base) => {
                let slot = skyward_vab::current_slot()?.context("not an A/B phone")?;
                if let Err(e) = skyward_vab::mount_one(slot, &base) {
                    self.app.mount_failed(MountFailure { mounting: true, base, detail: format!("{e:#}") });
                }
                self.app.set_mounts(self.mounts());
            }
            Effect::Unmount(base) => {
                let slot = skyward_vab::current_slot()?.context("not an A/B phone")?;
                if let Err(e) = skyward_vab::unmount_one(slot, &base) {
                    self.app.mount_failed(MountFailure { mounting: false, base, detail: format!("{e:#}") });
                }
                self.app.set_mounts(self.mounts());
            }
            Effect::EnterRecovery => self.enter_recovery()?,
            Effect::FileTransfer(on) => self.file_transfer(on, now)?,
            Effect::Adb(on) => self.adb(on, now)?,
        }
        Ok(Vec::new())
    }

    fn systems(&mut self) -> Result<&mut systems::Worker> {
        self.systems_worker.as_mut().context("this phone holds no second system")
    }

    fn may_install(&mut self, now: u64) -> Result<bool> {
        if self.any_storage_work_busy() {
            self.app.report(busy_work_message(self.app.state.lang), now);
            return Ok(false);
        }
        withhold(&mut self.transfer, &mut self.app, now)
    }

    fn reset(&mut self, keep: Keep, systems: bool, now: u64) -> Result<()> {
        if self.any_storage_work_busy() {
            self.app.report(busy_work_message(self.app.state.lang), now);
            return Ok(());
        }
        if self.decryptor.is_some() {
            self.app.report(self.app.state.lang.pick(DATA_OPENING), now);
            return Ok(());
        }
        if !withhold(&mut self.transfer, &mut self.app, now)? {
            return Ok(());
        }
        self.stop_measuring();
        let asked = self.kept && self.request.work == Work::PromptWipeData;
        self.eraser = Some(match keep {
            Keep::Nothing => factory_reset(&mut self.app, asked && self.request.keep_memtag_mode, asked, None)?,
            Keep::Storage | Keep::Backups => keeping_reset(&mut self.app, keep, systems, asked)?,
        });
        self.erase_leaves = asked;
        Ok(())
    }

    fn measure_wipe(&mut self) -> Result<()> {
        self.stop_measuring();
        self.app.reset_held(wipe::update_hold()?);
        if self.eraser.is_none() && self.decryptor.is_none() && self.app.state.data != Data::Erased {
            self.measurer = Some(Measurer::start(&self.cfg.wipe.logs)?);
        }
        Ok(())
    }

    fn stop_measuring(&mut self) {
        if let Some(measurer) = self.measurer.take() {
            measurer.stop();
        }
    }

    pub(super) fn measurer_told(&mut self) {
        let Some(measurer) = &self.measurer else { return };
        for found in measurer.events() {
            match found {
                wipe::Found::Size(step, bytes) => self.app.wipe_measured(part(step), bytes),
                wipe::Found::Others(users) => self.app.wipe_others(users),
                wipe::Found::Modules(there) => self.app.wipe_modules(there),
            }
        }
        if measurer.ended() || !matches!(self.app.screen(), Screen::Wipe | Screen::FactoryReset) {
            self.stop_measuring();
        }
    }

    fn wipe(&mut self, chosen: Vec<Wipe>, now: u64) -> Result<()> {
        if self.any_storage_work_busy() {
            self.app.report(busy_work_message(self.app.state.lang), now);
            return Ok(());
        }
        if self.decryptor.is_some() {
            self.app.report(self.app.state.lang.pick(DATA_OPENING), now);
            return Ok(());
        }
        if !withhold(&mut self.transfer, &mut self.app, now)? {
            return Ok(());
        }
        self.stop_measuring();
        self.erase_leaves = false;
        if chosen.iter().any(|&w| w != Wipe::Cache) && self.app.state.data == Data::Erased {
            self.app.erase_started(false, false, Vec::new());
            self.app.erase_ended(Err(EraseStop::Erased), now);
        } else {
            let steps = chosen.into_iter().map(step).collect();
            let keep_backups = self.app.state.keeps_backups();
            self.eraser = Some(parts_wipe(&mut self.app, steps, &self.cfg.wipe.logs, false, None, keep_backups)?);
        }
        Ok(())
    }

    fn start_shell(&mut self, folder: &str, now: u64) -> Result<()> {
        ensure!(self.shell.is_none(), "a shell runs already");
        let (rows, cols) = self.app.term_size(&self.fonts);
        match pty::Shell::start(rows, cols, &self.cfg.device.codename, Path::new(folder)) {
            Ok(sh) => {
                self.shell = Some(sh);
                self.app.term_started(rows, cols);
            }
            Err(e) => {
                skyward_sys::kmsg(&format!("no shell for the terminal: {e:#}"))?;
                self.app.report(&format!("{e:#}"), now);
            }
        }
        Ok(())
    }

    fn shell_to(&mut self, folder: &str, now: u64) -> Result<()> {
        let sh = self.shell.as_mut().context("a folder went to a shell that has ended")?;
        let went = match sh.waiting() {
            Ok(true) => sh.change_to(folder),
            Ok(false) => {
                self.app.report(self.app.state.lang.pick(skyward_ui::fmt::TERMINAL_BUSY), now);
                Ok(())
            }
            Err(e) => Err(e),
        };
        if let Err(e) = went {
            self.app.report(&format!("{e:#}"), now);
        }
        Ok(())
    }

    fn cancel_install(&mut self, now: u64) -> Result<()> {
        match &self.installer {
            Some(i) => i.cancel()?,
            None => {
                ensure!(self.pending.take().is_some(), "no installer to cancel");
                skyward_sys::kmsg("the update asked for is given up, its page left")?;
                self.done_with_request()?;
                let cancelled = skyward_install::Event::Finished(skyward_install::Outcome::Cancelled);
                self.app.install(cancelled, now);
            }
        }
        Ok(())
    }

    fn paste(&mut self, op: FileOp, paths: Vec<String>, into: String, clash: Option<ClashChoice>, now: u64) -> Result<()> {
        ensure!(self.worker.is_none(), "work on files is under way already");
        let from: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
        let clash = match clash {
            Some(choice) => clash_rule(choice),
            None => match skyward_files::clashes(&from, Path::new(&into)) {
                Ok(taken) if taken.is_empty() => skyward_files::Clash::Refuse,
                Ok(taken) => {
                    let names = taken.iter().map(|t| t.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned())).collect();
                    let is_folder = |p: &Path| fs::symlink_metadata(p).is_ok_and(|m| m.is_dir());
                    let going = |there: &Path| from.iter().any(|p| p.file_name() == there.file_name() && is_folder(p));
                    let folders = taken.iter().any(|there| is_folder(there) && going(there));
                    self.app.file_clash(op, paths, into, names, folders);
                    return Ok(());
                }
                Err(e) => {
                    self.app.report(&format!("{e:#}"), now);
                    return Ok(());
                }
            },
        };
        let ownership = match ownership(Path::new(&into)) {
            Ok(ownership) => ownership,
            Err(e) => {
                self.app.report(&format!("{e:#}"), now);
                return Ok(());
            }
        };
        let to = PathBuf::from(&into);
        let usb_remount = self
            .usb_mount()
            .map(|m| {
                let mut touched = vec![to.clone()];
                if op == FileOp::Move {
                    touched.extend(from.iter().cloned());
                }
                usb_parts_for_paths(m, &touched)
            })
            .unwrap_or_default();
        let (task, shown) = match op {
            FileOp::Copy => (filework::Task::Copy { from, into: to, clash, ownership, usb_remount }, FileTask::Copy { paths, into }),
            FileOp::Move => (filework::Task::Move { from, into: to, clash, ownership, usb_remount }, FileTask::Move { paths, into }),
        };
        self.worker = Some(filework::Worker::start(task)?);
        self.app.file_job_started(shown);
        Ok(())
    }

    fn relabel(&mut self, now: u64) -> Result<()> {
        ensure!(self.relabeler.is_none(), "relabeling is under way already");
        let slot = skyward_vab::current_slot()?.context("not an A/B phone")?;
        match relabel::rule_files(slot) {
            Ok(rules) => {
                self.relabeler = Some(filework::Worker::start(filework::Task::Relabel { rules })?);
                self.app.relabel_started();
            }
            Err(e) => match e.downcast_ref::<relabel::Unmounted>() {
                Some(relabel::Unmounted(base)) => self.app.report(&skyward_ui::fmt::mount_first(self.app.state.lang, base), now),
                None => self.app.report(&skyward_ui::fmt::rules_unread(self.app.state.lang, &format!("{e:#}")), now),
            },
        }
        Ok(())
    }

    fn filesystem(&mut self, name: &str, action: FsAction, now: u64) -> Result<()> {
        if self.any_storage_work_busy() {
            self.app.report(busy_work_message(self.app.state.lang), now);
            return Ok(());
        }
        if name == DATA_PARTITION && self.decryptor.is_some() {
            self.app.report(self.app.state.lang.pick(DATA_OPENING), now);
            return Ok(());
        }
        if name == DATA_PARTITION && !withhold(&mut self.transfer, &mut self.app, now)? {
            return Ok(());
        }
        let part = fs_part(name)?;
        let (kind, task) = match action {
            FsAction::Remake(filesystem) if name == DATA_PARTITION => {
                self.erase_leaves = false;
                self.eraser = Some(factory_reset(&mut self.app, false, false, Some(filesystem))?);
                return Ok(());
            }
            FsAction::Repair => (PartKind::Repair, partwork::Task::Repair(part)),
            FsAction::Remake(filesystem) => (PartKind::Remake(filesystem.clone()), partwork::Task::Remake(part, filesystem)),
        };
        skyward_sys::kmsg(&format!("{kind:?} the filesystem of {name}, as the filesystem page asked"))?;
        self.app.part_work_started(kind, false);
        self.part_worker = Some(partwork::Worker::start(task)?);
        Ok(())
    }

    fn back_up(&mut self, parts: [bool; 5], place: Place, compress: bool, verify: bool, called: (Option<String>, Option<String>), now: u64) -> Result<()> {
        if self.installer.is_some() {
            self.app.report(self.app.state.lang.pick(INSTALL_UNFINISHED), now);
            return Ok(());
        }
        if self.any_storage_work_busy() {
            self.app.report(busy_work_message(self.app.state.lang), now);
            return Ok(());
        }
        let (into, remount) = if place == Place::UsbDrive {
            let Some(part) = self.usb_mount().and_then(UsbMount::preferred_writable_part).cloned() else {
                self.app.report(
                    self.app.state.lang.among(
                        "当前没有可写入的 U 盘分区",
                        "目前沒有可寫入的 USB 隨身碟分割區",
                        "No writable USB partition is mounted",
                    ),
                    now,
                );
                return Ok(());
            };
            (part.mountpoint.join(skyward_backup::FOLDER), Some(part))
        } else {
            (backups_in(place), None)
        };
        let there = into.ancestors().find(|p| p.exists()).context("the root is always there")?;
        let ownership = match ownership(there) {
            Ok(ownership) => ownership,
            Err(e) => {
                self.app.report(&format!("{e:#}"), now);
                return Ok(());
            }
        };
        let made = unix_now()?;
        let (name, note) = called;
        let task = backup::BackupTask {
            parts,
            stamp: skyward_ui::fmt::stamp(made, self.app.state.zone()),
            name,
            note,
            into,
            ownership,
            compress,
            verify,
            remount,
            made,
            device: self.cfg.device.codename.clone(),
            system: self.info.os_version.clone(),
            android: self.info.android.clone(),
            efs: self.cfg.backup.efs.clone(),
            skipped: self.cfg.backup.data_skipped.clone(),
        };
        let extra_fstab: Vec<backup::ExtraFstabPart> = self
            .app
            .state
            .fstab_partitions
            .iter()
            .filter(|p| p.selected)
            .map(|p| backup::ExtraFstabPart {
                name: p.name.clone(),
                device: p.device.clone(),
                logical: p.logical,
                is_userdata: p.is_userdata,
                size: p.size,
            })
            .collect();
        self.backuper = Some(backup::Worker::start_with_fstab(backup::Task::Backup(Box::new(task)), extra_fstab)?);
        self.app.backup_started(false, place, verify);
        Ok(())
    }

    fn restore(&mut self, place: Place, name: &str, parts: [bool; 5], now: u64) -> Result<()> {
        if self.installer.is_some() {
            self.app.report(self.app.state.lang.pick(INSTALL_UNFINISHED), now);
            return Ok(());
        }
        if self.any_storage_work_busy() {
            self.app.report(busy_work_message(self.app.state.lang), now);
            return Ok(());
        }
        let task = backup::RestoreTask {
            folder: self.resolve_backup_folder(place, name),
            parts,
            device: self.cfg.device.codename.clone(),
            android: self.info.android.clone(),
            skipped: self.cfg.backup.data_skipped.clone(),
            detach: detach(self.programs.to_vec()),
        };
        self.backuper = Some(backup::Worker::start(backup::Task::Restore(task))?);
        self.app.backup_started(true, place, true);
        Ok(())
    }

    fn check_update(&mut self) -> Result<()> {
        ensure!(self.checker.is_none(), "the update server is being asked already");
        let server = self.cfg.update.as_ref().context("the phone's update server is not known")?.server.clone();
        let probe = self.cfg.wlan.as_ref().context("the phone's WLAN is not brought up")?.probe.clone();
        match installed(self.cfg, &self.info) {
            Ok(installed) => {
                self.checker = Some(updates::Worker::start(updates::Task::Check { server, probe, installed }, self.servers.clone())?)
            }
            Err(e) => self.app.update_checked(Err(Unanswered::Failed(format!("{e:#}"))), Have::Nothing),
        }
        Ok(())
    }

    fn download(&mut self, release: Release, now: u64) -> Result<()> {
        ensure!(self.downloader.is_none(), "the full package is being downloaded already");
        let server = self.cfg.update.as_ref().context("the phone's update server is not known")?.server.clone();
        let probe = self.cfg.wlan.as_ref().context("the phone's WLAN is not brought up")?.probe.clone();
        let path = downloaded(&release);
        match installed(self.cfg, &self.info) {
            Ok(installed) => {
                let task = updates::Task::Download { server, probe, installed, release, path };
                self.downloader = Some(updates::Worker::start(task, self.servers.clone())?);
            }
            Err(e) => {
                let have = have(&self.app, &release);
                self.app.download_ended(DownloadEnd::Failed(Failure::Other(format!("{e:#}"))), have, now);
            }
        }
        Ok(())
    }

    fn enter_recovery(&mut self) -> Result<()> {
        if self.app.state.file_transfer && self.transfer.is_none() {
            match Transfer::start(self.cfg, &self.info, self.app.state.zone()) {
                Ok(t) => self.transfer = Some(t),
                Err(e) => {
                    let _ = skyward_sys::kmsg(&format!("file transfer did not start on entering recovery: {e:#}"));
                }
            }
        }
        skyward_sys::usb::set_adb(self.app.state.adb);
        skyward_sys::usb::set_mtp(self.transfer.is_some() && self.app.state.file_transfer);
        if !self.usb_host_active() {
            self.ensure_marble_udc_ready();
            skyward_sys::usb::switch(skyward_sys::usb::resting(), USB_TIMEOUT)?;
        }
        let slot = skyward_vab::current_slot()?.context("not an A/B phone")?;
        crate::prepare(self.cfg, slot, true)?;
        self.read_at = Instant::now();
        read_details(self.cfg, &mut self.info, &mut self.unread.details, &mut self.app)?;
        self.fastboot = false;
        self.was_usb_host = self.usb_host_active();
        self.app.enter_recovery();
        self.start_ksu_probe();
        self.refresh_merge(true)?;
        if let Some(w) = self.systems_worker.as_mut() {
            w.send(systems::Task::Resume);
        }
        self.resume_wlan()
    }

    fn file_transfer(&mut self, on: bool, now: u64) -> Result<()> {
        let rests = !self.fastboot && !self.sideloading && !self.usb_host_active();
        match (on, self.transfer.take()) {
            (true, None) => match Transfer::start(self.cfg, &self.info, self.app.state.zone()) {
                Ok(t) => {
                    self.transfer = Some(t);
                    if rests {
                        self.ensure_marble_udc_ready();
                        if !self.usb_host_active()
                            && let Err(e) = skyward_sys::usb::switch(skyward_sys::usb::resting(), USB_TIMEOUT)
                        {
                            skyward_sys::kmsg(&format!("the port did not take file transfer: {e:#}"))?;
                            self.app.report(&format!("{e:#}"), now);
                        }
                    }
                }
                Err(e) => {
                    skyward_sys::kmsg(&format!("file transfer did not start: {e:#}"))?;
                    self.app.file_transfer_failed(false, &skyward_ui::fmt::transfer_failed(self.app.state.lang, &format!("{e:#}")), now);
                }
            },
            (false, Some(t)) => {
                if let Err(e) = t.stop(rests) {
                    skyward_sys::kmsg(&format!("file transfer did not stop cleanly: {e:#}"))?;
                    self.app.report(&skyward_ui::fmt::transfer_left_on(self.app.state.lang, &format!("{e:#}")), now);
                }
            }
            (on, t) => unreachable!("the switch turned file transfer {on} while it was {}", t.is_some()),
        }
        Ok(())
    }

    fn reassert_mtp_adb(&mut self, now: u64) -> Result<()> {
        if self.app.state.file_transfer && self.transfer.is_none() {
            match Transfer::start(self.cfg, &self.info, self.app.state.zone()) {
                Ok(t) => self.transfer = Some(t),
                Err(e) => {
                    let _ = skyward_sys::kmsg(&format!("post-decrypt MTP service start failed: {e:#}"));
                }
            }
        }
        if !self.fastboot && !self.sideloading {
            skyward_sys::usb::set_adb(self.app.state.adb);
            skyward_sys::usb::set_mtp(self.transfer.is_some() && self.app.state.file_transfer);
            if !self.usb_host_active() {
                self.ensure_marble_udc_ready();
                if !self.usb_host_active()
                    && let Err(e) = skyward_sys::usb::switch(skyward_sys::usb::resting(), USB_TIMEOUT)
                {
                    let _ = skyward_sys::kmsg(&format!("post-decrypt USB switch failed: {e:#}"));
                    self.app.report(&format!("{e:#}"), now);
                }
            }
        }
        Ok(())
    }

    fn handle_runtime_request(&mut self, req: RuntimeRequest, now: u64) -> Result<()> {
        match req {
            RuntimeRequest::WakeGestures { double_tap } => {
                self.inputs.set_wake_gestures(double_tap);
            }
            RuntimeRequest::FormatData => {
                if self.any_storage_work_busy() {
                    self.app.report(busy_work_message(self.app.state.lang), now);
                    return Ok(());
                }
                if self.decryptor.is_some() {
                    self.app.report(self.app.state.lang.pick(DATA_OPENING), now);
                    return Ok(());
                }
                if !withhold(&mut self.transfer, &mut self.app, now)? {
                    return Ok(());
                }
                self.stop_measuring();
                self.eraser = Some(factory_reset(&mut self.app, false, false, None)?);
                self.erase_leaves = false;
            }
            RuntimeRequest::InstallKsuLkm { slot_b } => {
                if self.any_storage_work_busy() || self.decryptor.is_some() {
                    self.app.report(busy_work_message(self.app.state.lang), now);
                    return Ok(());
                }
                if !skyward_install::ksu::builtin_lkm_ready() {
                    let msg = self.app.state.lang.among(
                        "未找到内置 KernelSU LKM 模块",
                        "未找到內建 KernelSU LKM 模組",
                        "Built-in KernelSU LKM bundle is not available",
                    );
                    self.app.state.ksu_builtin_ready = false;
                    self.app.state.ksu_patching = false;
                    self.app.state.ksu_result = Some(Err(msg.into()));
                    self.app.refresh();
                    self.app.report(msg, now);
                    return Ok(());
                }
                let target_slot = if slot_b { skyward_vab::Slot::B } else { skyward_vab::Slot::A };
                let part_label = if slot_b {
                    self.app.state.ksu_part_b.clone()
                } else {
                    self.app.state.ksu_part_a.clone()
                };
                let starting = match text_locale(self.app.state.lang) {
                    TextLocale::Hans => format!("正在使用内置 LKM 修补 {part_label}…"),
                    TextLocale::Hant => format!("正在使用內建 LKM 修補 {part_label}…"),
                    TextLocale::En => format!("Patching {part_label} with built-in LKM…"),
                };
                match skyward_sys::worker::Worker::start("ksu-lkm", move |teller| {
                    let res = skyward_systems::install::ensure_installed()
                        .and_then(|_| {
                            skyward_install::ksu::install_lkm_to_slot(
                                Path::new(skyward_block::BY_NAME),
                                target_slot,
                                None,
                            )
                        })
                        .map_err(|e| format!("{e:#}"));
                    teller.tell(KsuOutcome::Manual(res));
                }) {
                    Ok(worker) => {
                        self.ksu_worker = Some(worker);
                        self.app.state.ksu_slot_b = slot_b;
                        self.app.state.ksu_patching = true;
                        self.app.state.ksu_result = None;
                        self.app.refresh();
                        self.app.report(&starting, now);
                    }
                    Err(e) => {
                        let why = format!("{e:#}");
                        let _ = skyward_sys::kmsg(&format!("manual KSU worker did not start: {why}"));
                        let err = format_manual_ksu_result(text_locale(self.app.state.lang), Err(&why))
                            .unwrap_err();
                        self.app.state.ksu_patching = false;
                        self.app.state.ksu_result = Some(Err(err.clone()));
                        self.app.refresh();
                        self.app.report(&err, now);
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn ksu_told(&mut self, now: u64) -> Result<()> {
        let Some(done) = self.ksu_worker.as_ref().and_then(|w| w.events().pop()) else {
            if self.ksu_worker.as_ref().is_some_and(skyward_sys::worker::Worker::ended) {
                let _ = skyward_sys::kmsg("KernelSU worker terminated unexpectedly");
                self.ksu_worker = None;
                if !self.app.display_on() {
                    self.app.wake(now);
                    self.app.redraw();
                }
                let err = self.app.state.lang.among(
                    "KernelSU 修补线程异常退出",
                    "KernelSU 修補執行緒異常退出",
                    "KernelSU patch worker terminated unexpectedly",
                );
                if self.app.state.ksu_patching {
                    self.app.state.ksu_patching = false;
                    self.app.state.ksu_result = Some(Err(err.into()));
                } else {
                    self.app.state.auto_ksu_note = Some(err.into());
                    self.app.state.auto_ksu_failed = true;
                }
                self.app.refresh();
                self.app.report(err, now);
                self.start_ksu_probe();
            }
            return Ok(());
        };
        self.ksu_worker = None;
        if !self.app.display_on() {
            self.app.wake(now);
            self.app.redraw();
        }
        let locale = text_locale(self.app.state.lang);
        match done {
            KsuOutcome::Manual(res) => {
                let formatted = match &res {
                    Ok((partition, lkm)) => format_manual_ksu_result(locale, Ok((partition, lkm))),
                    Err(why) => format_manual_ksu_result(locale, Err(why)),
                };
                let msg = match &formatted {
                    Ok(m) | Err(m) => m.clone(),
                };
                self.app.state.ksu_patching = false;
                self.app.state.ksu_result = Some(formatted);
                self.app.refresh();
                let _ = skyward_sys::kmsg(&msg);
                self.app.report(&msg, now);
            }
            KsuOutcome::Auto { results, leave_after } => {
                let (note, failed) = summarize_auto_ksu(locale, &results);
                self.app.state.auto_ksu_failed = failed;
                self.app.state.auto_ksu_note = note.clone();
                self.app.refresh();
                if let Some(note) = note {
                    let _ = skyward_sys::kmsg(&format!("auto KernelSU: {note}"));
                    self.app.report(&note, now);
                }
                if leave_after {
                    self.leave_at = Some(now + LEAVE_AFTER_MS);
                }
            }
        }
        self.start_ksu_probe();
        Ok(())
    }

    pub(super) fn start_ksu_probe(&mut self) {
        refresh_ksu_meta(&mut self.app);
        if self.ksu_probe.is_some() || self.ksu_worker.is_some() {
            return;
        }
        match skyward_sys::worker::Worker::start("ksu-probe", move |teller| {
            let by_name = Path::new(skyward_block::BY_NAME);
            let slot_a = skyward_install::ksu::inspect_slot_ksu(by_name, skyward_vab::Slot::A)
                .ok()
                .map(|st| st.installed);
            let slot_b = skyward_install::ksu::inspect_slot_ksu(by_name, skyward_vab::Slot::B)
                .ok()
                .map(|st| st.installed);
            teller.tell((slot_a, slot_b));
        }) {
            Ok(worker) => self.ksu_probe = Some(worker),
            Err(e) => {
                let _ = skyward_sys::kmsg(&format!("KSU slot probe did not start: {e:#}"));
            }
        }
    }

    pub(super) fn ksu_probe_told(&mut self) {
        if let Some((slot_a, slot_b)) = self.ksu_probe.as_ref().and_then(|w| w.events().pop()) {
            self.ksu_probe = None;
            self.app.state.ksu_slot_a_installed = slot_a;
            self.app.state.ksu_slot_b_installed = slot_b;
            self.app.refresh();
        } else if self.ksu_probe.as_ref().is_some_and(skyward_sys::worker::Worker::ended) {
            self.ksu_probe = None;
        }
    }

    fn adb(&mut self, on: bool, now: u64) -> Result<()> {
        skyward_sys::usb::set_adb(on);
        skyward_sys::kmsg(if on { "adb is turned on" } else { "adb is turned off" })?;
        if !self.fastboot && !self.sideloading && !self.usb_host_active() {
            if on {
                self.ensure_marble_udc_ready();
            }
            if !self.usb_host_active()
                && let Err(e) = skyward_sys::usb::switch(skyward_sys::usb::resting(), USB_TIMEOUT)
            {
                skyward_sys::kmsg(&format!("the port did not go over to adb turned {}: {e:#}", if on { "on" } else { "off" }))?;
                self.app.report(&format!("{e:#}"), now);
            }
        }
        Ok(())
    }
}

pub(super) fn refresh_ksu_meta(app: &mut App) {
    app.state.ksu_builtin_ready = skyward_install::ksu::builtin_lkm_ready();
    app.state.ksu_detected_lkm = skyward_install::ksu::find_default_lkm()
        .map(|p| p.to_string_lossy().into_owned());
    let by_name = Path::new(skyward_block::BY_NAME);
    if let Ok((name_a, _)) = skyward_install::ksu::select_target_partition(by_name, skyward_vab::Slot::A) {
        app.state.ksu_part_a = name_a;
    }
    if let Ok((name_b, _)) = skyward_install::ksu::select_target_partition(by_name, skyward_vab::Slot::B) {
        app.state.ksu_part_b = name_b;
    }
}

pub(super) fn refresh_fstab_ui_state(app: &mut App, current_slot: Option<skyward_vab::Slot>) {
    let logical_sizes: std::collections::BTreeMap<String, u64> = current_slot
        .and_then(|slot| skyward_vab::slot_sizes(slot).ok())
        .map(|v| v.into_iter().collect())
        .unwrap_or_default();
    if let Ok(discovered) = fstab::backupable_partitions() {
        let prev: std::collections::BTreeMap<String, bool> = app
            .state
            .fstab_partitions
            .iter()
            .map(|p| (p.name.clone(), p.selected))
            .collect();
        app.state.fstab_partitions = discovered
            .into_iter()
            .map(|p| {
                let size = if p.logical && p.size == 0 {
                    logical_sizes.get(&p.name).copied().unwrap_or(0)
                } else {
                    p.size
                };
                let selected = prev.get(&p.name).copied().unwrap_or(false);
                FstabBackupPart {
                    name: p.name,
                    mount_point: p.mount_point,
                    filesystem: p.filesystem,
                    device: p.device,
                    logical: p.logical,
                    is_userdata: p.is_userdata,
                    size,
                    selected,
                }
            })
            .collect();
    }
    app.refresh();
}

#[cfg(test)]
mod tests {
    use super::*;
    use skyward_ui::app::LOGS;

    fn names_in(folder: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(folder).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    }

    #[test]
    fn on_the_phone_an_export_holds_the_logs_chosen_and_what_is_known_of_the_phone() {
        let into = Path::new(skyward_sys::RUN).join(format!("logs-test-{}", std::process::id()));
        let sources = log_sources().unwrap();
        assert!(sources.system, "logd runs beside the recovery");
        let device = skyward_info::DeviceInfo::of_config(&DeviceConfig::load("/skyward/device.toml").unwrap(), None).report(&skyward_info::reported_props());
        assert!(device.contains("[init.svc.logd]: [running]"), "the services init runs are told: {device}");
        assert!(!device.contains(&skyward_sys::prop("ro.serialno").unwrap()), "and nothing that tells this phone from another");

        let all = export_logs(&LOGS, &device, &into.join("all"), &TimeZone::UTC).unwrap();
        assert_eq!(fs::read_to_string(all.join("device.txt")).unwrap(), device);
        assert!(!fs::read(all.join("recovery.log")).unwrap().is_empty());
        assert!(!fs::read(all.join("kernel.log")).unwrap().is_empty());
        let logcat = fs::read_to_string(all.join("logcat.log")).unwrap();
        assert!(logcat.starts_with("--------- beginning of "), "as logcat prints what logd keeps: {}", logcat.lines().next().unwrap_or_default());
        match sources.kept {
            0 => assert!(!all.join(KEPT_RECORDS).exists(), "a kernel that kept nothing leaves no folder"),
            kept => assert_eq!(names_in(&all.join(KEPT_RECORDS)).len(), kept),
        }

        let one = export_logs(&[Log::Kernel], &device, &into.join("one"), &TimeZone::UTC).unwrap();
        assert_eq!(names_in(&one), ["device.txt", "kernel.log"], "only what is chosen, with the phone's details");
        fs::remove_dir_all(&into).unwrap();
    }
}
