pub use crate::orig_pages::*;

use crate::app::{
    slider_place, Action, BackupField, Confirm, Data, Dock, Frame, Hit, Install,
    Place, Screen, SkywardEnd, SkywardJob, Slider, Source, State, Switch, Target, UsbDrive, Wipe,
    BACKUP_PARTS, SCREEN_OFF, WIPES,
};
use crate::canvas::Canvas;
use crate::color::Rgba;
use crate::fmt;
use crate::geom::Rect;
use crate::icons::Icon;
use crate::lang::{Lang, Text};
use crate::texts;
use crate::widgets::{self, Caption, DockButton, Row, Trail};
use skyward_info::VERSION;
use skyward_install::Outcome;

const BLUE: Rgba = Rgba::rgb(0x34, 0x82, 0xff);
const GREEN: Rgba = Rgba::rgb(0x1d, 0xcd, 0x3a);
const PURPLE: Rgba = Rgba::rgb(0x77, 0x67, 0xf9);
const SLATE: Rgba = Rgba::rgb(0x8c, 0x9d, 0xb0);
const ORANGE: Rgba = Rgba::rgb(0xff, 0x69, 0x00);
const RED: Rgba = Rgba::rgb(0xfa, 0x38, 0x2e);

const WIPE_GROUPS: [(Text, &[Wipe]); 2] = [
    (texts::wipe::SINGLE, &[Wipe::AppData, Wipe::Media, Wipe::Modules]),
    (
        texts::wipe::FREE_SPACE,
        &[Wipe::AppCaches, Wipe::SystemCaches, Wipe::Art, Wipe::Logs, Wipe::Updates, Wipe::Cache],
    ),
];

fn hits(rects: &[Rect], actions: &[Action]) -> Vec<Hit> {
    rects.iter().zip(actions).map(|(&rect, &action)| Hit { rect, action }).collect()
}

pub fn render(screen: Screen, cx: &Ctx) -> Frame {
    match screen {
        Screen::FormatData => format_data_page(cx),
        Screen::KsuLkm => ksu_lkm_page(cx),
        Screen::Settings => settings(cx),
        Screen::Wipe => wipe(cx),
        Screen::Backup => backup(cx),
        Screen::Install => install(cx),
        Screen::Installing => installing(cx),
        Screen::Advanced => advanced(cx),
        _ => crate::orig_pages::render(screen, cx),
    }
}

pub(crate) fn format_data_page(cx: &Ctx) -> Frame {
    let (t, f, s, l) = (cx.t, cx.f, cx.state, cx.state.lang);
    let top = t.m.content_top;
    let (c, out) = crate::orig_pages::grow_page(cx, |mut c| {
        let mut out = Vec::new();
        let warn = l.among(
            "此操作将直接格式化 /data 分区（重建 f2fs/ext4 文件系统并清除全部内部存储文件与 FBEv2 加密密钥），操作不可撤销。",
            "此操作將直接格式化 /data 分區（重建檔案系統並清除全部內部儲存與 FBEv2 加密金鑰），無法復原。",
            "This formats the /data partition directly (recreating the filesystem and erasing all internal storage and FBEv2 encryption keys). This cannot be undone.",
        );
        let y = widgets::paragraph(&mut c, t, f, top, warn);
        let cancel_label = l.among("返回清除数据页", "返回清除資料頁", "Back to Wipe");
        let back_list = widgets::list(
            &mut c,
            t,
            f,
            y + t.m.card_gap,
            &[Row::new(cancel_label).icon(SLATE, Icon::Folder)],
        );
        out.extend(hits(&back_list.rows, &[Action::CloseCustomScreen]));
        let (slide_label, danger) = confirm_label(Confirm::FormatData, s);
        let track = widgets::confirm(&mut c, t, f, back_list.bottom + t.m.dp(24.0), &slide_label, danger, s.confirm);
        out.push(Hit { rect: track, action: Action::Confirm(Confirm::FormatData) });
        (c, track.y + track.h, out)
    });
    let title = l.among("格式化 Data 分区", "格式化 Data 分區", "Format Data");
    Frame::new(t, c, out, title, top)
}

fn slot_ksu_subtitle(l: Lang, installed: Option<bool>) -> &'static str {
    match installed {
        Some(true) => l.among(
            "当前状态：已安装 KernelSU（滑动可用内置 6.6 模块重新修补）",
            "目前狀態：已安裝 KernelSU（滑動可用內建 6.6 模組重新修補）",
            "Status: KernelSU installed (slide to re-patch with built-in 6.6 LKM)",
        ),
        Some(false) => l.among(
            "当前状态：未安装 KernelSU（将直接使用内置 6.6 模块修补）",
            "目前狀態：未安裝 KernelSU（將直接使用內建 6.6 模組修補）",
            "Status: KernelSU not installed (will patch directly with built-in 6.6 LKM)",
        ),
        None => l.among(
            "当前状态：将直接使用内置 6.6 模块修补",
            "目前狀態：將直接使用內建 6.6 模組修補",
            "Status: Will patch directly with built-in 6.6 LKM",
        ),
    }
}

pub(crate) fn ksu_lkm_page(cx: &Ctx) -> Frame {
    let (t, f, s, l) = (cx.t, cx.f, cx.state, cx.state.lang);
    let top = t.m.content_top;
    let title = l.among("修补 KernelSU (内置 6.6)", "修補 KernelSU (內建 6.6)", "Patch KernelSU (Built-in 6.6)");
    let target_part = if s.ksu_slot_b { &s.ksu_part_b } else { &s.ksu_part_a };
    let lkm_available = s.ksu_builtin_ready || s.ksu_detected_lkm.is_some();

    let (c, out) = crate::orig_pages::grow_page(cx, |mut c| {
        let mut out = Vec::new();
        if s.ksu_patching {
            let title_row = format!(
                "{} {target_part}",
                l.among("正在修补", "正在修補", "Patching")
            );
            let sub = l.among(
                "正在注入内置 Linux 6.6 kernelsu.ko 并重建 AVB 校验，请勿重启或断电",
                "正在注入內建 Linux 6.6 kernelsu.ko 並重建 AVB 校驗，請勿重啟或斷電",
                "Injecting built-in Linux 6.6 kernelsu.ko and rebuilding AVB footer; do not reboot or power off",
            );
            let card = widgets::list(
                &mut c,
                t,
                f,
                top,
                &[Row::new(&title_row).icon(BLUE, Icon::Shield).subtitle(sub).trail(Trail::None)],
            );
            return (c, card.bottom, out);
        }

        let desc = l.among(
            "直接修补目标槽位引导分区：若未安装 KernelSU，将直接使用内置 Linux 6.6 kernelsu.ko 与 ksuinit 注入 Ramdisk，并重建 AVB 校验尾块后刷回。",
            "直接修補目標槽位引導分區：若未安裝 KernelSU，將直接使用內建 Linux 6.6 kernelsu.ko 與 ksuinit 注入 Ramdisk，並重建 AVB 尾塊後刷回。",
            "Directly patches the target slot boot image: uses the built-in Linux 6.6 kernelsu.ko and ksuinit to patch the ramdisk and rebuilds the AVB hash footer.",
        );
        let mut y = widgets::paragraph(&mut c, t, f, top, desc);

        if let Some(res) = &s.ksu_result {
            let (color, heading, detail, show_reboot) = match res {
                Ok(msg) => (
                    GREEN,
                    l.among("修补完成", "修補完成", "Patch Complete"),
                    msg.as_str(),
                    true,
                ),
                Err(err) => (
                    RED,
                    l.among("修补失败", "修補失敗", "Patch Failed"),
                    err.as_str(),
                    false,
                ),
            };
            let status_list = widgets::list(
                &mut c,
                t,
                f,
                y + t.m.card_gap,
                &[Row::new(heading).icon(color, Icon::Shield).subtitle(detail).trail(Trail::None)],
            );
            y = status_list.bottom;
            if show_reboot {
                let reboot_list = widgets::list(
                    &mut c,
                    t,
                    f,
                    y + t.m.card_gap,
                    &[Row::new(l.pick(texts::installed::REBOOT_TO_SYSTEM)).icon(ORANGE, Icon::Power)],
                );
                out.extend(hits(&reboot_list.rows, &[Action::RebootTo(Target::System)]));
                y = reboot_list.bottom;
            }
        }

        let slot_heading = l.among("目标引导分区", "目標引導分區", "Target Boot Partition");
        y = widgets::section(&mut c, t, f, y, slot_heading);
        let slot_a_title = format!("{} ({})", l.among("槽位 A", "槽位 A", "Slot A"), s.ksu_part_a);
        let slot_b_title = format!("{} ({})", l.among("槽位 B", "槽位 B", "Slot B"), s.ksu_part_b);
        let sub_a = slot_ksu_subtitle(l, s.ksu_slot_a_installed);
        let sub_b = slot_ksu_subtitle(l, s.ksu_slot_b_installed);
        let slots = widgets::list(
            &mut c,
            t,
            f,
            y,
            &[
                Row::new(&slot_a_title).subtitle(sub_a).trail(Trail::Check(!s.ksu_slot_b)),
                Row::new(&slot_b_title).subtitle(sub_b).trail(Trail::Check(s.ksu_slot_b)),
            ],
        );
        out.extend(hits(&slots.rows, &[Action::SelectKsuSlot(false), Action::SelectKsuSlot(true)]));

        let lkm_heading = l.among("内置 6.6 LKM 组件", "內建 6.6 LKM 組件", "Built-in 6.6 LKM Bundle");
        let y = widgets::section(&mut c, t, f, slots.bottom, lkm_heading);
        let (badge_color, lkm_sub) = if s.ksu_builtin_ready {
            (
                GREEN,
                l.among(
                    "内置 Linux 6.6 模块已就绪 (/skyward/lkm/kernelsu.ko + ksuinit)，无需手动选择文件",
                    "內建 Linux 6.6 模組已就緒 (/skyward/lkm/kernelsu.ko + ksuinit)，無需手動選擇檔案",
                    "Built-in Linux 6.6 bundle ready (/skyward/lkm/kernelsu.ko + ksuinit), no file selection needed",
                ),
            )
        } else if let Some(det) = s.ksu_detected_lkm.as_deref() {
            (GREEN, det)
        } else {
            (
                ORANGE,
                l.among(
                    "未检测到 /skyward/lkm/kernelsu.ko",
                    "未偵測到 /skyward/lkm/kernelsu.ko",
                    "Built-in /skyward/lkm/kernelsu.ko not found",
                ),
            )
        };
        let info_list = widgets::list(
            &mut c,
            t,
            f,
            y,
            &[Row::new("KernelSU 6.6 (kernelsu.ko + ksuinit)")
                .icon(badge_color, Icon::Shield)
                .subtitle(lkm_sub)
                .trail(Trail::None)],
        );
        let cancel_label = l.among("返回高级设置", "返回進階設定", "Back to Advanced");
        let back_list = widgets::list(
            &mut c,
            t,
            f,
            info_list.bottom + t.m.card_gap,
            &[Row::new(cancel_label).icon(SLATE, Icon::Folder)],
        );
        out.extend(hits(&back_list.rows, &[Action::CloseCustomScreen]));
        let bottom = if lkm_available {
            let (slide_label, danger) = confirm_label(Confirm::PatchKsu, s);
            let track = widgets::confirm(&mut c, t, f, back_list.bottom + t.m.dp(24.0), &slide_label, danger, s.confirm);
            out.push(Hit { rect: track, action: Action::Confirm(Confirm::PatchKsu) });
            track.y + track.h
        } else {
            widgets::footnote(
                &mut c,
                t,
                f,
                back_list.bottom,
                l.among(
                    "内置 KernelSU 6.6 模块缺失，当前无法执行修补。",
                    "內建 KernelSU 6.6 模組缺失，目前無法執行修補。",
                    "Built-in KernelSU 6.6 module is missing; patching is unavailable.",
                ),
            )
        };
        (c, bottom, out)
    });
    Frame { back: !s.ksu_patching, ..Frame::new(t, c, out, title, top) }
}

fn skyward_value(cx: &Ctx) -> Option<&'static str> {
    let (s, l) = (cx.state, cx.state.lang);
    if s.updating_skyward() {
        return Some(l.pick(texts::skyward_update::UPDATING));
    }
    match (s.skyward_newest(), &s.skyward_job) {
        (_, Some(SkywardJob { outcome: Some(SkywardEnd::Updated(_)), .. })) => {
            Some(l.pick(texts::skyward_update::UPDATED))
        }
        (Some(n), _) if n.newer && n.build.is_some() => Some(l.pick(texts::update::NEW_VERSION)),
        _ => None,
    }
}

fn update_value(cx: &Ctx) -> &'static str {
    let (s, l) = (cx.state, cx.state.lang);
    if let Some(job) = s.download.as_ref().filter(|job| job.outcome.is_none()) {
        return l.pick(if job.waiting { texts::update::WAITING_NETWORK } else { texts::update::DOWNLOADING });
    }
    if s.newest().is_some_and(|r| cx.info.os_version.as_deref() != Some(r.version.as_str())) {
        return l.pick(texts::update::NEW_VERSION);
    }
    fmt::update_value(l, &s.update)
}

pub fn settings(cx: &Ctx) -> Frame {
    let (t, f, s, l) = (cx.t, cx.f, cx.state, cx.state.lang);
    let top = t.m.content_top;
    let (c, out) = crate::orig_pages::grow_page(cx, |mut c| {
        let mut out = Vec::new();
        let themes = widgets::theme_picker(&mut c, t, f, l, top + t.m.dp(8.9));
        out.extend(hits(&themes.rows, &[Action::Theme { dark: false }, Action::Theme { dark: true }]));
        let mut y = widgets::section(&mut c, t, f, themes.bottom, l.pick(texts::settings::BRIGHTNESS));
        let off = fmt::screen_off(l, SCREEN_OFF[s.screen_off]);
        let below = Row::new(l.pick(texts::page::SCREEN_TIMEOUT)).trail(Trail::Value(&off));
        let slider = widgets::slider_card(
            &mut c,
            t,
            f,
            y,
            Caption::Sun,
            l.pick(texts::settings::SCREEN_BRIGHTNESS),
            slider_place(s.brightness),
            Some(below),
        );
        out.push(Hit { rect: slider.track, action: Action::Slider(Slider::Brightness) });
        if let Some(r) = slider.below {
            out.push(Hit { rect: r, action: Action::Open(Screen::ScreenOff) });
        }

        y = widgets::section(&mut c, t, f, slider.bottom, l.pick(texts::settings::VIBRATION));
        let below = Row::new(l.pick(texts::settings::TOUCH_VIBRATION)).trail(Trail::Switch(s.vibrate));
        let vibration = widgets::slider_card(
            &mut c,
            t,
            f,
            y,
            Caption::Vibrate,
            l.pick(texts::settings::VIBRATION_INTENSITY),
            s.vibration,
            Some(below),
        );
        out.push(Hit { rect: vibration.track, action: Action::Slider(Slider::Vibration) });
        if let Some(r) = vibration.below {
            out.push(Hit { rect: r, action: Action::Toggle(Switch::Vibrate) });
        }
        y = widgets::section(&mut c, t, f, vibration.bottom, l.pick(texts::settings::GENERAL));
        let general = widgets::list(
            &mut c,
            t,
            f,
            y,
            &[
                Row::new(l.pick(texts::page::LANGUAGE)).icon(BLUE, Icon::Globe).trail(Trail::Value(l.name())),
                Row::new(l.pick(texts::page::TIME_ZONE)).icon(ORANGE, Icon::Clock).trail(Trail::Value(s.zone_name())),
            ],
        );
        out.extend(hits(&general.rows, &[Action::Open(Screen::Language), Action::Open(Screen::TimeZone)]));
        y = widgets::section(&mut c, t, f, general.bottom, "USB");
        let usb = widgets::list(
            &mut c,
            t,
            f,
            y,
            &[Row::new(l.pick(texts::settings::FILE_TRANSFER)).icon(BLUE, Icon::Usb).trail(Trail::Switch(s.file_transfer))],
        );
        out.extend(hits(&usb.rows, &[Action::Toggle(Switch::FileTransfer)]));
        y = widgets::footnote(&mut c, t, f, usb.bottom, l.pick(texts::settings::FILE_TRANSFER_NOTE));
        let adb = widgets::list(
            &mut c,
            t,
            f,
            y + t.m.card_gap,
            &[Row::new(l.pick(texts::settings::ADB)).icon(GREEN, Icon::Terminal).trail(Trail::Switch(s.adb))],
        );
        out.extend(hits(&adb.rows, &[Action::Toggle(Switch::Adb)]));
        y = widgets::footnote(&mut c, t, f, adb.bottom, l.pick(texts::settings::ADB_NOTE));
        y = widgets::section(&mut c, t, f, y, l.among("屏幕唤醒手势", "螢幕喚醒手勢", "Wake Gestures"));
        let gestures = widgets::list(
            &mut c,
            t,
            f,
            y,
            &[Row::new(l.among("双击亮屏 (DT2W)", "雙擊亮屏 (DT2W)", "Double Tap to Wake (DT2W)"))
                .subtitle(l.among("息屏时快速双击触摸屏唤醒显示", "息屏時快速雙擊觸控螢幕喚醒顯示", "Wake screen with a double tap"))
                .trail(Trail::Switch(s.double_tap_wake))],
        );
        out.extend(hits(&gestures.rows, &[Action::Toggle(Switch::DoubleTapWake)]));
        y = widgets::section(&mut c, t, f, gestures.bottom, l.pick(texts::settings::DEBUGGING));
        let debug = widgets::list(
            &mut c,
            t,
            f,
            y,
            &[Row::new(l.pick(texts::page::TERMINAL)).icon(SLATE, Icon::Terminal)],
        );
        out.extend(hits(&debug.rows, &[Action::Open(Screen::Terminal)]));
        y = widgets::section(&mut c, t, f, debug.bottom, l.pick(texts::settings::ABOUT));
        let mut rows = vec![Row::new(l.pick(texts::page::ABOUT)).trail(Trail::Value(VERSION))];
        let mut opens = vec![Action::Open(Screen::About)];
        if s.offers(Screen::SkywardUpdate) {
            let row = Row::new(l.pick(texts::page::SKYWARD_UPDATE));
            rows.push(match skyward_value(cx) {
                Some(value) => row.trail(Trail::Value(value)),
                None => row,
            });
            opens.push(Action::Open(Screen::SkywardUpdate));
        }
        let about = widgets::list(&mut c, t, f, y, &rows);
        out.extend(hits(&about.rows, &opens));
        (c, about.bottom, out)
    });
    Frame::new(t, c, out, l.pick(texts::page::SETTINGS), top)
}

fn wipe_row(w: Wipe, s: &State) -> (&'static str, String) {
    use texts::wipe::{part, what};
    let l = s.lang;
    let (title, what): (Text, String) = match w {
        Wipe::Modules => (part::MODULES, l.pick(what::MODULES).into()),
        Wipe::AppData => (part::APP_DATA, l.pick(what::APP_DATA).into()),
        Wipe::Media if s.keeps_backups() => (part::MEDIA, l.pick(what::MEDIA_KEEPING).into()),
        Wipe::Media => (part::MEDIA, l.pick(what::MEDIA).into()),
        Wipe::AppCaches => (part::APP_CACHES, l.pick(what::APP_CACHES).into()),
        Wipe::SystemCaches => (part::SYSTEM_CACHES, l.pick(what::SYSTEM_CACHES).into()),
        Wipe::Art => (part::ART, l.pick(what::ART).into()),
        Wipe::Logs => match s.phone_logs {
            0 => (part::LOGS, l.pick(what::LOGS).into()),
            n => (part::LOGS, what::logs_and_own(l, n as u64)),
        },
        Wipe::Updates => (part::UPDATES, l.pick(what::UPDATES).into()),
        Wipe::Cache => (part::CACHE, l.pick(what::CACHE).into()),
    };
    (l.pick(title), what)
}

pub fn wipe(cx: &Ctx) -> Frame {
    let (t, f, s, l) = (cx.t, cx.f, cx.state, cx.state.lang);
    let chosen = |w: Wipe| s.wipe[WIPES.iter().position(|&x| x == w).expect("every choice is one of WIPES")];
    let top = t.m.content_top;
    let (c, out) = crate::orig_pages::grow_page(cx, |mut c| {
        let mut out = Vec::new();
        let reset = widgets::list(
            &mut c,
            t,
            f,
            top,
            &[Row::new(l.pick(texts::wipe::RESET)).subtitle(l.pick(texts::wipe::RESET_SUB))],
        );
        out.extend(hits(&reset.rows, &[Action::Open(Screen::FactoryReset)]));

        let fmt_list = widgets::list(
            &mut c,
            t,
            f,
            reset.bottom + t.m.card_gap,
            &[Row::new(l.among("格式化 Data 分区", "格式化 Data 分區", "Format Data Partition"))
                .icon(RED, Icon::Mount)
                .subtitle(l.among(
                    "直接格式化 /data 分区并重建文件系统与加密密钥",
                    "直接格式化 /data 分區並重建檔案系統與加密金鑰",
                    "Format /data directly and recreate filesystem & encryption keys",
                ))],
        );
        out.extend(hits(&fmt_list.rows, &[Action::OpenFormatData]));

        let mut y = fmt_list.bottom;
        let (backups, bytes) = s.storage_backups();
        let kept = texts::wipe::backups_kept(l, backups as u64, fmt::bytes(bytes));
        for (title, items) in WIPE_GROUPS {
            let offered = |w: &Wipe| match w {
                Wipe::Cache => s.cache_partition,
                Wipe::Modules => s.sizes.modules,
                _ => true,
            };
            let shown: Vec<Wipe> = items.iter().copied().filter(offered).collect();
            let below = widgets::section(&mut c, t, f, y, l.pick(title));
            let lines: Vec<(&str, String, String)> = shown
                .iter()
                .map(|&w| {
                    let (name, sub) = wipe_row(w, s);
                    (name, sub, s.wipe_size(w).map(fmt::bytes).unwrap_or_default())
                })
                .collect();
            let mut rows = Vec::new();
            let mut acts = Vec::new();
            for (&w, (name, sub, size)) in shown.iter().zip(&lines) {
                rows.push(Row::new(name).subtitle(sub).trail(Trail::CheckValue(size, Some(chosen(w)))));
                acts.push(Action::WipeItem(w));
                if w == Wipe::Media && backups > 0 {
                    rows.push(Row::new(l.pick(texts::wipe::KEEP_BACKUPS)).subtitle(&kept).trail(Trail::Switch(s.keep_backups)));
                    acts.push(Action::Toggle(Switch::KeepBackups));
                }
            }
            let list = widgets::list(&mut c, t, f, below, &rows);
            out.extend(hits(&list.rows, &acts));
            y = list.bottom;
        }
        let mut y = widgets::footnote(&mut c, t, f, y, l.pick(texts::wipe::FREES_NOTE));
        y = widgets::footnote(&mut c, t, f, y, l.pick(texts::wipe::NOTE));
        if let (n @ 1.., bytes @ 1..) = s.wipe_chosen() {
            y = widgets::footnote(&mut c, t, f, y, &texts::wipe::chosen(l, n as u64, fmt::bytes(bytes)));
        }
        let (label, danger) = confirm_label(Confirm::Wipe, cx.state);
        let track = widgets::confirm(&mut c, t, f, y + t.m.dp(24.0), &label, danger, s.confirm);
        out.push(Hit { rect: track, action: Action::Confirm(Confirm::Wipe) });
        (c, track.y + track.h, out)
    });
    Frame::new(t, c, out, l.pick(texts::page::WIPE), top)
}

fn place_name(l: Lang, place: Place) -> &'static str {
    l.pick(match place {
        Place::Storage => texts::place::STORAGE,
        Place::UsbDrive => texts::place::USB_DRIVE,
    })
}

fn name_rows(c: &mut Canvas, cx: &Ctx, y: f32, name: Option<&str>, note: Option<&str>, out: &mut Vec<Hit>) -> f32 {
    let (t, f, l) = (cx.t, cx.f, cx.state.lang);
    use texts::backup::naming as said;
    let y = widgets::section(c, t, f, y, l.pick(said::TITLE));
    let unset = l.pick(said::UNSET);
    let rows = [
        Row::new(l.pick(said::NAME)).subtitle(name.unwrap_or(unset)),
        Row::new(l.pick(said::NOTE)).subtitle(note.unwrap_or(unset)),
    ];
    let list = widgets::list(c, t, f, y, &rows);
    out.extend(hits(
        &list.rows,
        &[Action::NameBackup(BackupField::Name), Action::NameBackup(BackupField::Note)],
    ));
    list.bottom
}

pub fn backup(cx: &Ctx) -> Frame {
    let (t, f, s, i, l) = (cx.t, cx.f, cx.state, cx.info, cx.state.lang);
    let top = t.m.content_top;
    let (c, out) = crate::orig_pages::grow_page(cx, |mut c| {
        let mut out = Vec::new();
        let mut y = top;
        if !s.fstab_partitions.is_empty() {
            let header = l.among(
                "fstab 可备份分区（自由多选）",
                "fstab 可備份分區（自由多選）",
                "fstab Partitions (Free Multi-select)",
            );
            let sy = widgets::section_first(&mut c, t, f, y, header);
            let all_on = s.fstab_partitions.iter().all(|p| p.selected);
            let toggle_label = if all_on {
                l.among("取消全选 fstab 分区", "取消全選 fstab 分區", "Clear All fstab Partitions")
            } else {
                l.among("全选 fstab 分区", "全選 fstab 分區", "Select All fstab Partitions")
            };
            let subs: Vec<String> = s
                .fstab_partitions
                .iter()
                .map(|p| {
                    if p.size > 0 {
                        format!("{} · {} · {}", p.mount_point, p.filesystem, fmt::bytes(p.size))
                    } else {
                        format!("{} · {}", p.mount_point, p.filesystem)
                    }
                })
                .collect();
            let mut fstab_rows = Vec::with_capacity(s.fstab_partitions.len() + 1);
            let mut fstab_acts = Vec::with_capacity(s.fstab_partitions.len() + 1);
            fstab_rows.push(Row::new(toggle_label).trail(Trail::Check(all_on)));
            fstab_acts.push(Action::SelectAllFstabParts(!all_on));
            for (idx, (p, sub)) in s.fstab_partitions.iter().zip(&subs).enumerate() {
                fstab_rows.push(Row::new(&p.name).subtitle(sub).trail(Trail::Check(p.selected)));
                fstab_acts.push(Action::ToggleFstabPart(idx));
            }
            let dyn_list = widgets::list(&mut c, t, f, sy, &fstab_rows);
            out.extend(hits(&dyn_list.rows, &fstab_acts));
            y = widgets::section(&mut c, t, f, dyn_list.bottom, l.pick(texts::backup::CONTENTS));
        } else {
            y = widgets::section_first(&mut c, t, f, y, l.pick(texts::backup::CONTENTS));
        }

        let system = fmt::snapshot_backup_note(l, &i.snapshot).unwrap_or(l.pick(texts::backup::SYSTEM_HOLDS));
        let (data, media) = match s.data == Data::Open {
            true => (texts::backup::DATA_HOLDS, texts::backup::MEDIA_HOLDS),
            false => (texts::backup::DATA_HOLDS_LOCKED, texts::backup::MEDIA_HOLDS_LOCKED),
        };
        let boot = l.pick(texts::backup::BOOT_HOLDS);
        let modem = l.pick(texts::backup::MODEM_HOLDS);
        let subs = [boot, system, l.pick(data), l.pick(media), modem];
        let rows: Vec<Row> = BACKUP_PARTS
            .iter()
            .zip(subs)
            .enumerate()
            .map(|(k, (name, sub))| Row::new(l.pick(*name)).subtitle(sub).trail(Trail::Check(s.backup[k])))
            .collect();
        let parts = widgets::list(&mut c, t, f, y, &rows);
        out.extend(hits(&parts.rows, &[0, 1, 2, 3, 4].map(Action::BackupPart)));
        let y = widgets::section(&mut c, t, f, parts.bottom, l.pick(texts::backup::SAVE_TO));
        let storage = match (s.data.storage_open(), i.storage.and_then(|storage| storage.free).map(fmt::gb)) {
            (true, Some(free)) => texts::backup::free(l, free),
            (true, None) => l.pick(texts::backup::FREE_UNKNOWN).to_string(),
            (false, _) if s.data == Data::Erased => l.pick(texts::data::ERASED).to_string(),
            (false, _) => l.pick(texts::decrypt::NEEDED).to_string(),
        };
        let usb = l.pick(match &s.usb_drive {
            Some(UsbDrive::Shown) => texts::backup::CONNECTED,
            Some(UsbDrive::Unreadable(_)) => texts::usb_drive::UNREADABLE,
            None => texts::usb_drive::WANTED,
        });
        let places = widgets::list(
            &mut c,
            t,
            f,
            y,
            &[
                Row::new(place_name(l, Place::Storage)).subtitle(&storage).trail(Trail::Check(s.backup_to == Place::Storage)),
                Row::new(place_name(l, Place::UsbDrive)).subtitle(usb).trail(Trail::Check(s.backup_to == Place::UsbDrive)),
            ],
        );
        out.extend(hits(&places.rows, &[Action::BackupTo(Place::Storage), Action::BackupTo(Place::UsbDrive)]));
        let named = name_rows(&mut c, cx, places.bottom, s.backup_name.as_deref(), s.backup_note.as_deref(), &mut out);
        let y = widgets::section(&mut c, t, f, named, l.pick(texts::common::OPTIONS));
        let options = widgets::list(
            &mut c,
            t,
            f,
            y,
            &[
                Row::new(l.pick(texts::backup::COMPRESS)).subtitle(l.pick(texts::backup::COMPRESS_NOTE)).trail(Trail::Switch(s.compress)),
                Row::new(l.pick(texts::backup::VERIFY)).subtitle(l.pick(texts::backup::VERIFY_NOTE)).trail(Trail::Switch(s.verify)),
            ],
        );
        out.extend(hits(&options.rows, &[Action::Toggle(Switch::Compress), Action::Toggle(Switch::Verify)]));
        let y = widgets::footnote(&mut c, t, f, options.bottom, l.pick(texts::backup::NOTE));
        let (label, danger) = confirm_label(Confirm::Backup, cx.state);
        let track = widgets::confirm(&mut c, t, f, y + t.m.dp(24.0), &label, danger, s.confirm);
        out.push(Hit { rect: track, action: Action::Confirm(Confirm::Backup) });
        (c, track.y + track.h, out)
    });
    Frame::new(t, c, out, l.pick(texts::page::BACKUP), top)
}

fn install_title(l: Lang, source: Source) -> &'static str {
    use texts::install::title;
    l.pick(match source {
        Source::Computer => title::FROM_COMPUTER,
        Source::File(Place::Storage) => title::FROM_STORAGE,
        Source::File(Place::UsbDrive) => title::FROM_USB_DRIVE,
        Source::Opened { .. } => title::FROM_FILES,
        Source::Asked { security: false } => title::SYSTEM_UPDATE,
        Source::Asked { security: true } => title::SECURITY_UPDATE,
        Source::Rescue => title::RESCUE,
    })
}

pub fn install(cx: &Ctx) -> Frame {
    let (t, f, i, l) = (cx.t, cx.f, cx.info, cx.state.lang);
    let top = t.m.content_top;
    let (c, out) = crate::orig_pages::grow_page(cx, |mut c| {
        let mut facts = Vec::new();
        if let Some(v) = &i.os_version {
            facts.push((l.pick(texts::install::CURRENT_SYSTEM), v.clone()));
        }
        if let Some(p) = &i.security_patch {
            facts.push((l.pick(texts::install::SECURITY_PATCH), fmt::patch(l, p)));
        }
        if let Some(s) = i.slot {
            facts.push((l.pick(texts::slot::CURRENT), texts::install::slot_detail(l, s.letter(), s.other().letter())));
        }
        let ways = l.pick(texts::install::WAYS);
        let y = if facts.is_empty() {
            widgets::section_first(&mut c, t, f, top, ways)
        } else {
            let y = widgets::section_first(&mut c, t, f, top, l.pick(texts::common::THIS_PHONE));
            let y = widgets::info_card(&mut c, t, f, y, &facts);
            widgets::section(&mut c, t, f, y, ways)
        };
        let mut rows = Vec::new();
        if let Some(note) = fmt::snapshot_note(l, &i.snapshot) {
            rows.push(Row::new(fmt::snapshot(l, &i.snapshot)).icon(ORANGE, Icon::Layers).subtitle(note).trail(Trail::None));
        }
        let data = &cx.state.data;
        let (storage, from_storage) = if data.storage_open() {
            (texts::install::CHOOSE_IN_STORAGE, Action::Open(Screen::Choose(Place::Storage)))
        } else if *data == Data::Erased {
            (texts::data::ERASED, Action::Open(Screen::Decrypt))
        } else {
            (texts::decrypt::NEEDED, Action::Open(Screen::Decrypt))
        };
        let usb = match &cx.state.usb_drive {
            Some(UsbDrive::Shown) => texts::install::CHOOSE_ON_USB_DRIVE,
            Some(UsbDrive::Unreadable(_)) => texts::usb_drive::UNREADABLE,
            None => texts::usb_drive::WANTED,
        };
        rows.push(Row::new(install_title(l, Source::File(Place::Storage))).icon(BLUE, Icon::Phone).subtitle(l.pick(storage)));
        rows.push(Row::new(install_title(l, Source::File(Place::UsbDrive))).icon(PURPLE, Icon::UsbDrive).subtitle(l.pick(usb)));
        let sideload = l.pick(texts::install::SIDELOAD);
        rows.push(Row::new(install_title(l, Source::Computer)).icon(GREEN, Icon::Usb).subtitle(sideload));
        let methods = widgets::list(&mut c, t, f, y, &rows);
        let from_usb = Action::Open(Screen::Choose(Place::UsbDrive));
        let mut out = hits(&methods.rows[methods.rows.len() - 3..], &[from_storage, from_usb, Action::Sideload]);
        let what = l.pick(match cx.state.dual_boot {
            true => texts::install::WHAT_WITH_SECOND_SYSTEM,
            false => texts::install::WHAT,
        });
        let y = widgets::footnote(&mut c, t, f, methods.bottom, what);
        let y = widgets::section(&mut c, t, f, y, l.pick(texts::common::OPTIONS));
        let check = Row::new(l.pick(texts::install::VERIFY_SIGNATURES)).trail(Trail::Switch(cx.state.check_signature));
        let signature = widgets::list(&mut c, t, f, y, &[check]);
        out.extend(hits(&signature.rows, &[Action::Toggle(Switch::Signature)]));
        let mut y = widgets::footnote(&mut c, t, f, signature.bottom, l.pick(texts::install::VERIFY_SIGNATURES_NOTE));
        if cx.state.recovery_partitions {
            let row = Row::new(l.pick(texts::install::FLASH_SKYWARD_AGAIN)).trail(Trail::Switch(cx.state.keep_recovery));
            let options = widgets::list(&mut c, t, f, y + t.m.card_gap, &[row]);
            out.extend(hits(&options.rows, &[Action::Toggle(Switch::KeepRecovery)]));
            y = widgets::footnote(&mut c, t, f, options.bottom, l.pick(texts::install::FLASH_SKYWARD_AGAIN_NOTE));
        }

        let ksu_row = Row::new(l.among(
            "未安装 KernelSU 时自动修补 boot",
            "未安裝 KernelSU 時自動修補 boot",
            "Auto-patch boot if KernelSU is absent",
        ))
        .trail(Trail::Switch(cx.state.auto_install_ksu));
        let ksu_list = widgets::list(&mut c, t, f, y + t.m.card_gap, &[ksu_row]);
        out.extend(hits(&ksu_list.rows, &[Action::Toggle(Switch::AutoInstallKsu)]));
        y = widgets::footnote(
            &mut c,
            t,
            f,
            ksu_list.bottom,
            l.among(
                "刷入 ROM 或 boot 镜像完成后检测目标槽位 boot 分区；若未安装 KernelSU，直接使用内置 6.6 kernelsu.ko 与 ksuinit 修补",
                "刷入 ROM 或 boot 映像完成後偵測目標槽位 boot 分區；若未安裝 KernelSU，直接使用內建 6.6 kernelsu.ko 與 ksuinit 修補",
                "Checks target slot boot partition after flashing; if KernelSU is not installed, patches directly with built-in 6.6 kernelsu.ko and ksuinit",
            ),
        );
        (c, y, out)
    });
    Frame::new(t, c, out, l.pick(texts::page::INSTALL), top)
}

pub fn advanced(cx: &Ctx) -> Frame {
    let (t, f, l) = (cx.t, cx.f, cx.state.lang);
    let top = t.m.content_top;
    let (c, out) = crate::orig_pages::grow_page(cx, |mut c| {
        let tools = widgets::list(
            &mut c,
            t,
            f,
            top,
            &[
                Row::new(l.pick(texts::page::FILES)).icon(BLUE, Icon::Folder),
                Row::new(l.pick(texts::page::TERMINAL)).icon(SLATE, Icon::Terminal),
                Row::new(l.pick(texts::page::RELABEL)).icon(PURPLE, Icon::Shield),
                Row::new(l.pick(texts::page::FILESYSTEMS)).icon(RED, Icon::Mount),
                Row::new(l.pick(texts::page::LOGS)).icon(ORANGE, Icon::Log),
                Row::new(l.pick(texts::page::UPDATE)).icon(GREEN, Icon::Layers).trail(Trail::Value(update_value(cx))),
                Row::new(l.among(
                    "修补 KernelSU (内置 6.6 LKM)",
                    "修補 KernelSU (內建 6.6 LKM)",
                    "Patch KernelSU (Built-in 6.6 LKM)",
                ))
                .icon(GREEN, Icon::Shield)
                .subtitle(l.among(
                    "检测 boot_a / boot_b 状态，未安装时使用内置 6.6 kernelsu.ko 直接修补",
                    "偵測 boot_a / boot_b 狀態，未安裝時使用內建 6.6 kernelsu.ko 直接修補",
                    "Inspect boot_a / boot_b and patch directly with built-in 6.6 kernelsu.ko",
                )),
            ],
        );
        let out = hits(
            &tools.rows,
            &[
                Action::Open(Screen::Files),
                Action::Open(Screen::Terminal),
                Action::Open(Screen::Relabel),
                Action::Open(Screen::Filesystems),
                Action::Open(Screen::Logs),
                Action::Open(Screen::Update),
                Action::OpenKsuLkm,
            ],
        );
        (c, tools.bottom, out)
    });
    Frame::new(t, c, out, l.pick(texts::page::ADVANCED), top)
}

pub fn installing(cx: &Ctx) -> Frame {
    let dock = if cx.state.source != Source::Rescue
        && let Install::Finished { outcome, .. } = &cx.state.install
    {
        Some(installing_finished_dock(cx, outcome))
    } else {
        None
    };
    crate::orig_pages::installing_with_dock(cx, dock)
}

fn installing_finished_dock(cx: &Ctx, outcome: &Outcome) -> Dock {
    let (t, f, s, l) = (cx.t, cx.f, cx.state, cx.state.lang);
    let mut status = match outcome {
        Outcome::Installed { slot, .. } => format!(
            "✓ {} ({})",
            l.among("系统更新安装完成", "系統更新安裝完成", "Update installed"),
            slot.letter()
        ),
        Outcome::Flashed { partition, .. } => format!(
            "✓ {} ({partition})",
            l.among("分区镜像刷入完成", "分區映像刷入完成", "Flashed partition")
        ),
        Outcome::Ran { .. } => l
            .among("✓ 安装包刷入完成", "✓ 安裝包刷入完成", "✓ Package installation complete")
            .to_string(),
        Outcome::SystemInstalled { name } => format!(
            "✓ {} ({name})",
            l.among("双系统安装完成", "雙系統安裝完成", "Dual-boot system installed")
        ),
        Outcome::Cancelled => l
            .among("已取消安装，未写入任何分区", "已取消安裝，未寫入任何分區", "Installation cancelled; nothing written")
            .to_string(),
        Outcome::Refused(_) => l
            .among("✕ 无法安装此刷机包", "✕ 無法安裝此刷機包", "✕ Package cannot be installed")
            .to_string(),
        Outcome::Failed(_) if s.script_output.is_empty() => l
            .among("✕ 安装失败，请查看上方详情", "✕ 安裝失敗，請查看上方詳情", "✕ Installation failed; see details above")
            .to_string(),
        Outcome::Failed(_) => l
            .among("✕ 安装失败，请检查上方输出日志", "✕ 安裝失敗，請檢查上方輸出日誌", "✕ Installation failed; check output log")
            .to_string(),
    };
    let ksu_failed = s.auto_ksu_failed
        || s.auto_ksu_note.as_deref().is_some_and(|n| n.contains("失败") || n.contains("失敗") || n.to_ascii_lowercase().contains("fail"));
    if let Some(note) = s.auto_ksu_note.as_deref() {
        if ksu_failed {
            status.push_str(" · ✕ ");
        } else {
            status.push_str(" · ");
        }
        status.push_str(note);
    }

    let auto_leaving = matches!(s.source, Source::Asked { .. })
        && matches!(
            outcome,
            Outcome::Installed { .. } | Outcome::Flashed { .. } | Outcome::Ran { .. } | Outcome::SystemInstalled { .. }
        );
    let back_action = match s.source {
        Source::Asked { .. } => Action::Open(Screen::Install),
        _ => Action::Back,
    };
    let back_label = l.among("返回", "返回", "Back");

    let mut buttons: Vec<(&str, DockButton)> = Vec::new();
    let mut actions: Vec<Action> = Vec::new();
    if !auto_leaving {
        buttons.push((back_label, DockButton::Plain));
        actions.push(back_action);
    }

    match outcome {
        Outcome::SystemInstalled { .. } => {
            buttons.push((l.pick(texts::page::DUAL_BOOT), DockButton::Accent));
            actions.push(Action::Open(Screen::Systems));
        }
        _ => {
            if let Outcome::Flashed { partition, .. } = outcome
                && partition == "recovery"
            {
                buttons.push((l.pick(texts::installed::REBOOT_TO_RECOVERY), DockButton::Plain));
                actions.push(Action::RebootTo(Target::Recovery));
            }
            let reboot_style = match outcome {
                Outcome::Failed(_) => DockButton::Danger,
                Outcome::Cancelled | Outcome::Refused(_) => DockButton::Plain,
                _ if ksu_failed => DockButton::Danger,
                _ => DockButton::Accent,
            };
            buttons.push((l.pick(texts::installed::REBOOT_TO_SYSTEM), reboot_style));
            actions.push(Action::RebootTo(Target::System));
        }
    }

    let caption_ink = if matches!(outcome, Outcome::Failed(_) | Outcome::Refused(_)) || ksu_failed {
        t.pal.danger
    } else {
        t.pal.value
    };
    let (canvas, rects) = widgets::dock_bar_tinted(t, f, t.pal.bg, Some(&status), caption_ink, &buttons);
    Dock { canvas, hits: hits(&rects, &actions) }
}
