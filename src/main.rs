#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Otodori: drag-and-drop BPM / key / quality checker for DJs.

mod analyze;
mod i18n;
mod art;
// Engine and lyrics expose a little more API than the app uses yet (volume readback, stop, current line).
#[allow(dead_code)]
mod lyrics;
#[allow(dead_code)]
mod playback;
#[allow(dead_code)]
mod musicbrainz;
#[allow(dead_code)]
mod nowplaying;
#[allow(dead_code)]
mod room;
mod spatial;
mod report;
mod tags;
mod theme;
mod update;

use i18n::{tr, trf, Lang};

use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use analyze::{camelot, Analysis};
use eframe::egui;
use egui::{Color32, RichText};
use egui_extras::{Column, TableBuilder};
use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;

const APP_NAME: &str = "Otodori";
const SPLASH_SIZE: [f32; 2] = [580.0, 340.0];
/// Inner padding at a cell's text edge, so neighbouring columns never touch.
/// The spacing scale: every gap in the main window is one of these (a 4-pt grid).
const S1: f32 = 4.0;
const S2: f32 = 8.0;
const S3: f32 = 12.0;
const S4: f32 = 16.0;
const CELL_PAD: f32 = S3 - 2.0;
/// Track rows: room for a line of text with air above and below, as music apps space them.
const ROW_H: f32 = 32.0;
const HEADER_H: f32 = 32.0;
const MAIN_SIZE: [f32; 2] = [1240.0, 680.0];
const ICON_PNG: &[u8] = include_bytes!("../assets/icon.png");
/// The mark alone (white, no background), tinted to the text colour where it's shown.
const MARK_PNG: &[u8] = include_bytes!("../assets/mark.png");

/// Anything else (lyrics, cover art, cue sheets, ...) is ignored when dropped.
const EXTS: [&str; 24] = [
    "mp4", "m4a", "m4b", "mov", "flac", "wav", "wave", "bwf", "caf", "mp3", "aiff", "aif", "ogg", "oga",
    "opus", "aac", "ac3", "ec3", "eac3", "mka", "mkv", "webm", "dsf", "dff",
];


fn is_audio(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| EXTS.contains(&e.to_ascii_lowercase().as_str()))
}

/// Files this big are analysed one at a time so a folder of Atmos masters doesn't saturate the disk.
const BIG_FILE: u64 = 400_000_000;
static BIG_GATE: Mutex<()> = Mutex::new(());

/// Analysis threads run below the UI so the window stays responsive.
fn lower_thread_priority() {
    #[cfg(target_os = "macos")]
    {
        extern "C" {
            fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
        }
        const QOS_CLASS_UTILITY: u32 = 0x11;
        unsafe {
            pthread_set_qos_class_self_np(QOS_CLASS_UTILITY, 0);
        }
    }
    #[cfg(target_os = "linux")]
    unsafe {
        libc::nice(10);
    }
    #[cfg(windows)]
    {
        extern "system" {
            fn GetCurrentThread() -> isize;
            fn SetThreadPriority(thread: isize, priority: i32) -> i32;
        }
        const THREAD_PRIORITY_BELOW_NORMAL: i32 = -1;
        unsafe {
            SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
        }
    }
}

/// Opens the system file manager with the file selected (or its folder, on Linux).
fn reveal(path: &Path) {
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg("-R").arg(path).spawn();
    #[cfg(windows)]
    let _ = std::process::Command::new("explorer").arg(format!("/select,{}", path.display())).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = std::process::Command::new("xdg-open").arg(path.parent().unwrap_or(path)).spawn();
}

fn open_path(path: &Path) {
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(path).spawn();
    #[cfg(windows)]
    let _ = std::process::Command::new("explorer").arg(path).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = std::process::Command::new("xdg-open").arg(path).spawn();
}

const REVEAL_LABEL: &str = if cfg!(target_os = "macos") {
    "Show in Finder"
} else if cfg!(windows) {
    "Show in Explorer"
} else {
    "Show in folder"
};

/// 1294 → "1.3k", 25000 → "25k".
fn compact_count(n: usize) -> String {
    match n {
        0..=999 => n.to_string(),
        1_000..=9_999 => {
            let s = format!("{:.1}k", n as f32 / 1000.0);
            s.replace(".0k", "k")
        }
        10_000..=999_999 => format!("{}k", n / 1000),
        _ => format!("{:.1}M", n as f32 / 1e6).replace(".0M", "M"),
    }
}

/// 1294 → "1,294".
fn group_thousands(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn fmt_size(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= 1e9 {
        format!("{:.2} GB", b / 1e9)
    } else if b >= 1e6 {
        format!("{:.1} MB", b / 1e6)
    } else {
        format!("{:.0} KB", b / 1e3)
    }
}

/// YYYY-MM-DD for a Unix timestamp (UTC).
fn fmt_date(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    // Howard Hinnant's civil-from-days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + (m <= 2) as i64;
    format!("{y:04}-{m:02}-{d:02}")
}

/// Codec, sample rate, bit depth, channels and bitrate split out of the Format text.
struct QParts<'a> {
    codec: &'a str,
    rate: &'a str,
    bits: &'a str,
    channels: &'a str,
    bitrate: &'a str,
}

fn qparts(q: &str) -> QParts<'_> {
    let mut p = QParts { codec: "", rate: "", bits: "", channels: "", bitrate: "" };
    for (i, t) in q.split(" · ").enumerate() {
        if i == 0 {
            p.codec = t;
        } else if t.ends_with("kHz") || t.ends_with("MHz") {
            p.rate = t;
        } else if t.ends_with("-bit") {
            p.bits = t;
        } else if t.ends_with("kbps") {
            p.bitrate = t;
        } else if p.channels.is_empty() {
            p.channels = t;
        }
    }
    p
}

fn leading_num(s: &str) -> f32 {
    let n: String = s.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    n.parse().unwrap_or(0.0)
}

/// mono 1, stereo 2, 5.1 → 6, 7.1.4 → 12, "21 ch" → 21, "5.1 bed + 16 obj" → 22.
fn channel_count(s: &str) -> f32 {
    match s {
        "mono" => 1.0,
        "stereo" => 2.0,
        _ if s.ends_with(" ch") => leading_num(s),
        _ => {
            let (bed, objects) = s.split_once(" bed + ").unwrap_or((s, ""));
            let bed: f32 = bed.split('.').map(|p| p.parse::<f32>().unwrap_or(0.0)).sum();
            bed + leading_num(objects)
        }
    }
}

/// Everything the keyboard and the menu bar can do.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Cmd {
    Open,
    NewTab,
    NextTab,
    PrevTab,
    Tab(usize),
    Find,
    Settings,
    About,
    CheckUpdates,
    ToggleDetails,
    ReportProblem,
}

/// Built by the release workflow (OTODORI_OFFICIAL_BUILD=1). Builds from source never auto-update,
/// so the updater can't replace someone's own build with a download.
const OFFICIAL_BUILD: bool = option_env!("OTODORI_OFFICIAL_BUILD").is_some();

#[cfg(target_os = "macos")]
mod menubar {
    use super::Cmd;
    use muda::accelerator::{Accelerator, Code, Modifiers};
    use muda::{Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};

    const ITEMS: &[(&str, Cmd)] = &[
        ("about", Cmd::About),
        ("settings", Cmd::Settings),
        ("updates", Cmd::CheckUpdates),
        ("open", Cmd::Open),
        ("new-tab", Cmd::NewTab),
        ("find", Cmd::Find),
        ("details", Cmd::ToggleDetails),
        ("next-tab", Cmd::NextTab),
        ("prev-tab", Cmd::PrevTab),
        ("report", Cmd::ReportProblem),
    ];

    fn item(id: &str, text: &str, acc: Option<(Modifiers, Code)>) -> MenuItem {
        MenuItem::with_id(id, text, true, acc.map(|(m, c)| Accelerator::new(m, c)))
    }

    /// Installs the menu bar; menu picks arrive on the channel.
    pub fn install(ctx: eframe::egui::Context, tx: std::sync::mpsc::Sender<Cmd>) -> Menu {
        let tr = crate::i18n::tr;
        let cmd = Modifiers::META;
        let app = Submenu::with_items(
            "Otodori",
            true,
            &[
                &item("about", tr("About Otodori"), None),
                &PredefinedMenuItem::separator(),
                &item("settings", tr("Settings…"), Some((cmd, Code::Comma))),
                &item("updates", tr("Check for Updates"), None),
                &PredefinedMenuItem::separator(),
                &PredefinedMenuItem::services(None),
                &PredefinedMenuItem::separator(),
                &PredefinedMenuItem::hide(Some(&format!("{} Otodori", tr("Hide")))),
                &PredefinedMenuItem::hide_others(None),
                &PredefinedMenuItem::show_all(None),
                &PredefinedMenuItem::separator(),
                &PredefinedMenuItem::quit(Some(&format!("{} Otodori", tr("Quit")))),
            ],
        )
        .expect("app menu");
        let file = Submenu::with_items(
            tr("File"),
            true,
            &[
                &item("open", tr("Open…"), Some((cmd, Code::KeyO))),
                &item("new-tab", tr("New playlist"), Some((cmd, Code::KeyN))),
                &PredefinedMenuItem::separator(),
                &PredefinedMenuItem::close_window(None),
            ],
        )
        .expect("file menu");
        let edit = Submenu::with_items(
            tr("Edit"),
            true,
            &[
                &PredefinedMenuItem::undo(None),
                &PredefinedMenuItem::redo(None),
                &PredefinedMenuItem::separator(),
                &PredefinedMenuItem::cut(None),
                &PredefinedMenuItem::copy(None),
                &PredefinedMenuItem::paste(None),
                &PredefinedMenuItem::separator(),
                &item("find", tr("Search"), Some((cmd, Code::KeyF))),
            ],
        )
        .expect("edit menu");
        let view = Submenu::with_items(
            tr("View"),
            true,
            &[
                &item("details", tr("Details"), Some((cmd, Code::KeyI))),
                &PredefinedMenuItem::separator(),
                &item("next-tab", tr("Next tab"), Some((cmd | Modifiers::SHIFT, Code::BracketRight))),
                &item("prev-tab", tr("Previous tab"), Some((cmd | Modifiers::SHIFT, Code::BracketLeft))),
                &PredefinedMenuItem::separator(),
                &PredefinedMenuItem::fullscreen(None),
            ],
        )
        .expect("view menu");
        let window = Submenu::with_items(tr("Window"), true, &[&PredefinedMenuItem::minimize(None), &PredefinedMenuItem::bring_all_to_front(None)])
            .expect("window menu");
        let help = Submenu::with_items(tr("Help"), true, &[&item("report", tr("Report a Problem…"), None)]).expect("help menu");
        let menu = Menu::with_items(&[&app, &file, &edit, &view, &window, &help]).expect("menu bar");
        menu.init_for_nsapp();
        window.set_as_windows_menu_for_nsapp();
        help.set_as_help_menu_for_nsapp();
        let tx = std::sync::Mutex::new(tx);
        MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |e: MenuEvent| {
            if let Some((_, c)) = ITEMS.iter().find(|(id, _)| e.id().0 == *id) {
                if let Ok(tx) = tx.lock() {
                    let _ = tx.send(*c);
                }
                ctx.request_repaint();
            }
        })));
        menu
    }
}

/// The player bar's state. Sound comes with the playback engine; this is the bar and its controls.
#[derive(Default)]
struct Player {
    track: Option<PathBuf>,
    playing: bool,
    shuffle: bool,
    repeat: bool,
    /// Opened on first play, so launching never grabs the audio device.
    engine: Option<playback::Engine>,
    /// Volume, kept between tracks.
    volume: f32,
    /// Up next, before the list's own order.
    queue: std::collections::VecDeque<PathBuf>,
    /// The small form: transport and cover only.
    compact: bool,
    /// Where the user moved the bar to, from its home at the bottom centre.
    offset: egui::Vec2,
    /// The playing song's files (Atmos, Hi-Res, Lossless, lossy…), worked out once per track.
    /// Keyed by the track and how many rows were analysed, so it fills in as analysis finishes.
    versions: Option<((PathBuf, usize), Vec<nowplaying::Version>)>,
}

#[derive(Clone, Copy)]
enum PIcon {
    Shuffle,
    Prev,
    Play,
    Pause,
    Next,
    Repeat,
    Lyrics,
    Volume,
}

struct MetaEdit {
    path: PathBuf,
    fields: tags::Fields,
    has_cover: bool,
    cover: tags::Cover,
    error: Option<String>,
    saving: Option<mpsc::Receiver<Result<(), String>>>,
}

struct MbState {
    path: PathBuf,
    rx: Option<mpsc::Receiver<Result<Vec<musicbrainz::Candidate>, String>>>,
    results: Vec<musicbrainz::Candidate>,
    error: Option<String>,
    /// A cover being fetched for the chosen match.
    cover_rx: Option<mpsc::Receiver<Option<PathBuf>>>,
}

enum InspectorCmd {
    Compatible(u64),
    Edit,
    MusicBrainz,
}

enum EditCmd {
    Start,
    Save,
    Cancel,
    PickCover,
    RemoveCover,
}

#[derive(Default)]
struct ArtView {
    /// The file the art below belongs to.
    path: Option<PathBuf>,
    loading: Option<mpsc::Receiver<(Option<egui::ColorImage>, Option<PathBuf>)>>,
    texture: Option<egui::TextureHandle>,
    motion: Option<art::Motion>,
}

fn form_focused(f: &Option<ReportForm>) -> bool {
    f.as_ref().is_some_and(|f| f.focused)
}

fn r_has_crash(f: &Option<ReportForm>) -> bool {
    f.as_ref().is_some_and(|f| f.include_crash)
}

struct ReportForm {
    message: String,
    include_crash: bool,
    state: ReportState,
    focused: bool,
}

#[derive(Clone)]
enum ReportState {
    Editing,
    Sending,
    Sent,
    Failed(String),
}

/// Anonymous facts for a problem report: no file names, paths or tags.
fn diagnostics(app: &App) -> String {
    let tracks: usize = app.tabs.iter().map(|t| t.rows.len()).sum();
    let failed: usize = app.tabs.iter().flat_map(|t| &t.rows).filter(|r| matches!(r.state, State::Failed(_))).count();
    format!(
        "Otodori {} ({})\nSystem: {} {}\nLanguage: {:?} · Theme: {:?} · Zoom: {:.0}%\nAdvanced analysis: {}\nTabs: {} · Tracks: {} · Failed: {}\nCache: {} entries",
        update::VERSION,
        if OFFICIAL_BUILD { "release build" } else { "built from source" },
        std::env::consts::OS,
        std::env::consts::ARCH,
        app.settings.language.unwrap_or_else(Lang::system),
        app.settings.theme,
        app.settings.zoom * 100.0,
        app.settings.advanced,
        app.tabs.len(),
        tracks,
        failed,
        app.cache.map.len(),
    )
}

/// Percent-encodes text for a URL query.
fn url_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Writes panics to crash.log in the data folder, so the next launch can offer to report them.
fn install_crash_log() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // Analysis threads catch their own panics; only record the ones that take the app down.
        if std::thread::current().name() == Some("main") {
            let text = format!("Otodori {} on {} {}\n{info}\n", update::VERSION, std::env::consts::OS, std::env::consts::ARCH);
            if let Some(dir) = config_dir() {
                let _ = std::fs::create_dir_all(&dir);
                let _ = std::fs::write(dir.join("crash.log"), text);
            }
        }
        previous(info);
    }));
}

/// The window buttons' geometry, measured from AppKit (window points).
#[derive(Clone, Copy, Default)]
struct Lights {
    /// Height of the window's title bar area.
    titlebar: f64,
    /// Where the zoom button ends, from the window's left edge.
    right: f64,
    /// The gap macOS leaves between two buttons.
    gap: f64,
}

/// Puts the window buttons on a row centred `y` points from the window top, inset from the left by
/// as much as from the top (so they sit evenly in the corner), keeping macOS's own spacing. Works
/// from where they are now, so it is right whatever AppKit did to them before. Returns what it measured.
#[cfg(target_os = "macos")]
fn place_window_buttons(frame: &eframe::Frame, y: Option<f64>) -> Option<Lights> {
    use objc2_app_kit::{NSView, NSWindowButton};
    use objc2_foundation::NSPoint;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle = frame.window_handle().ok()?;
    let RawWindowHandle::AppKit(h) = handle.as_raw() else { return None };
    // SAFETY: AppKit hands out a valid NSView for the window we're drawing, on the main thread.
    let view: &NSView = unsafe { h.ns_view.cast().as_ref() };
    let window = view.window()?;
    let content = window.contentView()?;
    let height = content.frame().size.height;
    // The title bar is what the content layout rect leaves out at the top.
    let titlebar = (height - window.contentLayoutRect().size.height).max(0.0);
    let kinds = [NSWindowButton::CloseButton, NSWindowButton::MiniaturizeButton, NSWindowButton::ZoomButton];
    let buttons: Vec<_> = kinds.iter().filter_map(|k| window.standardWindowButton(*k)).collect();
    let close = buttons.first()?;
    let sv = unsafe { close.superview() }?;
    // Where things are now, in window coordinates (y up from the bottom).
    let to_win = |b: &objc2::rc::Retained<objc2_app_kit::NSButton>| {
        let f = b.frame();
        let o = sv.convertPoint_toView(f.origin, None);
        (o.x, o.y, f.size.width, f.size.height)
    };
    let (cx, cy, w, h) = to_win(close);
    let gap = buttons.get(1).map(|b| to_win(b).0 - (cx + w)).unwrap_or(6.0);
    let centre_y = y.unwrap_or(titlebar / 2.0);
    // Equal margins: the close button is as far from the left edge as from the top.
    let inset = centre_y - h / 2.0;
    let (want_x, want_y) = (inset, height - centre_y - h / 2.0);
    let (dx, dy) = (want_x - cx, want_y - cy);
    if dx.abs() >= 0.25 || dy.abs() >= 0.25 {
        for b in &buttons {
            let f = b.frame();
            // The move is the same in the buttons' view as in the window (no scaling between them).
            b.setFrameOrigin(NSPoint::new(f.origin.x + dx, f.origin.y + if sv.isFlipped() { -dy } else { dy }));
        }
    }
    let right = want_x + (buttons.len() as f64) * w + (buttons.len().saturating_sub(1) as f64) * gap;
    Some(Lights { titlebar, right, gap })
}

/// The app's name in the macOS menu bar, even when run as a bare binary.
#[cfg(target_os = "macos")]
fn set_process_name() {
    use objc2_foundation::{NSProcessInfo, NSString};
    NSProcessInfo::processInfo().setProcessName(&NSString::from_str(APP_NAME));
}

/// Small windows (Settings, Report) keep only their close button.
#[cfg(target_os = "macos")]
fn keep_only_close_button(title: &str) {
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSWindowButton};
    let Some(mtm) = MainThreadMarker::new() else { return };
    let app = NSApplication::sharedApplication(mtm);
    for window in app.windows().iter() {
        if window.title().to_string() == title {
            for b in [NSWindowButton::MiniaturizeButton, NSWindowButton::ZoomButton] {
                if let Some(button) = window.standardWindowButton(b) {
                    button.setHidden(true);
                }
            }
        }
    }
}

/// "26.1" for 26.1.0, "26.1.2" otherwise.
fn short_version() -> String {
    update::VERSION.strip_suffix(".0").unwrap_or(update::VERSION).to_string()
}

/// Shows or hides the macOS window buttons (close, minimise, zoom).
#[cfg(target_os = "macos")]
fn set_window_buttons_hidden(frame: &eframe::Frame, hidden: bool) {
    use objc2_app_kit::{NSView, NSWindowButton};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let Ok(handle) = frame.window_handle() else { return };
    let RawWindowHandle::AppKit(h) = handle.as_raw() else { return };
    // SAFETY: AppKit hands out a valid NSView for the window we're drawing, on the main thread.
    let view: &NSView = unsafe { h.ns_view.cast().as_ref() };
    if let Some(window) = view.window() {
        for b in [NSWindowButton::CloseButton, NSWindowButton::MiniaturizeButton, NSWindowButton::ZoomButton] {
            if let Some(button) = window.standardWindowButton(b) {
                button.setHidden(hidden);
            }
        }
    }
}

fn main() -> eframe::Result {
    // CLI mode: otodori <file>... prints results and exits; otodori --gui <file>... opens the window with them.
    let mut args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    let open_settings = args.iter().any(|a| a.as_os_str() == "--settings");
    args.retain(|a| a.as_os_str() != "--settings");
    let gui = open_settings || args.first().is_some_and(|a| a.as_os_str() == "--gui");
    if args.first().is_some_and(|a| a.as_os_str() == "--gui") {
        args.remove(0);
    }
    let advanced_cli = args.iter().any(|a| a.as_os_str() == "--advanced");
    args.retain(|a| a.as_os_str() != "--advanced");
    if !gui && !args.is_empty() {
        // Release builds on Windows have no console of their own: print into the one we were started from.
        #[cfg(windows)]
        {
            extern "system" {
                fn AttachConsole(process_id: u32) -> i32;
            }
            unsafe {
                AttachConsole(u32::MAX);
            }
        }
        for path in collect(&args) {
            match analyze::analyze_with(&path, advanced_cli) {
                Ok(a) if advanced_cli => {
                    let (n, l) = camelot(a.tonic, a.minor);
                    println!(
                        "{:>6.1} BPM (conf {:.2}{})  {} {n}{l} (conf {:.2}{})  {}  LUFS {}  TP {}  spectrum {}{}  {}",
                        a.bpm,
                        a.bpm_conf.unwrap_or(0.0),
                        a.bpm_alt.map(|b| format!(", alt {b:.1}")).unwrap_or_default(),
                        analyze::key_name(a.tonic, a.minor),
                        a.key_conf.unwrap_or(0.0),
                        a.key_alt.map(|(t, m)| format!(", alt {}", analyze::key_name(t, m))).unwrap_or_default(),
                        a.tier,
                        a.lufs.map(|v| format!("{v:.1}")).unwrap_or("-".into()),
                        a.true_peak.map(|v| format!("{v:.1}")).unwrap_or("-".into()),
                        a.cutoff_hz.map(|c| format!("{:.1} kHz", c / 1000.0)).unwrap_or("-".into()),
                        if a.looks_upscaled() { " UPSCALED?" } else if a.cutoff_sharp { " (sharp)" } else { "" },
                        path.display()
                    )
                }
                Ok(a) => {
                    let (n, l) = camelot(a.tonic, a.minor);
                    println!(
                        "{:>6.1} BPM  {:<4} {:<3}  {}  {:<12}  {:<48}  {}",
                        a.bpm,
                        analyze::key_name(a.tonic, a.minor),
                        format!("{n}{l}"),
                        fmt_duration(a.duration),
                        a.tier,
                        a.quality,
                        path.display()
                    )
                }
                Err(e) => println!("error: {}: {e}", path.display()),
            }
        }
        return Ok(());
    }

    migrate_config_dir();
    install_crash_log();
    #[cfg(target_os = "macos")]
    set_process_name();
    // The window opens as the startup card (no window buttons) and becomes the main window once loaded.
    let viewport = egui::ViewportBuilder::default()
        .with_title(APP_NAME)
        .with_inner_size(SPLASH_SIZE)
        .with_resizable(false)
        .with_icon(Arc::new(eframe::icon_data::from_png_bytes(ICON_PNG).unwrap_or_default()))
        .with_drag_and_drop(true);
    // macOS keeps its frame throughout (turning it off and on again would lose the content-under-
    // the-title-bar mode the tab strip needs); only the window buttons are hidden for the card.
    #[cfg(target_os = "macos")]
    let viewport = viewport
        .with_fullsize_content_view(true)
        .with_titlebar_shown(false)
        .with_title_shown(false)
        .with_titlebar_buttons_shown(false);
    #[cfg(not(target_os = "macos"))]
    let viewport = viewport.with_decorations(false);
    let options = eframe::NativeOptions { viewport, centered: true, ..Default::default() };
    eframe::run_native(
        APP_NAME,
        options,
        Box::new(move |cc| {
            let mut app = App::new(cc.egui_ctx.clone());
            app.show_settings = open_settings;
            // For screenshots of a given settings page.
            if let Some(n) = std::env::var("OTODORI_SETTINGS_SECTION").ok().and_then(|v| v.parse().ok()) {
                app.settings_section = n;
            }
            if !args.is_empty() {
                app.handle_drop(args);
            }
            Ok(Box::new(app))
        }),
    )
}

/// Walks files and folders (recursively), calling found() for every audio file, in name order.
/// What a folder scan picks up. Sidecars (.lrc lyrics, cover images, peaks, build files) are
/// never tracks; they're used by the track they belong to.
#[derive(Clone, Copy)]
struct ImportRules {
    subfolders: bool,
    skip_silent_video: bool,
    skip_music_video: bool,
}

impl ImportRules {
    /// Whether an audio-extension file really is a song to list.
    fn wants(&self, p: &Path) -> bool {
        let name = p.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
        if name.starts_with('.') {
            return false;
        }
        let ext = p.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).unwrap_or_default();
        if matches!(ext.as_str(), "mp4" | "m4v" | "mov") {
            if name.contains("animated_artwork") && self.skip_silent_video {
                return false;
            }
            match analyze::media_kind(p) {
                analyze::MediaKind::SilentVideo => return !self.skip_silent_video,
                analyze::MediaKind::MusicVideo => return !self.skip_music_video,
                _ => {}
            }
        }
        true
    }
}

fn walk_audio(paths: &[PathBuf], rules: ImportRules, found: &mut dyn FnMut(PathBuf)) {
    fn walk(dir: &Path, rules: ImportRules, found: &mut dyn FnMut(PathBuf)) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        let mut entries: Vec<(PathBuf, bool)> =
            rd.flatten().map(|e| (e.path(), e.file_type().is_ok_and(|t| t.is_dir()))).collect();
        entries.sort();
        for (p, is_dir) in entries {
            if p.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.')) {
                continue;
            }
            if is_dir {
                if rules.subfolders {
                    walk(&p, rules, found);
                }
            } else if is_audio(&p) && rules.wants(&p) {
                found(p);
            }
        }
    }
    for p in paths {
        if p.is_dir() {
            walk(p, rules, found);
        } else if is_audio(p) && rules.wants(p) {
            found(p.clone());
        }
    }
}

/// Expands folders (recursively) and keeps only audio files.
#[allow(dead_code)]
fn collect_all(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    walk_audio(paths, ImportRules { subfolders: true, skip_silent_video: true, skip_music_video: true }, &mut |p| out.push(p));
    out
}

/// Expands folders (recursively) and keeps only audio files.
fn collect(paths: &[PathBuf]) -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        entries.sort();
        for p in entries {
            let hidden = p.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.'));
            if hidden {
                continue;
            }
            if p.is_dir() {
                walk(&p, out);
            } else if is_audio(&p) {
                out.push(p);
            }
        }
    }
    let mut out = Vec::new();
    for p in paths {
        if p.is_dir() {
            walk(p, &mut out);
        } else if is_audio(p) {
            out.push(p.clone());
        }
    }
    out
}

fn fmt_duration(secs: f32) -> String {
    let s = secs.round() as u32;
    format!("{}:{:02}", s / 60, s % 60)
}

// ---------------------------------------------------------------- storage

fn config_dir() -> Option<PathBuf> {
    if cfg!(windows) {
        return Some(PathBuf::from(std::env::var_os("APPDATA")?).join("Otodori"));
    }
    let home = PathBuf::from(std::env::var_os("HOME")?);
    Some(if cfg!(target_os = "macos") {
        home.join("Library/Application Support/Otodori")
    } else {
        std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".config")).join("otodori")
    })
}

/// The app used to be called keybpm: move its settings, cache and columns over once.
fn migrate_config_dir() {
    let (Some(new), Some(home)) = (config_dir(), std::env::var_os("HOME")) else { return };
    let old = if cfg!(target_os = "macos") {
        PathBuf::from(home).join("Library/Application Support/keybpm")
    } else {
        PathBuf::from(home).join(".config/keybpm")
    };
    if !new.exists() && old.is_dir() {
        let _ = std::fs::rename(&old, &new);
    }
}

/// A JSON map on disk, written at most every 2 s (atomically via a temp file).
struct Store<V> {
    file: &'static str,
    map: HashMap<String, V>,
    dirty: bool,
    last_save: Option<Instant>,
    /// A background write is in progress.
    saving: Arc<AtomicBool>,
}

impl<V: Serialize + for<'de> Deserialize<'de> + Clone + Send + 'static> Store<V> {
    fn load(file: &'static str) -> Self {
        let map = config_dir()
            .and_then(|d| std::fs::read(d.join(file)).ok())
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        Self { file, map, dirty: false, last_save: None, saving: Arc::default() }
    }

    /// Saves at most every 5 s on a background thread (force: right now, on this thread).
    fn save(&mut self, force: bool) {
        if !self.dirty {
            return;
        }
        if force {
            if write_json(self.file, &self.map, false) {
                self.dirty = false;
            }
            return;
        }
        let busy = self.saving.load(std::sync::atomic::Ordering::Acquire);
        if busy || self.last_save.is_some_and(|t| t.elapsed() < Duration::from_secs(5)) {
            return;
        }
        self.last_save = Some(Instant::now());
        self.dirty = false;
        self.saving.store(true, std::sync::atomic::Ordering::Release);
        let (file, snapshot, saving) = (self.file, self.map.clone(), self.saving.clone());
        std::thread::spawn(move || {
            write_json(file, &snapshot, false);
            saving.store(false, std::sync::atomic::Ordering::Release);
        });
    }
}

fn write_json<T: Serialize + ?Sized>(file: &str, value: &T, pretty: bool) -> bool {
    let Some(dir) = config_dir() else { return false };
    let _ = std::fs::create_dir_all(&dir);
    let tmp = dir.join(format!("{file}.{}.tmp", std::process::id()));
    let json = if pretty { serde_json::to_vec_pretty(value) } else { serde_json::to_vec(value) };
    match json {
        Ok(json) => std::fs::write(&tmp, json).is_ok() && std::fs::rename(&tmp, dir.join(file)).is_ok(),
        Err(_) => false,
    }
}

fn write_config<T: Serialize + ?Sized>(file: &str, value: &T) -> bool {
    write_json(file, value, true)
}

fn read_config<T: for<'de> Deserialize<'de>>(file: &str) -> Option<T> {
    serde_json::from_slice(&std::fs::read(config_dir()?.join(file)).ok()?).ok()
}

fn path_key(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Analysis results, valid while the file's size and modification time are unchanged.
#[derive(Serialize, Deserialize, Clone)]
struct CacheEntry {
    size: u64,
    mtime: u64,
    version: u32,
    analysis: Analysis,
    /// Manual half / double tempo correction, remembered with the file.
    #[serde(default = "one")]
    bpm_mult: f32,
}

fn one() -> f32 {
    1.0
}

fn file_sig(path: &Path) -> Option<(u64, u64)> {
    let md = std::fs::metadata(path).ok()?;
    let mtime = md.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_nanos() as u64;
    Some((md.len(), mtime))
}

type Cache = Store<CacheEntry>;

impl Cache {
    /// The cached result for a file with this size and modification time (ns).
    fn get_sig(&self, path: &Path, size: u64, mtime: u64) -> Option<&CacheEntry> {
        let e = self.map.get(&path_key(path))?;
        (e.size == size && e.mtime == mtime && e.version == analyze::ANALYZER_VERSION).then_some(e)
    }

    fn put(&mut self, path: &Path, analysis: Analysis, bpm_mult: f32) {
        let Some((size, mtime)) = file_sig(path) else { return };
        let entry = CacheEntry { size, mtime, version: analyze::ANALYZER_VERSION, analysis, bpm_mult };
        self.map.insert(path_key(path), entry);
        self.dirty = true;
    }
}

/// What the user says about a file: kept separately from the cache, never written into the audio file.
#[derive(Serialize, Deserialize, Clone, Default, PartialEq)]
struct UserMeta {
    #[serde(default)]
    star: bool,
    /// 0 = not rated (the file's own rating is shown instead).
    #[serde(default)]
    rating: u8,
    #[serde(default)]
    tags: Vec<String>,
}

type Library = Store<UserMeta>;

impl Library {
    fn get(&self, path: &Path) -> UserMeta {
        self.map.get(&path_key(path)).cloned().unwrap_or_default()
    }

    fn update(&mut self, path: &Path, f: impl FnOnce(&mut UserMeta)) {
        let key = path_key(path);
        let mut m = self.map.get(&key).cloned().unwrap_or_default();
        f(&mut m);
        if m == UserMeta::default() {
            self.map.remove(&key);
        } else {
            self.map.insert(key, m);
        }
        self.dirty = true;
    }

    fn all_tags(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for t in self.map.values().flat_map(|m| m.tags.iter()) {
            if !out.contains(t) {
                out.push(t.clone());
            }
        }
        out.sort_by_key(|t| fold(t));
        out
    }
}

/// Folds text for searching: case, accents / tone marks (Vietnamese, Spanish, French, ...),
/// full-width forms and đ are ignored, so "cay mau den" finds "Cây Màu Đen".
fn fold(s: &str) -> String {
    s.nfkd()
        .filter(|c| !unicode_normalization::char::is_combining_mark(*c))
        .flat_map(char::to_lowercase)
        .map(|c| match c {
            'đ' => 'd',
            'ø' => 'o',
            'ł' => 'l',
            'ß' => 's',
            c => c,
        })
        .collect()
}

// ---------------------------------------------------------------- settings

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Debug)]
enum ThemeChoice {
    System,
    Dark,
    Light,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Debug)]
enum Spelling {
    /// Db, Eb, F#, Ab, Bb and C#m, Ebm, F#m, G#m, Bbm.
    Mixed,
    Sharps,
    Flats,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Debug)]
enum WheelNotation {
    Camelot,
    OpenKey,
}

#[derive(Serialize, Deserialize, Clone, PartialEq)]
#[serde(default)]
struct Settings {
    theme: ThemeChoice,
    zoom: f32,
    spelling: Spelling,
    wheel: WheelNotation,
    /// Detected tempos are doubled / halved into [lo, 2 * lo). 0 = as detected.
    tempo_floor: f32,
    /// Analysis threads, 0 = automatic. Applies on the next launch.
    threads: usize,
    restore_session: bool,
    /// Visible columns in display order, by id.
    columns: Vec<String>,
    /// Every column id this config has seen, so newly added columns can be shown once.
    known_columns: Vec<String>,
    /// None follows the system language.
    language: Option<Lang>,
    window_size: Option<[f32; 2]>,
    /// None = neutral (no colour accent).
    accent: Option<[u8; 3]>,
    inspector_open: bool,
    /// Bumped when the default columns change, to apply them once.
    columns_version: u32,
    /// Loudness, true peak, lossless check and confidence.
    advanced: bool,
    /// Anonymous id sent with problem reports, so one person's reports can be grouped.
    install_id: String,
    /// Play Apple Music motion artwork when an album folder has it.
    motion_art: bool,
    /// The sidebar slides in over the list on hover instead of staying open.
    sidebar_hover: bool,
    side_library: bool,
    /// Import rules.
    import_subfolders: bool,
    skip_silent_video: bool,
    skip_music_video: bool,
    /// Show different files of one song (Atmos, ALAC, MP3…) as one row.
    group_versions: bool,
    /// Plugins: MusicBrainz lookups (off unless turned on), with an optional token.
    mb_enabled: bool,
    mb_token: String,
    /// Now Playing: colours from the cover, or the app's theme.
    np_ambient: bool,
    /// Seconds idle before Now Playing goes to its quiet lyrics-only mode (0 = never).
    chill_after: f32,
    /// Track list rows alternate a shade apart (true) or are all the same (false).
    striped_rows: bool,
    side_folders: bool,
    side_playlists: bool,
    side_smart: bool,
    side_counts: bool,
    /// When reports were last sent (Unix seconds), to keep it to a few an hour.
    report_times: Vec<u64>,
    auto_check_updates: bool,
    auto_install_updates: bool,
    /// Unix seconds of the last automatic update check.
    last_update_check: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: ThemeChoice::System,
            zoom: 1.0,
            spelling: Spelling::Mixed,
            wheel: WheelNotation::Camelot,
            tempo_floor: 0.0,
            threads: 0,
            restore_session: true,
            columns: Vec::new(),
            known_columns: Vec::new(),
            language: None,
            window_size: None,
            accent: None,
            inspector_open: false,
            columns_version: 0,
            advanced: false,
            install_id: String::new(),
            motion_art: true,
            sidebar_hover: false,
            side_library: true,
            import_subfolders: true,
            skip_silent_video: true,
            skip_music_video: true,
            group_versions: true,
            mb_enabled: false,
            mb_token: String::new(),
            np_ambient: true,
            chill_after: 45.0,
            striped_rows: true,
            side_folders: true,
            side_playlists: true,
            side_smart: true,
            side_counts: true,
            report_times: Vec::new(),
            auto_check_updates: true,
            auto_install_updates: true,
            last_update_check: 0,
        }
    }
}

const TEMPO_FLOORS: [(f32, &str); 6] = [
    (0.0, "As detected"),
    (60.0, "60 – 120"),
    (70.0, "70 – 140"),
    (80.0, "80 – 160"),
    (90.0, "90 – 180"),
    (100.0, "100 – 200"),
];

impl Settings {
    fn load() -> Self {
        let mut s: Settings = read_config("settings.json").unwrap_or_default();
        // Columns: from settings, else from the old columns.txt, else defaults; then add any new columns once.
        if s.columns.is_empty() {
            let old = config_dir().and_then(|d| std::fs::read_to_string(d.join("columns.txt")).ok());
            match old {
                Some(txt) => {
                    s.columns = txt.trim().split(',').map(str::to_string).collect();
                    s.known_columns = COLS.iter().filter(|c| !c.2.is_empty()).map(|c| c.2.to_string()).collect();
                    s.known_columns.retain(|id| !["star", "rating", "tags"].contains(&id.as_str()));
                }
                None => {
                    s.columns = COLS.iter().filter(|c| !c.2.is_empty() && c.3).map(|c| c.2.to_string()).collect();
                }
            }
        }
        for c in COLS.iter().filter(|c| !c.2.is_empty()) {
            if !s.known_columns.iter().any(|k| k == c.2) {
                s.known_columns.push(c.2.to_string());
                if c.3 && !s.columns.iter().any(|k| k == c.2) {
                    if c.0 == Col::Star {
                        s.columns.insert(0, c.2.to_string());
                    } else {
                        s.columns.push(c.2.to_string());
                    }
                }
            }
        }
        // Columns redesigned (2026-12): back to the essentials once; the rest live in the details panel.
        if s.columns_version < 2 {
            s.columns = COLS.iter().filter(|c| !c.2.is_empty() && c.3).map(|c| c.2.to_string()).collect();
            s.known_columns = COLS.iter().filter(|c| !c.2.is_empty()).map(|c| c.2.to_string()).collect();
            s.columns_version = 2;
        }
        if s.install_id.is_empty() {
            s.install_id = report::new_install_id();
        }
        s.zoom = s.zoom.clamp(0.6, 2.0);
        s
    }

    fn visible(&self) -> Vec<Col> {
        self.columns.iter().filter_map(|id| COLS.iter().find(|c| !c.2.is_empty() && c.2 == id)).map(|c| c.0).collect()
    }

    fn set_visible(&mut self, cols: &[Col]) {
        self.columns = cols.iter().filter_map(|c| COLS.iter().find(|m| m.0 == *c)).map(|m| m.2.to_string()).collect();
    }

    fn key_name(&self, tonic: u8, minor: bool) -> &'static str {
        const SHARP: [&str; 12] = ["C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B"];
        const SHARP_M: [&str; 12] = ["Cm", "C#m", "Dm", "D#m", "Em", "Fm", "F#m", "Gm", "G#m", "Am", "A#m", "Bm"];
        const FLAT: [&str; 12] = ["C", "Db", "D", "Eb", "E", "F", "Gb", "G", "Ab", "A", "Bb", "B"];
        const FLAT_M: [&str; 12] = ["Cm", "Dbm", "Dm", "Ebm", "Em", "Fm", "Gbm", "Gm", "Abm", "Am", "Bbm", "Bm"];
        let t = tonic as usize % 12;
        match (self.spelling, minor) {
            (Spelling::Mixed, _) => analyze::key_name(tonic, minor),
            (Spelling::Sharps, false) => SHARP[t],
            (Spelling::Sharps, true) => SHARP_M[t],
            (Spelling::Flats, false) => FLAT[t],
            (Spelling::Flats, true) => FLAT_M[t],
        }
    }

    fn wheel(&self, tonic: u8, minor: bool) -> String {
        let (n, l) = camelot(tonic, minor);
        match self.wheel {
            WheelNotation::Camelot => format!("{n}{l}"),
            WheelNotation::OpenKey => open_key(n, l),
        }
    }

    fn fold_tempo(&self, bpm: f32) -> f32 {
        let lo = self.tempo_floor;
        let mut b = bpm;
        if lo > 0.0 && b > 0.0 {
            while b < lo {
                b *= 2.0;
            }
            while b >= lo * 2.0 {
                b /= 2.0;
            }
        }
        b
    }
}

/// Camelot 8B (C major) is Open Key 1d, 8A (A minor) is 1m.
fn open_key(n: u8, letter: char) -> String {
    let k = (n as i32 - 8).rem_euclid(12) + 1;
    format!("{k}{}", if letter == 'A' { 'm' } else { 'd' })
}

// ---------------------------------------------------------------- columns

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Col {
    Star,
    Bpm,
    Key,
    Camelot,
    Shift,
    KeyAt,
    Length,
    Rating,
    Quality,
    Format,
    Title,
    Artist,
    Album,
    Tags,
    File,
    Size,
    Codec,
    Rate,
    Bits,
    Channels,
    Bitrate,
    Year,
    Genre,
    Folder,
    Modified,
    Path,
    Lufs,
    Peak,
    Spectrum,
}

/// (column, header, config id, shown by default, initial width). Shift / KeyAt only exist while matching.
const COLS: [(Col, &str, &str, bool, f32); 29] = [
    (Col::Title, "Title", "title", true, 280.0),
    (Col::Artist, "Artist", "artist", true, 180.0),
    (Col::Bpm, "BPM", "bpm", true, 62.0),
    (Col::Key, "Key", "key", true, 52.0),
    (Col::Camelot, "Camelot", "camelot", true, 72.0),
    (Col::Shift, "Tempo Δ", "", true, 80.0),
    (Col::KeyAt, "Match", "", true, 130.0),
    (Col::Length, "Length", "length", true, 64.0),
    (Col::Quality, "Quality", "quality", true, 120.0),
    (Col::Star, "★", "star", false, 26.0),
    (Col::Rating, "Rating", "rating", false, 84.0),
    (Col::Tags, "Tags", "tags", false, 180.0),
    (Col::Album, "Album", "album", false, 160.0),
    (Col::Genre, "Genre", "genre", false, 120.0),
    (Col::Year, "Year", "year", false, 56.0),
    (Col::Format, "Format", "format", false, 280.0),
    (Col::Codec, "Codec", "codec", false, 76.0),
    (Col::Rate, "Sample rate", "rate", false, 96.0),
    (Col::Bits, "Bit depth", "bits", false, 80.0),
    (Col::Channels, "Channels", "channels", false, 120.0),
    (Col::Bitrate, "Bitrate", "bitrate", false, 88.0),
    (Col::Size, "Size", "size", false, 80.0),
    (Col::Folder, "Folder", "folder", false, 180.0),
    (Col::Modified, "Modified", "modified", false, 96.0),
    (Col::File, "File", "file", false, 240.0),
    (Col::Path, "Path", "path", false, 360.0),
    (Col::Lufs, "LUFS", "lufs", false, 64.0),
    (Col::Peak, "Peak", "peak", false, 64.0),
    (Col::Spectrum, "Spectrum", "spectrum", false, 110.0),
];

/// How much of the spare width a column takes when the window is wider than the columns need:
/// names and paths grow, numbers keep their size.
fn flex_weight(col: Col) -> f32 {
    match col {
        Col::Title => 3.0,
        Col::Artist | Col::Album | Col::File => 2.0,
        Col::Path | Col::Folder | Col::Format | Col::Tags => 1.5,
        Col::Genre | Col::Channels | Col::KeyAt => 1.0,
        _ => 0.0,
    }
}

/// Numbers read best right-aligned, as their header is.
fn right_aligned(col: Col) -> bool {
    matches!(col, Col::Bpm | Col::Length | Col::Size | Col::Bitrate | Col::Year | Col::Shift | Col::Rate | Col::Lufs | Col::Peak)
}

/// Lays a cell's content out inside the cell with the same padding on both sides, aligned the
/// way the column reads (numbers right, everything else left), so neighbours never touch.
fn padded<R>(ui: &mut egui::Ui, col: Col, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let r = ui.max_rect();
    let inner = egui::Rect::from_x_y_ranges((r.left() + CELL_PAD)..=(r.right() - CELL_PAD).max(r.left() + CELL_PAD + 1.0), r.y_range());
    let layout = if right_aligned(col) { egui::Layout::right_to_left(egui::Align::Center) } else { egui::Layout::left_to_right(egui::Align::Center) };
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(inner).layout(layout));
    child.set_clip_rect(inner.intersect(ui.clip_rect()));
    let out = add(&mut child);
    ui.advance_cursor_after_rect(r);
    out
}

fn header_name(col: Col, settings: &Settings) -> &'static str {
    match (col, settings.wheel) {
        (Col::Camelot, WheelNotation::OpenKey) => "Open Key",
        _ => tr(COLS.iter().find(|c| c.0 == col).map_or("", |c| c.1)),
    }
}

// ---------------------------------------------------------------- data

#[derive(Clone)]
enum State {
    Pending,
    Done(Analysis),
    Failed(String),
}

#[derive(Clone)]
struct Row {
    /// Unique per row; copies of a row in other tabs share the job id so a pending result reaches them all.
    uid: u64,
    job: u64,
    path: PathBuf,
    name: String,
    state: State,
    /// Manual half / double tempo correction.
    bpm_mult: f32,
    size: u64,
    /// Modification time, Unix seconds.
    mtime: u64,
}

/// What a list in the sidebar is.
#[derive(Clone, PartialEq, Debug)]
enum Kind {
    /// Every track in every playlist and folder.
    Library,
    /// Tracks the user put there.
    Playlist,
    /// Whatever audio is in this folder, picked up again on launch.
    Folder(PathBuf),
    /// Every track that passes saved filters.
    Smart,
}

impl Kind {
    /// Built from the other lists rather than holding tracks of its own.
    fn is_union(&self) -> bool {
        matches!(self, Kind::Library | Kind::Smart)
    }
}

/// A smart list's filters, as saved.
#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(default)]
struct Rules {
    search: String,
    bpm_lo: f32,
    bpm_hi: f32,
    bpm_exact: bool,
    min_rating: u8,
    star_only: bool,
    tag_filter: Vec<String>,
    key_pick: Option<u8>,
    key_minor: bool,
    key_sharps: bool,
    key_compat: bool,
}

/// A track being dragged from the list onto a playlist: paths, title, subtitle.
#[derive(Clone)]
struct RowDrag(Vec<PathBuf>, String, String);

struct Tab {
    /// Stable identity while tabs are reordered.
    id: u64,
    kind: Kind,
    /// For Library and smart lists: the sources' shape when the rows were last gathered.
    union_sig: (usize, usize),
    /// When the tab was opened, for its opening animation.
    born: Instant,
    name: String,
    color: Option<[u8; 3]>,
    rows: Vec<Row>,
    search: String,
    /// 0 = no limit.
    bpm_lo: f32,
    bpm_hi: f32,
    star_only: bool,
    min_rating: u8,
    tag_filter: Vec<String>,
    /// Playback speed change in percent applied to every track in the tab.
    speed: f32,
    /// With key lock the key stays put when the speed changes.
    key_lock: bool,
    /// Row uid the other tracks are matched against.
    reference: Option<u64>,
    tolerance: f32,
    half_double: bool,
    key_match: bool,
    sort: Option<(Col, bool)>,
    /// While renaming: (text being edited, focus requested).
    rename: Option<(String, bool)>,
    /// Paths in this tab, for instant duplicate checks.
    paths: std::collections::HashSet<PathBuf>,
    /// Folder scans still adding files to this tab.
    scanning: usize,
    /// Filtered + sorted rows, reused until something they depend on changes.
    view: Option<(u64, Vec<Item>)>,
    /// Every tag used in this tab with how many tracks carry it, by data generation.
    tag_cache: Option<(u64, Vec<(String, usize)>)>,
    /// Text typed into the Tags filter's search box.
    tag_query: String,
    /// Camelot keys to show (empty = all), worked out from the key picker below.
    key_filter: Vec<(u8, char)>,
    /// Key picker: tonic (0 = C) and mode, sharps or flats, and whether to add harmonic neighbours.
    key_pick: Option<u8>,
    key_minor: bool,
    key_sharps: bool,
    key_compat: bool,
    /// BPM filter: one tempo or a range.
    bpm_exact: bool,
    /// Rows shown after filtering and their total size, for the status bar.
    shown: (usize, u64),
}

static NEXT_TAB_ID: AtomicU64 = AtomicU64::new(1);

impl Tab {
    fn new(name: String) -> Self {
        Self {
            id: NEXT_TAB_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            kind: Kind::Playlist,
            union_sig: (usize::MAX, 0),
            born: Instant::now(),
            name,
            color: None,
            rows: Vec::new(),
            search: String::new(),
            bpm_lo: 0.0,
            bpm_hi: 0.0,
            star_only: false,
            min_rating: 0,
            tag_filter: Vec::new(),
            speed: 0.0,
            key_lock: false,
            reference: None,
            tolerance: 6.0,
            half_double: true,
            key_match: true,
            sort: None,
            rename: None,
            paths: Default::default(),
            scanning: 0,
            view: None,
            tag_cache: None,
            tag_query: String::new(),
            key_filter: Vec::new(),
            key_pick: None,
            key_minor: true,
            key_sharps: false,
            key_compat: false,
            bpm_exact: false,
            shown: (0, 0),
        }
    }

    fn library() -> Self {
        let mut t = Tab::new("All tracks".into());
        t.kind = Kind::Library;
        t
    }

    /// The name shown in the sidebar.
    fn label(&self) -> String {
        if self.kind == Kind::Library { tr("All tracks").to_string() } else { self.name.clone() }
    }

    fn rules(&self) -> Rules {
        Rules {
            search: self.search.clone(),
            bpm_lo: self.bpm_lo,
            bpm_hi: self.bpm_hi,
            bpm_exact: self.bpm_exact,
            min_rating: self.min_rating,
            star_only: self.star_only,
            tag_filter: self.tag_filter.clone(),
            key_pick: self.key_pick,
            key_minor: self.key_minor,
            key_sharps: self.key_sharps,
            key_compat: self.key_compat,
        }
    }

    fn set_rules(&mut self, r: Rules) {
        self.search = r.search;
        (self.bpm_lo, self.bpm_hi, self.bpm_exact) = (r.bpm_lo, r.bpm_hi, r.bpm_exact);
        (self.min_rating, self.star_only) = (r.min_rating, r.star_only);
        self.tag_filter = r.tag_filter;
        (self.key_pick, self.key_minor, self.key_sharps, self.key_compat) = (r.key_pick, r.key_minor, r.key_sharps, r.key_compat);
        self.view = None;
    }
}

#[derive(Serialize, Deserialize, Default)]
enum SavedKind {
    Library,
    #[default]
    Playlist,
    Folder(String),
    Smart,
}

#[derive(Serialize, Deserialize)]
struct SessionTab {
    name: String,
    color: Option<[u8; 3]>,
    #[serde(default)]
    kind: SavedKind,
    #[serde(default)]
    rules: Option<Rules>,
    paths: Vec<String>,
    #[serde(default)]
    speed: f32,
    #[serde(default)]
    key_lock: bool,
}

#[derive(Serialize, Deserialize)]
struct Session {
    tabs: Vec<SessionTab>,
    active: usize,
}

/// A track's tempo and key as played (after the tab's speed change).
#[derive(Clone, Copy)]
struct Eff {
    bpm: f32,
    tonic: u8,
    minor: bool,
}

/// What it takes to bring a track to the reference tempo.
#[derive(Clone, Copy)]
struct Match {
    /// Speed change in percent.
    pct: f32,
    /// 2.0 / 0.5 when the track is matched at double / half time.
    mult: f32,
    tonic: u8,
    cents: f32,
    compatible: bool,
    /// How the shifted key sits against the reference on the Camelot wheel.
    relation: Relation,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Relation {
    Same,
    Up,
    Down,
    Relative,
    Clash,
}

impl Relation {
    fn rank(self) -> u8 {
        match self {
            Relation::Same => 0,
            Relation::Up | Relation::Down => 1,
            Relation::Relative => 2,
            Relation::Clash => 3,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Relation::Same => tr("Same key"),
            Relation::Up => tr("+1 energy"),
            Relation::Down => tr("−1 energy"),
            Relation::Relative => tr("Relative"),
            Relation::Clash => tr("Key clash"),
        }
    }
}

fn shift_key(tonic: u8, semis: f32) -> (u8, f32) {
    let r = semis.round();
    ((tonic as i32 + r as i32).rem_euclid(12) as u8, (semis - r) * 100.0)
}

fn eff(row: &Row, a: &Analysis, speed: f32, key_lock: bool, settings: &Settings) -> Eff {
    let k = 1.0 + speed / 100.0;
    let semis = if key_lock { 0.0 } else { 12.0 * k.log2() };
    let bpm = settings.fold_tempo(a.bpm) * row.bpm_mult * k;
    Eff { bpm, tonic: shift_key(a.tonic, semis).0, minor: a.minor }
}

fn match_to(reference: &Eff, t: &Eff, half_double: bool, key_lock: bool) -> Match {
    let mults: &[f32] = if half_double { &[1.0, 2.0, 0.5] } else { &[1.0] };
    let (mut ratio, mut mult) = (reference.bpm / t.bpm, 1.0);
    for &m in mults {
        let r = reference.bpm / (t.bpm * m);
        if r.log2().abs() < ratio.log2().abs() {
            (ratio, mult) = (r, m);
        }
    }
    let semis = if key_lock { 0.0 } else { 12.0 * ratio.log2() };
    let (tonic, cents) = shift_key(t.tonic, semis);
    let (n1, l1) = camelot(tonic, t.minor);
    let (n2, l2) = camelot(reference.tonic, reference.minor);
    let step = (n1 as i32 - n2 as i32).rem_euclid(12);
    let compatible = n1 == n2 || (l1 == l2 && (step == 1 || step == 11));
    let relation = match (n1 == n2, l1 == l2, step) {
        (true, true, _) => Relation::Same,
        (true, false, _) => Relation::Relative,
        (false, true, 1) => Relation::Up,
        (false, true, 11) => Relation::Down,
        _ => Relation::Clash,
    };
    Match { pct: (ratio - 1.0) * 100.0, mult, tonic, cents, compatible, relation }
}

/// Audio quality, worst to best. Atmos streams (E-AC-3 JOC) are lossy, so they rank below
/// lossless stereo; uncompressed Atmos / ADM masters rank highest.
fn tier_rank(tier: &str) -> f32 {
    match tier {
        "Lossy" => 0.0,
        "Atmos" => 1.0,
        "Lossless" => 2.0,
        "Hi-Res" => 3.0,
        "DSD" => 4.0,
        "ADM" | "Atmos master" => 5.0,
        _ => -1.0,
    }
}

/// Quality sort key: tier, then bit depth, sample rate and bitrate within the tier.
fn quality_key(a: &Analysis) -> Vec<f32> {
    let q = qparts(&a.quality);
    let rate = leading_num(q.rate) * if q.rate.ends_with("MHz") { 1000.0 } else { 1.0 };
    vec![tier_rank(&a.tier), leading_num(q.bits), rate, leading_num(q.bitrate)]
}


enum SortVal {
    Num(f32),
    Text(String),
    /// Compared element by element.
    Nums(Vec<f32>),
}

/// One visible row: index into the tab's rows plus its derived values.
#[derive(Clone)]
struct Item {
    idx: usize,
    /// Other files of the same song (row indices), when versions are grouped.
    versions: Vec<usize>,
    eff: Option<Eff>,
    m: Option<Match>,
    user: UserMeta,
    /// User rating, else the file's.
    rating: u8,
    file_rating: bool,
}

fn sort_val(col: Col, row: &Row, item: &Item) -> Option<SortVal> {
    use SortVal::{Num, Text};
    match col {
        Col::File => return Some(Text(fold(&row.name))),
        Col::Star => return Some(Num(item.user.star as u8 as f32)),
        Col::Size => return Some(Num(row.size as f32)),
        Col::Modified => return Some(Num(row.mtime as f32)),
        Col::Path => return Some(Text(fold(&row.path.to_string_lossy()))),
        Col::Folder => {
            let f = row.path.parent().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            return Some(Text(fold(&f)));
        }
        _ => {}
    }
    let State::Done(a) = &row.state else { return None };
    let e = item.eff?;
    Some(match col {
        Col::Bpm => Num(e.bpm),
        Col::Key => Num(e.tonic as f32 * 2.0 + e.minor as u8 as f32),
        Col::Camelot => {
            let (n, l) = camelot(e.tonic, e.minor);
            Num(n as f32 * 2.0 + (l == 'B') as u8 as f32)
        }
        Col::Shift => Num(item.m?.pct.abs()),
        Col::KeyAt => {
            let m = item.m?;
            Num(camelot(m.tonic, e.minor).0 as f32 - if m.compatible { 100.0 } else { 0.0 })
        }
        Col::Length => Num(a.duration),
        Col::Rating => Num(item.rating as f32),
        Col::Quality => SortVal::Nums(quality_key(a)),
        Col::Format => Text(a.quality.to_lowercase()),
        Col::Title => Text(fold(&a.title)),
        Col::Artist => Text(fold(&a.artist)),
        Col::Album => Text(fold(&a.album)),
        Col::Tags => {
            let all: Vec<&String> = item.user.tags.iter().chain(a.tags.iter()).collect();
            if all.is_empty() {
                return None;
            }
            Text(fold(&all.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(" ")))
        }
        Col::Codec => Text(qparts(&a.quality).codec.to_lowercase()),
        Col::Rate => {
            let r = qparts(&a.quality).rate;
            Num(leading_num(r) * if r.ends_with("MHz") { 1000.0 } else { 1.0 })
        }
        Col::Bits => Num(leading_num(qparts(&a.quality).bits)),
        Col::Channels => Num(channel_count(qparts(&a.quality).channels)),
        Col::Bitrate => Num(leading_num(qparts(&a.quality).bitrate)),
        Col::Year => Num(a.year? as f32),
        Col::Genre => {
            if a.genre.is_empty() {
                return None;
            }
            Text(fold(&a.genre))
        }
        Col::Lufs => Num(a.lufs?),
        Col::Peak => Num(a.true_peak?),
        Col::Spectrum => Num(a.cutoff_hz?),
        Col::Star | Col::File | Col::Size | Col::Modified | Col::Path | Col::Folder => unreachable!(),
    })
}

enum Target {
    Tab(usize),
    New,
}

enum Action {
    Remove(u64),
    RemoveErrors,
    ScaleBpm(u64, f32),
    SetReference(Option<u64>),
    Send { uid: u64, to: Target, remove: bool },
    MatchesToTab(Vec<u64>),
    Reanalyze(u64),
    ToggleStar(PathBuf),
    SetRating(PathBuf, u8),
    EditTags(PathBuf),
    /// Show this row in the details panel (e.g. another version of the song).
    Select(u64),
    Play(PathBuf),
    PlayNext(PathBuf),
    Queue(PathBuf),
    ShuffleList,
    /// Filter the open list by this text (an artist or album).
    Search(String),
}

struct TagEdit {
    path: PathBuf,
    title: String,
    file_tags: Vec<String>,
    text: String,
}

// ---------------------------------------------------------------- app

/// Startup: cache and library load on a thread while the startup card shows progress.
struct Boot {
    rx: mpsc::Receiver<BootMsg>,
    log: Vec<String>,
    started: Instant,
    loaded_at: Option<Instant>,
    update_reported: bool,
    ready_at: Option<Instant>,
}

enum BootMsg {
    Line(String),
    Loaded(Box<(Cache, Library)>),
}

#[allow(dead_code)]
fn platform_label() -> String {
    let os = match std::env::consts::OS {
        "macos" => "macOS",
        "windows" => "Windows",
        "linux" => "Linux",
        o => o,
    };
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        a => a,
    };
    format!("{os} · {arch}")
}

/// The startup card: logo, name and version, then what is loading. Uses the app's own colours.
fn draw_card(ui: &mut egui::Ui, icon: Option<&egui::TextureHandle>, lines: &[(String, bool)], progress: Option<f32>) {
    let rect = ui.max_rect();
    let v = ui.visuals().clone();
    let p = ui.painter();
    p.rect_filled(rect, 0.0, v.panel_fill);

    let left = rect.left() + 36.0;
    let top = rect.top() + 36.0;
    if let Some(icon) = icon {
        let r = egui::Rect::from_min_size(egui::pos2(left, top), egui::vec2(84.0, 84.0));
        p.image(icon.id(), r, egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), Color32::WHITE);
    }
    let tx = left + 84.0 + 22.0;
    p.text(egui::pos2(tx, top + 8.0), egui::Align2::LEFT_TOP, APP_NAME, egui::FontId::proportional(34.0), v.strong_text_color());
    p.text(egui::pos2(tx, top + 52.0), egui::Align2::LEFT_TOP, update::VERSION, egui::FontId::proportional(14.0), v.weak_text_color());

    let mut y = rect.bottom() - 46.0;
    for (text, bright) in lines.iter().rev().take(4) {
        let c = if *bright { v.text_color() } else { v.weak_text_color() };
        p.text(egui::pos2(left, y), egui::Align2::LEFT_BOTTOM, text, egui::FontId::proportional(12.0), c);
        y -= 18.0;
    }
    if let Some(t) = progress {
        let bar = egui::Rect::from_min_size(egui::pos2(left, rect.bottom() - 30.0), egui::vec2(rect.width() - 72.0, 2.0));
        p.rect_filled(bar, 1.0, v.faint_bg_color);
        let w = bar.width() * 0.25;
        let x = bar.left() + (bar.width() - w) * (0.5 - 0.5 * (t * 2.2).cos());
        p.rect_filled(egui::Rect::from_min_size(egui::pos2(x, bar.top()), egui::vec2(w, 2.0)), 1.0, v.weak_text_color());
    }
}

#[derive(Clone)]
enum UpdState {
    Idle,
    Checking,
    UpToDate,
    Available(update::Release),
    /// Bytes downloaded / total.
    Downloading(u64),
    /// Installed; takes effect after a restart.
    Installed(String),
    Failed(String),
}

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Settings: a small outlined gear in the muted icon colour, the same size as the other icons.
fn gear_button(ui: &mut egui::Ui) -> egui::Response {
    let pal = theme::pal(ui.visuals().dark_mode);
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(24.0, 24.0), egui::Sense::click());
    if resp.hovered() {
        ui.painter().rect_filled(rect, 6.0, pal.hover);
    }
    let color = if resp.hovered() { pal.text } else { pal.faint };
    let c = rect.center();
    let (teeth, r_out, r_in) = (8usize, 6.6f32, 5.0f32);
    let n = teeth * 4;
    let pts: Vec<egui::Pos2> = (0..n)
        .map(|i| {
            let a = (i as f32 + 0.5) / n as f32 * std::f32::consts::TAU;
            let r = if i % 4 < 2 { r_out } else { r_in };
            c + egui::vec2(a.cos(), a.sin()) * r
        })
        .collect();
    let stroke = egui::Stroke::new(1.2, color);
    ui.painter().add(egui::Shape::closed_line(pts, stroke));
    ui.painter().circle_stroke(c, 2.0, stroke);
    resp
}

enum JobKind {
    /// Full analysis; true adds loudness and the spectrum check.
    Full(bool),
    /// Cached analysis whose tags need re-reading.
    Tags(Box<Analysis>),
}

type Job = (u64, PathBuf, JobKind);
type JobResult = (u64, Result<Analysis, String>);

struct App {
    tabs: Vec<Tab>,
    active: usize,
    settings: Settings,
    /// Settings as last applied / saved.
    applied: Option<Settings>,
    show_settings: bool,
    /// Column header being dragged to a new position.
    drag_col: Option<Col>,
    tag_edit: Option<TagEdit>,
    jobs: mpsc::Sender<Job>,
    results: mpsc::Receiver<JobResult>,
    next_id: u64,
    cache: Cache,
    library: Library,
    last_session: String,
    last_session_check: Instant,
    /// Interface size being edited in Settings; applied when the slider is released.
    zoom_edit: Option<f32>,
    update: Arc<Mutex<UpdState>>,
    update_progress: Arc<AtomicU64>,
    icon: Option<egui::TextureHandle>,
    mark: Option<egui::TextureHandle>,
    ctx: egui::Context,
    /// Tab being dragged to a new position.
    scroll_to_active: bool,
    /// The settings window has been shown (and focused) since it was opened.
    settings_shown: bool,
    /// Bumped whenever rows, results, ratings or settings change; views rebuild when it moves.
    data_gen: u64,
    scans: mpsc::Receiver<ScanMsg>,
    scan_tx: mpsc::Sender<ScanMsg>,
    profile: (f32, Instant),
    boot: Option<Boot>,
    /// Main window size, remembered between launches.
    window_size: Option<[f32; 2]>,
    /// Keyboard and menu-bar commands.
    cmd_rx: mpsc::Receiver<Cmd>,
    #[cfg(target_os = "macos")]
    _menu: Option<muda::Menu>,
    /// A previous run crashed: its report text.
    crash: Option<String>,
    report: Option<ReportForm>,
    report_rx: Option<mpsc::Receiver<Result<(), String>>>,
    /// A short message for the status bar, e.g. after a one-click report.
    notice: Arc<Mutex<Option<(&'static str, Instant)>>>,
    /// When the open Library or smart list last gathered its rows.
    union_at: Instant,
    /// Hover mode: the sidebar is slid in.
    side_open: bool,
    /// Window buttons hidden (hover mode, sidebar away), and whether they are now.
    want_lights_hidden: bool,
    lights_hidden: bool,
    /// The top bar's vertical middle (points from the window top), where the window buttons line up.
    toolbar_mid: f32,
    /// The window buttons' measured geometry, in app points.
    lights: Lights,
    /// When another list was opened, for the list's fade-in.
    switched_at: Instant,
    shown_list: u64,
    /// Cover art for the selected track.
    art: ArtView,
    /// Editing the selected file's tags.
    meta_edit: Option<MetaEdit>,
    /// Rows picked with ⌘/⇧-click or ⌘A, besides `selected` (which leads: details, anchor).
    picked: std::collections::HashSet<u64>,
    /// The player bar: what's loaded and its controls' state.
    player: Player,
    /// The lyrics view replaces the list.
    show_lyrics: bool,
    /// Bring the selected row into view on the next frame.
    scroll_to_selected: bool,
    /// Now Playing: animation state, and the playing song's cover (with its colours).
    np_state: nowplaying::State,
    np_cover: Option<(PathBuf, Option<egui::TextureHandle>)>,
    np_cover_rx: Option<mpsc::Receiver<(PathBuf, Option<egui::ColorImage>)>>,
    /// The 3D spatial view, opened from the details panel.
    room_open: bool,
    room_view: room::View,
    /// A MusicBrainz lookup for the song being edited.
    mb: Option<MbState>,
    /// Lyrics of the loaded track (looked up once per track).
    lyrics: Option<(PathBuf, Option<lyrics::Lyrics>)>,
    focus_search: bool,
    /// Row shown in the inspector.
    selected: Option<u64>,
    inspector_open: bool,
    settings_section: usize,
    settings_pos: Option<egui::Pos2>,
}

/// Files found by a background folder scan: (path, size, mtime in ns).
enum ScanMsg {
    Batch { tab: u64, files: Vec<(PathBuf, u64, u64)> },
    Done { tab: u64 },
}

impl App {
    fn new(ctx: egui::Context) -> Self {
        let mut settings = Settings::load();
        if !OFFICIAL_BUILD {
            // Source builds are told about new versions but never replace themselves.
            settings.auto_install_updates = false;
        }
        let (cmd_tx, cmd_rx) = mpsc::channel::<Cmd>();
        #[cfg(not(target_os = "macos"))]
        drop(cmd_tx.clone());
        let crash = config_dir().and_then(|d| std::fs::read_to_string(d.join("crash.log")).ok());
        let (scan_tx, scan_rx) = mpsc::channel::<ScanMsg>();
        let (tx, rx) = mpsc::channel::<Job>();
        let (res_tx, res_rx) = mpsc::channel::<JobResult>();
        let rx = Arc::new(Mutex::new(rx));
        let workers = match settings.threads {
            0 => std::thread::available_parallelism().map_or(2, |n| n.get().min(4)),
            n => n.clamp(1, 32),
        };
        for _ in 0..workers {
            let (rx, res_tx, ctx) = (rx.clone(), res_tx.clone(), ctx.clone());
            std::thread::spawn(move || loop {
                lower_thread_priority();
                let job = rx.lock().unwrap().recv();
                let Ok((id, path, kind)) = job else { break };
                let result = std::panic::catch_unwind(|| match kind {
                    JobKind::Full(adv) => {
                        let big = std::fs::metadata(&path).is_ok_and(|m| m.len() > BIG_FILE);
                        let _gate = big.then(|| BIG_GATE.lock().unwrap_or_else(|e| e.into_inner()));
                        analyze::analyze_with(&path, adv)
                    }
                    JobKind::Tags(mut a) => {
                        analyze::refresh_meta(&path, &mut a);
                        Ok(*a)
                    }
                })
                .unwrap_or_else(|_| Err("analysis crashed".into()));
                if res_tx.send((id, result)).is_err() {
                    break;
                }
                // Results are picked up a few times a second, not once per file.
                ctx.request_repaint_after(Duration::from_millis(200));
            });
        }
        let mut app = Self {
            tabs: vec![Tab::library()],
            active: 0,
            settings,
            applied: None,
            show_settings: false,
            drag_col: None,
            tag_edit: None,
            jobs: tx,
            results: res_rx,
            next_id: 0,
            cache: Store { file: "cache.json", map: HashMap::new(), dirty: false, last_save: None, saving: Arc::default() },
            library: Store { file: "library.json", map: HashMap::new(), dirty: false, last_save: None, saving: Arc::default() },
            last_session: String::new(),
            last_session_check: Instant::now(),
            zoom_edit: None,
            update: Arc::new(Mutex::new(UpdState::Idle)),
            update_progress: Arc::default(),
            icon: None,
            mark: None,
            ctx: ctx.clone(),
            scroll_to_active: false,
            settings_shown: false,
            data_gen: 0,
            scans: scan_rx,
            scan_tx,
            profile: (0.0, Instant::now()),
            boot: None,
            window_size: None,
            #[cfg(target_os = "macos")]
            _menu: Some(menubar::install(ctx.clone(), cmd_tx.clone())),
            cmd_rx,
            crash,
            report: None,
            report_rx: None,
            notice: Arc::new(Mutex::new(None)),
            union_at: Instant::now(),
            side_open: false,
            want_lights_hidden: false,
            lights_hidden: false,
            toolbar_mid: 33.0,
            lights: Lights::default(),
            switched_at: Instant::now(),
            shown_list: 0,
            art: ArtView::default(),
            meta_edit: None,
            picked: Default::default(),
            player: Player::default(),
            show_lyrics: false,
            scroll_to_selected: false,
            np_state: nowplaying::State::default(),
            np_cover: None,
            np_cover_rx: None,
            room_open: false,
            room_view: room::View::default(),
            mb: None,
            lyrics: None,
            focus_search: false,
            selected: None,
            inspector_open: false,
            settings_section: 0,
            settings_pos: None,
        };
        if let Ok(icon) = eframe::icon_data::from_png_bytes(ICON_PNG) {
            let img = egui::ColorImage::from_rgba_unmultiplied([icon.width as usize, icon.height as usize], &icon.rgba);
            app.icon = Some(ctx.load_texture("otodori-icon", img, egui::TextureOptions::LINEAR));
        }
        if let Ok(mark) = eframe::icon_data::from_png_bytes(MARK_PNG) {
            let img = egui::ColorImage::from_rgba_unmultiplied([mark.width as usize, mark.height as usize], &mark.rgba);
            app.mark = Some(ctx.load_texture("otodori-mark", img, egui::TextureOptions::LINEAR));
        }
        app.window_size = app.settings.window_size;
        app.inspector_open = app.settings.inspector_open;
        theme::install(&ctx);
        theme::set_accent(app.settings.accent);
        i18n::set(app.settings.language.unwrap_or_else(Lang::system));
        let (boot_tx, boot_rx) = mpsc::channel();
        let boot_ctx = ctx.clone();
        std::thread::spawn(move || {
            let say = |s: String| {
                let _ = boot_tx.send(BootMsg::Line(s));
                boot_ctx.request_repaint();
            };
            say(tr("Loading settings").to_string());
            say(tr("Loading analysis cache").to_string());
            let cache = Cache::load("cache.json");
            say(format!("{} — {}", tr("Loading analysis cache"), trf("{n} tracks", &[("n", &group_thousands(cache.map.len()))])));
            say(tr("Loading ratings & tags").to_string());
            let library = Library::load("library.json");
            let _ = boot_tx.send(BootMsg::Loaded(Box::new((cache, library))));
            boot_ctx.request_repaint();
        });
        app.boot = Some(Boot {
            rx: boot_rx,
            log: Vec::new(),
            started: Instant::now(),
            loaded_at: None,
            update_reported: false,
            ready_at: None,
        });
        app
    }

    /// Runs the startup card. Returns true while it is still showing.
    fn boot_frame(&mut self, ui: &mut egui::Ui, frame: &eframe::Frame) -> bool {
        let ctx = ui.ctx().clone();
        let Some(mut boot) = self.boot.take() else { return false };
        while let Ok(msg) = boot.rx.try_recv() {
            match msg {
                BootMsg::Line(s) => boot.log.push(s),
                BootMsg::Loaded(loaded) => {
                    let (cache, library) = *loaded;
                    self.cache = cache;
                    self.library = library;
                    if self.settings.restore_session {
                        self.restore_session();
                        let n = self.tabs.len();
                        boot.log.push(format!("{} — {n}", tr("Restoring tabs")));
                    }
                    self.ensure_library();
                    if self.settings.auto_check_updates {
                        self.settings.last_update_check = now_secs();
                        self.check_updates();
                    } else {
                        boot.update_reported = true;
                    }
                    boot.loaded_at = Some(Instant::now());
                }
            }
        }
        if let (Some(loaded), false) = (boot.loaded_at, boot.update_reported) {
            // Wait briefly for the update check; it keeps running in the background if slow.
            let line = match self.update_state() {
                UpdState::Checking if loaded.elapsed() < Duration::from_millis(2500) => None,
                UpdState::Checking => Some(String::new()),
                UpdState::UpToDate => Some(tr("Otodori is up to date").to_string()),
                UpdState::Available(r) => Some(trf("{v} is available", &[("v", &r.version)])),
                UpdState::Downloading(_) | UpdState::Installed(_) => Some(tr("Downloading…").to_string()),
                UpdState::Failed(_) => Some(tr("Couldn't check for updates").to_string()),
                UpdState::Idle => Some(String::new()),
            };
            let _ = line;
            boot.update_reported = true; // the check keeps going in the background; no need to wait for it
        }
        if boot.update_reported && boot.ready_at.is_none() {
            boot.log.push(tr("Ready").to_string());
            boot.ready_at = Some(Instant::now());
        }

        let lines: Vec<(String, bool)> = boot.log.iter().enumerate().map(|(i, s)| (s.clone(), i + 1 == boot.log.len())).collect();
        let t = boot.started.elapsed().as_secs_f32();
        egui::CentralPanel::default().frame(egui::Frame::NONE).show(ui, |ui| {
            draw_card(ui, self.icon.as_ref(), &lines, Some(t));
        });
        ctx.request_repaint();

        // Gone as soon as everything is loaded (a short floor avoids a one-frame flash).
        let done = boot.ready_at.is_some() && boot.started.elapsed() > Duration::from_millis(300);
        if !done {
            self.boot = Some(boot);
            return true;
        }
        // Turn the card into the main window.
        let mut size = egui::Vec2::from(self.window_size.unwrap_or(MAIN_SIZE));
        let card = ctx.input(|i| i.viewport().outer_rect);
        let monitor = ctx.input(|i| i.viewport().monitor_size);
        #[cfg(target_os = "macos")]
        set_window_buttons_hidden(frame, false);
        #[cfg(not(target_os = "macos"))]
        {
            let _ = frame;
            ctx.send_viewport_cmd(egui::ViewportCommand::Decorations(true));
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Resizable(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(egui::vec2(640.0, 320.0)));
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(size));
        if let Some(m) = monitor {
            // Never bigger than the screen it opens on.
            size = size.min(m - egui::vec2(40.0, 80.0)).max(egui::vec2(640.0, 320.0));
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(size));
        if let Some(card) = card {
            // Centre on the startup card, which the system placed on the current screen.
            let pos = card.center() - size / 2.0 - egui::vec2(0.0, 14.0);
            ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(pos.x, pos.y.max(25.0))));
        }
        if self.show_settings {
            self.settings_shown = false;
        }
        false
    }

    fn update_state(&self) -> UpdState {
        self.update.lock().map(|s| s.clone()).unwrap_or(UpdState::Idle)
    }

    /// Checks GitHub in the background; installs right away when automatic installs are on.
    fn check_updates(&mut self) {
        let (state, progress, ctx) = (self.update.clone(), self.update_progress.clone(), self.ctx.clone());
        let auto_install = self.settings.auto_install_updates;
        *state.lock().unwrap() = UpdState::Checking;
        std::thread::spawn(move || {
            let next = match update::check() {
                Ok(None) => UpdState::UpToDate,
                Ok(Some(r)) if auto_install && r.asset.is_some() => {
                    *state.lock().unwrap() = UpdState::Downloading(r.asset.as_ref().map_or(0, |a| a.1));
                    ctx.request_repaint();
                    match update::install(&r, &progress) {
                        Ok(()) => UpdState::Installed(r.version),
                        Err(e) => UpdState::Failed(e),
                    }
                }
                Ok(Some(r)) => UpdState::Available(r),
                Err(e) => UpdState::Failed(e),
            };
            *state.lock().unwrap() = next;
            ctx.request_repaint();
        });
    }

    fn install_update(&mut self, r: update::Release) {
        if !OFFICIAL_BUILD {
            // A source build never swaps itself out; show the release instead.
            self.ctx.open_url(egui::OpenUrl::new_tab(r.page));
            return;
        }
        let (state, progress, ctx) = (self.update.clone(), self.update_progress.clone(), self.ctx.clone());
        *state.lock().unwrap() = UpdState::Downloading(r.asset.as_ref().map_or(0, |a| a.1));
        std::thread::spawn(move || {
            let next = match update::install(&r, &progress) {
                Ok(()) => UpdState::Installed(r.version),
                Err(e) => UpdState::Failed(e),
            };
            *state.lock().unwrap() = next;
            ctx.request_repaint();
        });
    }

    fn restart(&mut self, ctx: &egui::Context) {
        self.cache.save(true);
        self.library.save(true);
        self.save_session(true);
        write_config("settings.json", &self.settings);
        update::relaunch();
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    fn id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    /// Scans files and folders on a background thread; rows arrive in batches.
    fn add_to(&mut self, tab: usize, paths: &[PathBuf]) {
        let tab_id = self.tabs[tab].id;
        self.tabs[tab].scanning += 1;
        let (tx, ctx, paths) = (self.scan_tx.clone(), self.ctx.clone(), paths.to_vec());
        let s = &self.settings;
        let rules = ImportRules { subfolders: s.import_subfolders, skip_silent_video: s.skip_silent_video, skip_music_video: s.skip_music_video };
        std::thread::spawn(move || {
            let mut batch = Vec::with_capacity(256);
            let mut last = Instant::now();
            walk_audio(&paths, rules, &mut |p| {
                let (size, mtime) = file_sig(&p).unwrap_or((0, 0));
                batch.push((p, size, mtime));
                if batch.len() >= 256 || last.elapsed() > Duration::from_millis(150) {
                    let _ = tx.send(ScanMsg::Batch { tab: tab_id, files: std::mem::take(&mut batch) });
                    ctx.request_repaint();
                    last = Instant::now();
                }
            });
            if !batch.is_empty() {
                let _ = tx.send(ScanMsg::Batch { tab: tab_id, files: batch });
            }
            let _ = tx.send(ScanMsg::Done { tab: tab_id });
            ctx.request_repaint();
        });
    }

    fn add_rows(&mut self, tab_id: u64, files: Vec<(PathBuf, u64, u64)>) {
        let Some(tab) = self.tabs.iter().position(|t| t.id == tab_id) else { return };
        for (path, size, mtime) in files {
            if self.tabs[tab].paths.contains(&path) {
                continue;
            }
            let name = analyze::clean_text(
                &path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned()),
            );
            let (uid, job) = (self.id(), self.id());
            let adv = self.settings.advanced;
            let cached = self.cache.get_sig(&path, size, mtime).map(|e| {
                let mut e = e.clone();
                e.analysis.retier();
                e
            });
            let (state, bpm_mult, kind) = match cached.as_ref() {
                // Advanced analysis switched on after this file was analysed: run it again, quietly.
                Some(e) if adv && !e.analysis.advanced => (State::Done(e.analysis.clone()), e.bpm_mult, Some(JobKind::Full(true))),
                Some(e) if e.analysis.meta_version < analyze::META_VERSION => {
                    (State::Done(e.analysis.clone()), e.bpm_mult, Some(JobKind::Tags(Box::new(e.analysis.clone()))))
                }
                Some(e) => (State::Done(e.analysis.clone()), e.bpm_mult, None),
                None => (State::Pending, 1.0, Some(JobKind::Full(adv))),
            };
            let t = &mut self.tabs[tab];
            t.paths.insert(path.clone());
            t.rows.push(Row { uid, job, path: path.clone(), name, state, bpm_mult, size, mtime: mtime / 1_000_000_000 });
            if let Some(kind) = kind {
                let _ = self.jobs.send((job, path, kind));
            }
        }
        self.data_gen += 1;
    }

    /// Loose files go into the active tab; each folder gets a tab named after it
    /// (reusing the active tab when it is still empty).
    fn handle_drop(&mut self, paths: Vec<PathBuf>) {
        let (dirs, files): (Vec<PathBuf>, Vec<PathBuf>) = paths.into_iter().partition(|p| p.is_dir());
        if !files.is_empty() {
            // Into the open playlist; otherwise into "Added files", which every view of everything shows.
            let dest = if self.tabs[self.active].kind == Kind::Playlist { self.active } else { self.loose_list() };
            self.add_to(dest, &files);
        }
        for dir in dirs {
            // A folder becomes a folder list (or refreshes the one it already is).
            if let Some(i) = self.tabs.iter().position(|t| t.kind == Kind::Folder(dir.clone())) {
                self.add_to(i, &[dir]);
                self.active = i;
                continue;
            }
            let name = analyze::clean_text(
                &dir.file_name().map_or_else(|| dir.display().to_string(), |n| n.to_string_lossy().into_owned()),
            );
            let i = self.new_tab(name);
            self.tabs[i].kind = Kind::Folder(dir.clone());
            self.add_to(i, &[dir]);
            self.active = i;
        }
    }

    fn new_tab(&mut self, name: String) -> usize {
        self.tabs.push(Tab::new(name));
        self.tabs.len() - 1
    }

    fn next_tab_name(&self) -> String {
        let base = tr("New playlist");
        (1..)
            .map(|n| if n == 1 { base.to_string() } else { format!("{base} {n}") })
            .find(|n| !self.tabs.iter().any(|t| &t.name == n))
            .unwrap_or_default()
    }

    /// All tracks is always there, at the top.
    fn ensure_library(&mut self) {
        if !self.tabs.iter().any(|t| t.kind == Kind::Library) {
            self.tabs.insert(0, Tab::library());
            self.active += 1;
        }
        self.active = self.active.min(self.tabs.len() - 1);
    }

    /// The playlist that takes files dropped while a view of everything is open.
    fn loose_list(&mut self) -> usize {
        let name = tr("Added files");
        if let Some(i) = self.tabs.iter().position(|t| t.kind == Kind::Playlist && t.name == name) {
            return i;
        }
        self.new_tab(name.to_string())
    }

    /// Gathers the rows of the open Library or smart list from the playlists and folders.
    fn refresh_union(&mut self) {
        let active = self.active;
        if !self.tabs[active].kind.is_union() {
            return;
        }
        let sources = || self.tabs.iter().filter(|t| !t.kind.is_union());
        let sig = (sources().map(|t| t.rows.len()).sum::<usize>(), sources().count());
        if self.tabs[active].union_sig == sig {
            return;
        }
        // While folders are still being scanned, gather at most a few times a second.
        let scanning = self.tabs.iter().any(|t| t.scanning > 0);
        if scanning && self.union_at.elapsed() < Duration::from_millis(400) {
            self.ctx.request_repaint_after(Duration::from_millis(400));
            return;
        }
        self.union_at = Instant::now();
        let old: HashMap<PathBuf, u64> = self.tabs[active].rows.iter().map(|r| (r.path.clone(), r.uid)).collect();
        let mut seen = std::collections::HashSet::new();
        let mut rows: Vec<Row> = Vec::new();
        for t in self.tabs.iter().filter(|t| !t.kind.is_union()) {
            for r in &t.rows {
                if seen.insert(r.path.clone()) {
                    rows.push(r.clone());
                }
            }
        }
        for r in &mut rows {
            r.uid = match old.get(&r.path) {
                Some(u) => *u,
                None => self.id(),
            };
        }
        let t = &mut self.tabs[active];
        t.rows = rows;
        t.paths = seen;
        t.union_sig = sig;
        t.view = None;
        self.data_gen += 1;
    }

    fn close_tab(&mut self, i: usize) {
        if self.tabs[i].kind == Kind::Library {
            return;
        }
        self.tabs.remove(i);
        self.ensure_library();
        if self.active > i || self.active >= self.tabs.len() {
            self.active = self.active.saturating_sub(1);
        }
    }

    fn session(&self) -> Session {
        Session {
            tabs: self
                .tabs
                .iter()
                .map(|t| SessionTab {
                    name: t.name.clone(),
                    color: t.color,
                    kind: match &t.kind {
                        Kind::Library => SavedKind::Library,
                        Kind::Playlist => SavedKind::Playlist,
                        Kind::Folder(p) => SavedKind::Folder(path_key(p)),
                        Kind::Smart => SavedKind::Smart,
                    },
                    rules: (t.kind == Kind::Smart).then(|| t.rules()),
                    // Only playlists need their tracks listed; the rest are found again.
                    paths: if t.kind == Kind::Playlist { t.rows.iter().map(|r| path_key(&r.path)).collect() } else { Vec::new() },
                    speed: t.speed,
                    key_lock: t.key_lock,
                })
                .collect(),
            active: self.active,
        }
    }

    fn restore_session(&mut self) {
        let Some(s) = read_config::<Session>("session.json") else { return };
        if s.tabs.is_empty() {
            return;
        }
        self.tabs.clear();
        for st in s.tabs {
            let i = self.new_tab(st.name);
            // Restored tabs are simply there; only new ones animate in.
            self.tabs[i].born = Instant::now().checked_sub(Duration::from_secs(2)).unwrap_or_else(Instant::now);
            let t = &mut self.tabs[i];
            (t.color, t.speed, t.key_lock) = (st.color, st.speed, st.key_lock);
            match st.kind {
                SavedKind::Library => t.kind = Kind::Library,
                SavedKind::Smart => {
                    t.kind = Kind::Smart;
                    t.set_rules(st.rules.unwrap_or_default());
                }
                SavedKind::Folder(root) => {
                    // Scanned again, so new files show up and deleted ones are gone.
                    let root = PathBuf::from(root);
                    t.kind = Kind::Folder(root.clone());
                    self.add_to(i, &[root]);
                }
                SavedKind::Playlist => {
                    let paths: Vec<PathBuf> = st.paths.iter().map(PathBuf::from).collect();
                    self.add_to(i, &paths);
                }
            }
        }
        self.active = s.active.min(self.tabs.len() - 1);
    }

    fn save_session(&mut self, force: bool) {
        if !force && self.last_session_check.elapsed() < Duration::from_secs(3) {
            return;
        }
        self.last_session_check = Instant::now();
        if !force && self.tabs.iter().any(|t| t.scanning > 0) {
            return;
        }
        let session = if self.settings.restore_session { self.session() } else { Session { tabs: vec![], active: 0 } };
        let json = serde_json::to_string(&session).unwrap_or_default();
        if json != self.last_session && write_config("session.json", &session) {
            self.last_session = json;
        }
    }

    fn apply(&mut self, action: Action) {
        // A menu action on one of several picked rows applies to all of them.
        let many = |uid: u64, s: &Self| s.picked.len() > 1 && s.picked.contains(&uid);
        match action {
            Action::Remove(uid) if many(uid, self) => {
                for u in self.picked_or_selected() {
                    self.apply_inner(Action::Remove(u));
                }
                self.picked.clear();
            }
            Action::Send { uid, to, remove } if many(uid, self) => {
                let uids = self.picked_or_selected();
                let dest = match to {
                    Target::Tab(i) => i,
                    Target::New => {
                        let n = self.next_tab_name();
                        self.new_tab(n)
                    }
                };
                for u in uids {
                    self.apply_inner(Action::Send { uid: u, to: Target::Tab(dest), remove });
                }
            }
            Action::PlayNext(p) if self.picked.len() > 1 => {
                let paths = self.picked_paths();
                if paths.contains(&p) {
                    for q in paths.into_iter().rev() {
                        self.player.queue.push_front(q);
                    }
                } else {
                    self.player.queue.push_front(p);
                }
            }
            Action::Queue(p) if self.picked.len() > 1 => {
                let paths = self.picked_paths();
                if paths.contains(&p) {
                    self.player.queue.extend(paths);
                } else {
                    self.player.queue.push_back(p);
                }
            }
            other => self.apply_inner(other),
        }
        self.data_gen += 1;
        for t in &mut self.tabs {
            if t.paths.len() != t.rows.len() {
                t.paths = t.rows.iter().map(|r| r.path.clone()).collect();
            }
        }
    }

    fn apply_inner(&mut self, action: Action) {
        let active = self.active;
        match action {
            Action::Remove(uid) => {
                let Some(path) = self.tabs[active].rows.iter().find(|r| r.uid == uid).map(|r| r.path.clone()) else { return };
                // From a view of everything, a track leaves every list.
                let everywhere = self.tabs[active].kind.is_union();
                for (i, t) in self.tabs.iter_mut().enumerate() {
                    if i == active || everywhere {
                        t.rows.retain(|r| r.path != path);
                        t.paths.remove(&path);
                    }
                }
            }
            Action::RemoveErrors => {
                let everywhere = self.tabs[active].kind.is_union();
                for (i, t) in self.tabs.iter_mut().enumerate() {
                    if i == active || everywhere {
                        t.rows.retain(|r| !matches!(r.state, State::Failed(_)));
                        t.paths = t.rows.iter().map(|r| r.path.clone()).collect();
                    }
                }
            }
            Action::ScaleBpm(uid, k) => {
                if let Some(r) = self.tabs[active].rows.iter_mut().find(|r| r.uid == uid) {
                    r.bpm_mult *= k;
                    let (path, mult) = (r.path.clone(), r.bpm_mult);
                    for row in self.tabs.iter_mut().flat_map(|t| t.rows.iter_mut()).filter(|x| x.path == path) {
                        row.bpm_mult = mult;
                    }
                    if let Some(e) = self.cache.map.get_mut(&path_key(&path)) {
                        e.bpm_mult = mult;
                        self.cache.dirty = true;
                    }
                }
            }
            Action::Reanalyze(uid) => {
                let Some(path) = self.tabs[active].rows.iter().find(|r| r.uid == uid).map(|r| r.path.clone()) else {
                    return;
                };
                let job = self.id();
                for row in self.tabs.iter_mut().flat_map(|t| t.rows.iter_mut()).filter(|r| r.path == path) {
                    row.job = job;
                    row.state = State::Pending;
                    row.bpm_mult = 1.0;
                }
                let _ = self.jobs.send((job, path, JobKind::Full(self.settings.advanced)));
            }
            Action::SetReference(r) => {
                self.tabs[active].reference = r;
                self.tabs[active].sort = None;
            }
            Action::Send { uid, to, remove } => {
                let Some(mut row) = self.tabs[active].rows.iter().find(|r| r.uid == uid).cloned() else { return };
                row.uid = self.id();
                let dest = match to {
                    Target::Tab(i) => i,
                    Target::New => {
                        let n = self.next_tab_name();
                        self.new_tab(n)
                    }
                };
                if self.tabs[dest].paths.insert(row.path.clone()) {
                    self.tabs[dest].rows.push(row);
                }
                if remove {
                    let t = &mut self.tabs[active];
                    if let Some(p) = t.rows.iter().find(|r| r.uid == uid).map(|r| r.path.clone()) {
                        t.paths.remove(&p);
                    }
                    t.rows.retain(|r| r.uid != uid);
                }
            }
            Action::MatchesToTab(uids) => {
                let src = &self.tabs[active];
                let Some(ref_uid) = src.reference else { return };
                let title = src
                    .rows
                    .iter()
                    .find(|r| r.uid == ref_uid)
                    .map(|r| match &r.state {
                        State::Done(a) => a.title.clone(),
                        _ => r.name.clone(),
                    })
                    .unwrap_or_default();
                let (tolerance, half_double, key_match, key_lock, speed, color) =
                    (src.tolerance, src.half_double, src.key_match, src.key_lock, src.speed, src.color);
                let picked: Vec<Row> =
                    uids.iter().filter_map(|u| src.rows.iter().find(|r| r.uid == *u).cloned()).collect();
                let dest = self.new_tab(format!("≈ {title}"));
                for mut row in picked {
                    let is_ref = row.uid == ref_uid;
                    row.uid = self.id();
                    if is_ref {
                        self.tabs[dest].reference = Some(row.uid);
                    }
                    self.tabs[dest].rows.push(row);
                }
                let t = &mut self.tabs[dest];
                (t.tolerance, t.half_double, t.key_match, t.key_lock, t.speed, t.color) =
                    (tolerance, half_double, key_match, key_lock, speed, color);
                self.active = dest;
            }
            Action::Select(uid) => self.selected = Some(uid),
            Action::Play(p) => self.play(p),
            Action::PlayNext(p) => self.player.queue.push_front(p),
            Action::Queue(p) => self.player.queue.push_back(p),
            Action::ShuffleList => {
                self.player.shuffle = true;
                self.player.track = self.view_order().first().and_then(|u| self.tabs[active].rows.iter().find(|r| r.uid == *u)).map(|r| r.path.clone());
                if let Some(p) = self.next_track(true) {
                    self.play(p);
                }
            }
            Action::Search(text) => {
                self.tabs[active].search = text;
                self.show_lyrics = false;
            }
            Action::ToggleStar(path) => self.library.update(&path, |m| m.star = !m.star),
            Action::SetRating(path, r) => self.library.update(&path, |m| m.rating = r),
            Action::EditTags(path) => {
                let row = self.tabs.iter().flat_map(|t| t.rows.iter()).find(|r| r.path == path);
                let (title, file_tags) = match row.map(|r| (&r.state, &r.name)) {
                    Some((State::Done(a), _)) => (a.title.clone(), a.tags.clone()),
                    Some((_, name)) => (name.clone(), Vec::new()),
                    None => (String::new(), Vec::new()),
                };
                let text = self.library.get(&path).tags.join(", ");
                self.tag_edit = Some(TagEdit { path, title, file_tags, text });
            }
        }
    }



    fn color_menu(&mut self, ui: &mut egui::Ui, i: usize) {
        const SWATCHES: [[u8; 3]; 10] = [
            [229, 72, 77], [245, 140, 60], [245, 200, 70], [120, 200, 90], [60, 180, 150],
            [70, 160, 240], [100, 110, 240], [160, 100, 230], [230, 100, 180], [140, 140, 150],
        ];
        ui.horizontal_wrapped(|ui| {
            ui.set_max_width(200.0);
            for c in SWATCHES {
                let (r, resp) = ui.allocate_exact_size(egui::vec2(18.0, 18.0), egui::Sense::click());
                ui.painter().rect_filled(r, 4.0, Color32::from_rgb(c[0], c[1], c[2]));
                if self.tabs[i].color == Some(c) {
                    ui.painter().rect_stroke(r.expand(1.5), 5.0, egui::Stroke::new(2.0, ui.visuals().strong_text_color()), egui::StrokeKind::Outside);
                }
                if resp.clicked() {
                    self.tabs[i].color = Some(c);
                }
            }
        });
        ui.separator();
        ui.label(tr("Custom"));
        let [r, g, b] = self.tabs[i].color.unwrap_or([90, 170, 255]);
        let mut c = Color32::from_rgb(r, g, b);
        if egui::widgets::color_picker::color_picker_color32(ui, &mut c, egui::widgets::color_picker::Alpha::Opaque) {
            self.tabs[i].color = Some([c.r(), c.g(), c.b()]);
        }
        ui.separator();
        if ui.button(tr("None")).clicked() {
            self.tabs[i].color = None;
            ui.close();
        }
    }

    /// Settings open in a window of their own that can be moved and resized.
    /// Row uids of the open list in the order shown.
    fn view_order(&self) -> Vec<u64> {
        let t = &self.tabs[self.active];
        t.view.as_ref().map(|(_, items)| items.iter().filter_map(|it| t.rows.get(it.idx).map(|r| r.uid)).collect()).unwrap_or_default()
    }

    fn picked_paths(&self) -> Vec<PathBuf> {
        let t = &self.tabs[self.active];
        self.picked_or_selected().into_iter().filter_map(|u| t.rows.iter().find(|r| r.uid == u).map(|r| r.path.clone())).collect()
    }

    /// The picked rows (or just the selected one).
    fn picked_or_selected(&self) -> Vec<u64> {
        if self.picked.len() > 1 {
            self.view_order().into_iter().filter(|u| self.picked.contains(u)).collect()
        } else {
            self.selected.into_iter().collect()
        }
    }

    fn play(&mut self, path: PathBuf) {
        if self.player.engine.is_none() {
            match playback::Engine::new() {
                Ok(mut e) => {
                    let ctx = self.ctx.clone();
                    e.set_waker(move || ctx.request_repaint());
                    if self.player.volume <= 0.0 {
                        self.player.volume = 0.8;
                    }
                    e.set_volume(self.player.volume);
                    self.player.engine = Some(e);
                }
                Err(err) => {
                    let _ = err;
                    *self.notice.lock().unwrap_or_else(|e| e.into_inner()) = Some((tr("No audio output found"), Instant::now()));
                }
            }
        }
        if let Some(e) = self.player.engine.as_mut() {
            e.load(&path, 0.0);
            e.play();
        }
        self.player.track = Some(path);
        self.player.playing = true;
    }

    /// The playing song's files, best first: same title and artist, lengths within 3 s.
    fn track_versions(&mut self) -> Vec<nowplaying::Version> {
        let Some(path) = self.player.track.clone() else { return Vec::new() };
        let rows = || self.tabs.iter().flat_map(|t| t.rows.iter());
        let done = rows().filter(|r| matches!(r.state, State::Done(_))).count();
        if let Some((k, v)) = &self.player.versions {
            if k.0 == path && k.1 == done {
                return v.clone();
            }
        }
        let mut out: Vec<(f32, nowplaying::Version)> = Vec::new();
        if let Some(State::Done(a)) = rows().find(|r| r.path == path).map(|r| &r.state) {
            let (kt, ka) = song_key(&a.title, &a.artist);
            let mut seen = std::collections::HashSet::new();
            for r in rows() {
                let State::Done(b) = &r.state else { continue };
                if kt.is_empty() || !seen.insert(&r.path) {
                    continue;
                }
                let (t, ar) = song_key(&b.title, &b.artist);
                if t != kt || !(ar == ka || ar.is_empty() || ka.is_empty()) || (b.duration - a.duration).abs() > 3.0 {
                    continue;
                }
                let q = qparts(&b.quality);
                let label = match quality_badge(&b.tier) {
                    "" => q.codec.to_string(),
                    s => s.to_string(),
                };
                let detail: Vec<&str> = if b.tier == "Lossy" { vec![q.codec, q.bitrate] } else { vec![q.codec, q.bits, q.rate, q.channels] };
                let detail = detail.into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ");
                out.push((tier_rank(&b.tier), nowplaying::Version { label, detail, path: r.path.clone() }));
            }
        }
        out.sort_by(|a, b| b.0.total_cmp(&a.0));
        let v: Vec<_> = out.into_iter().map(|(_, v)| v).collect();
        self.player.versions = Some(((path, done), v.clone()));
        v
    }

    /// Carries on from the same moment in another file of the playing song.
    fn switch_version(&mut self, to: PathBuf) {
        if self.player.track.as_ref() == Some(&to) {
            return;
        }
        let Some(e) = self.player.engine.as_mut() else { return };
        let (pos, playing) = (e.position(), e.is_playing());
        e.load(&to, pos);
        if !playing {
            e.pause();
        }
        let versions = self.player.versions.take().map(|((_, done), v)| (done, v));
        self.player.track = Some(to.clone());
        if let Some((done, v)) = versions {
            self.player.versions = Some(((to, done), v));
        }
    }

    fn toggle_play(&mut self) {
        let Some(e) = self.player.engine.as_mut() else {
            if let Some(p) = self.player.track.clone() {
                self.play(p);
            }
            return;
        };
        if e.is_playing() {
            e.pause();
            self.player.playing = false;
        } else {
            if e.finished() {
                e.seek(0.0);
            }
            e.play();
            self.player.playing = true;
        }
    }

    /// Keeps the bar in step with the engine: track end, errors, repaint while playing.
    fn tick_player(&mut self, ctx: &egui::Context) {
        let Some(e) = self.player.engine.as_mut() else { return };
        if let Some(err) = e.error() {
            if self.player.playing {
                self.player.playing = false;
                let _ = err;
                *self.notice.lock().unwrap_or_else(|e| e.into_inner()) = Some((tr("Couldn't play this file"), Instant::now()));
            }
        }
        if self.player.playing && e.finished() {
            if self.player.repeat {
                e.seek(0.0);
                e.play();
            } else if let Some(next) = self.next_track(true) {
                self.play(next);
            } else {
                self.player.playing = false;
            }
        }
        if self.player.playing {
            ctx.request_repaint_after(Duration::from_millis(33));
        }
    }

    /// The previous or next track in the open list's current order.
    fn next_track(&mut self, forward: bool) -> Option<PathBuf> {
        if forward {
            if let Some(q) = self.player.queue.pop_front() {
                return Some(q);
            }
        }
        let cur = self.player.track.clone()?;
        let tab = &self.tabs[self.active];
        let items: &[Item] = tab.view.as_ref().map(|(_, items)| items.as_slice()).unwrap_or(&[]);
        let order: Vec<&PathBuf> = items.iter().filter_map(|it| tab.rows.get(it.idx).map(|r| &r.path)).collect();
        // Playing another version of a grouped song counts as being on that song.
        let here = order.iter().position(|p| **p == cur).or_else(|| items.iter().position(|it| it.versions.iter().any(|&v| tab.rows.get(v).is_some_and(|r| r.path == cur))));
        if order.is_empty() {
            return None;
        }
        let next = if self.player.shuffle {
            let n = order.len();
            let seed = Instant::now().elapsed().subsec_nanos() as usize ^ now_secs() as usize;
            order[seed.wrapping_mul(2_654_435_761) % n].clone()
        } else {
            match here {
                Some(i) if forward => order[(i + 1) % order.len()].clone(),
                Some(i) => order[(i + order.len() - 1) % order.len()].clone(),
                None => order[0].clone(),
            }
        };
        Some(next)
    }

    /// The floating player at the bottom of the list, like Apple Music's. Drag it to move it;
    /// double-click its background for the compact form.
    fn player_bar(&mut self, ctx: &egui::Context, pal: &theme::Pal, list: egui::Rect) {
        let Some(path) = self.player.track.clone() else { return };
        if list == egui::Rect::NOTHING {
            return;
        }
        let row = self.tabs.iter().flat_map(|t| t.rows.iter()).find(|r| r.path == path);
        let (title, artist, album, duration, tier) = match row.map(|r| (&r.state, &r.name)) {
            Some((State::Done(a), _)) => (a.title.clone(), a.artist.clone(), a.album.clone(), a.duration, a.tier.clone()),
            Some((_, name)) => (name.clone(), String::new(), String::new(), 0.0, String::new()),
            None => (path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(), String::new(), String::new(), 0.0, String::new()),
        };
        let versions = self.track_versions();
        let current = versions.iter().position(|v| v.path == path).unwrap_or(0);
        let badge = match quality_badge(&tier) {
            "" if versions.len() > 1 => versions[current].label.clone(),
            b => b.to_string(),
        };
        let mut pick_version: Option<usize> = None;
        let cover = (self.art.path.as_ref() == Some(&path)).then(|| self.art.texture.clone()).flatten();
        let (pos, dur) = match &self.player.engine {
            Some(e) => (e.position(), e.duration().unwrap_or(duration as f64)),
            None => (0.0, duration as f64),
        };
        let compact = self.player.compact;
        const H: f32 = 56.0;
        let w = if compact { 300.0 } else { (list.width() - 48.0).clamp(420.0, 760.0) };
        let home = egui::pos2(list.center().x, list.bottom() - 16.0 - H / 2.0);
        // Where the user dragged it, kept inside the list.
        let center = home + self.player.offset;
        let half = egui::vec2(w, H) / 2.0;
        // Kept inside the list; when the list is smaller than the bar, centred on it (clamp would panic).
        let keep = |v: f32, lo: f32, hi: f32| if lo <= hi { v.clamp(lo, hi) } else { (lo + hi) / 2.0 };
        let center = egui::pos2(keep(center.x, list.left() + half.x + 8.0, list.right() - half.x - 8.0), keep(center.y, list.top() + half.y + 44.0, list.bottom() - half.y - 8.0));
        let rect = egui::Rect::from_center_size(center, egui::vec2(w, H));
        let mut clicked: Option<PIcon> = None;
        let mut seek_to: Option<f64> = None;
        let mut volume = self.player.volume;
        let mut go: Option<Action> = None;
        let mut drag = egui::Vec2::ZERO;
        let mut toggle_compact = false;
        egui::Area::new(egui::Id::unique("player-bar"))
            .order(egui::Order::Middle)
            .fixed_pos(rect.min)
            .show(ctx, |ui| {
                // The bar's own background takes drags (move) and double-clicks (compact).
                let bg = ui.interact(rect, egui::Id::unique("player-bg"), egui::Sense::click_and_drag());
                if bg.dragged() {
                    drag = bg.drag_delta();
                }
                if bg.double_clicked() {
                    toggle_compact = true;
                }
                egui::Frame::new()
                    .fill(pal.raised)
                    .stroke(egui::Stroke::new(1.0, pal.border))
                    .corner_radius(H / 2.0)
                    .shadow(egui::epaint::Shadow { offset: [0, 8], blur: 28, spread: 0, color: Color32::from_black_alpha(120) })
                    .inner_margin(egui::Margin::symmetric(14, 0))
                    .show(ui, |ui| {
                        ui.set_width(w - 28.0);
                        ui.set_height(H);
                        ui.horizontal_centered(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            let p = &self.player;
                            let transport: &[(PIcon, bool)] = if compact {
                                &[(PIcon::Prev, false), (if p.playing { PIcon::Pause } else { PIcon::Play }, false), (PIcon::Next, false)]
                            } else {
                                &[(PIcon::Shuffle, p.shuffle), (PIcon::Prev, false), (if p.playing { PIcon::Pause } else { PIcon::Play }, false), (PIcon::Next, false), (PIcon::Repeat, p.repeat)]
                            };
                            for &(icon, on) in transport {
                                if player_icon(ui, pal, icon, on).clicked() {
                                    clicked = Some(icon);
                                }
                            }
                            ui.add_space(10.0);
                            let right_w = if compact { 0.0 } else { 2.0 * 32.0 + 8.0 };
                            let mid_w = (ui.available_width() - right_w).max(80.0);
                            // The song area (cover and text) opens Now Playing; its links and the progress line sit on top.
                            let (mid, open) = ui.allocate_exact_size(egui::vec2(mid_w, H), egui::Sense::click());
                            if open.hovered() {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            if open.clicked() {
                                clicked = Some(PIcon::Lyrics);
                            }
                            let art = egui::Rect::from_min_size(egui::pos2(mid.left(), mid.center().y - 18.0), egui::vec2(36.0, 36.0));
                            match &cover {
                                Some(t) => {
                                    egui::Image::new((t.id(), art.size())).corner_radius(5.0).paint_at(ui, art);
                                }
                                None => {
                                    ui.painter().rect_filled(art, 5.0, pal.hover);
                                }
                            }
                            if compact {
                                // The small form: title and artist beside the cover, cut off with … when long.
                                let tx = art.right() + 10.0;
                                let max_w = (mid.right() - tx).max(20.0);
                                let line = |text: &str, font: egui::FontId, color: Color32| {
                                    let mut job = egui::text::LayoutJob::simple_singleline(text.to_string(), font, color);
                                    job.wrap = egui::text::TextWrapping::truncate_at_width(max_w);
                                    ui.painter().layout_job(job)
                                };
                                let t = line(&title, theme::medium(12.5), pal.text);
                                let a = (!artist.is_empty()).then(|| line(&artist, egui::FontId::proportional(11.0), pal.muted));
                                let gap = 1.0;
                                let h = t.size().y + a.as_ref().map_or(0.0, |a| gap + a.size().y);
                                let top = art.center().y - h / 2.0;
                                let th = t.size().y;
                                ui.painter().galley(egui::pos2(tx, top), t, pal.text);
                                if let Some(a) = a {
                                    ui.painter().galley(egui::pos2(tx, top + th + gap), a, pal.muted);
                                }
                                return;
                            }
                            let tx = art.right() + 10.0;
                            let text_w = mid.right() - tx;
                            // Title (goes to the song), then "artist — album", each clickable.
                            let link = |ui: &mut egui::Ui, text: &str, font: egui::FontId, color: Color32, pos: egui::Pos2, max_w: f32, id: &str| -> (egui::Response, f32) {
                                let mut job = egui::text::LayoutJob::simple_singleline(text.to_string(), font, color);
                                job.wrap = egui::text::TextWrapping::truncate_at_width(max_w.max(20.0));
                                let g = ui.painter().layout_job(job);
                                let r = egui::Rect::from_min_size(pos, g.size());
                                let resp = ui.interact(r, egui::Id::unique(id), egui::Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand);
                                let width = g.size().x;
                                ui.painter().galley(pos, g, color);
                                if resp.hovered() {
                                    ui.painter().hline(r.x_range(), r.bottom(), egui::Stroke::new(1.0, color));
                                }
                                (resp, width)
                            };
                            let badge_w = if badge.is_empty() { 0.0 } else { 8.0 + 7.0 * badge.len() as f32 * 0.82 + 12.0 };
                            let (t_resp, t_w) = link(ui, &title, theme::medium(13.0), pal.text, egui::pos2(tx, mid.center().y - 18.0), text_w - 90.0 - badge_w, "pb-title");
                            if t_resp.clicked() {
                                go = Some(Action::Play(PathBuf::new()));
                            }
                            if !badge.is_empty() {
                                // The quality, as a small outlined pill beside the title. With other
                                // files of the song it opens a menu to switch between them.
                                let switchable = versions.len() > 1;
                                let g = ui.painter().layout_no_wrap(badge.clone(), egui::FontId::proportional(9.5), pal.muted);
                                // Centred on the title's line, whatever the two fonts measure.
                                let b = egui::Rect::from_center_size(egui::pos2(tx + t_w + 8.0 + (g.size().x + 10.0) / 2.0, t_resp.rect.center().y), g.size() + egui::vec2(10.0, 3.0));
                                let resp = ui.interact(b.expand(3.0), ui.scope_id().with("pb-badge"), if switchable { egui::Sense::click() } else { egui::Sense::hover() });
                                let hot = switchable && (resp.hovered() || egui::Popup::is_id_open(ui.ctx(), egui::Popup::default_response_id(&resp)));
                                let ink = if hot { pal.text } else { pal.muted };
                                if hot {
                                    ui.painter().rect_filled(b, 4.0, pal.hover);
                                }
                                ui.painter().rect_stroke(b, 4.0, egui::Stroke::new(1.0, pal.border), egui::StrokeKind::Inside);
                                ui.painter().galley(b.center() - g.size() / 2.0, g, ink);
                                if switchable {
                                    if resp.hovered() {
                                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                    }
                                    egui::Popup::menu(&resp)
                                        .align(egui::RectAlign::TOP_START)
                                        .align_alternatives(&[egui::RectAlign::BOTTOM_START])
                                        .gap(8.0)
                                        .frame(egui::Frame::menu(ui.style()).inner_margin(egui::Margin::symmetric(6, 6)).corner_radius(10.0))
                                        .show(|ui| {
                                            if let Some(i) = nowplaying::version_menu(ui, &versions, current, pal.text, pal.muted, pal.hover) {
                                                pick_version = Some(i);
                                                ui.close();
                                            }
                                        });
                                }
                            }
                            let mut x = tx;
                            let sub_y = mid.center().y - 1.0;
                            if !artist.is_empty() {
                                let (r, aw) = link(ui, &artist, egui::FontId::proportional(11.5), pal.muted, egui::pos2(x, sub_y), text_w * 0.5, "pb-artist");
                                if r.clicked() {
                                    go = Some(Action::Search(artist.clone()));
                                }
                                x += aw;
                            }
                            if !album.is_empty() {
                                if !artist.is_empty() {
                                    let g = ui.painter().layout_no_wrap(" — ".into(), egui::FontId::proportional(11.5), pal.faint);
                                    let gw = g.size().x;
                                    ui.painter().galley(egui::pos2(x, sub_y), g, pal.faint);
                                    x += gw;
                                }
                                let (r, _) = link(ui, &album, egui::FontId::proportional(11.5), pal.muted, egui::pos2(x, sub_y), mid.right() - x, "pb-album");
                                if r.clicked() {
                                    go = Some(Action::Search(album.clone()));
                                }
                            }
                            // Progress: click or drag anywhere on the line to jump.
                            let track = egui::Rect::from_min_size(egui::pos2(tx, mid.center().y + 15.0), egui::vec2(text_w, 2.0));
                            let hit = ui.interact(track.expand2(egui::vec2(0.0, 6.0)), egui::Id::unique("player-seek"), egui::Sense::click_and_drag());
                            let frac = if dur > 0.0 { (pos / dur).clamp(0.0, 1.0) as f32 } else { 0.0 };
                            let hot = hit.hovered() || hit.dragged();
                            let thick = if hot { 4.0 } else { 2.0 };
                            let bar = egui::Rect::from_min_size(egui::pos2(track.left(), track.center().y - thick / 2.0), egui::vec2(track.width(), thick));
                            ui.painter().rect_filled(bar, thick / 2.0, pal.hair);
                            ui.painter().rect_filled(egui::Rect::from_min_size(bar.min, egui::vec2(bar.width() * frac, thick)), thick / 2.0, if hot { pal.text } else { pal.muted });
                            if let Some(p) = hit.interact_pointer_pos().filter(|_| hit.clicked() || hit.dragged()) {
                                seek_to = Some((((p.x - track.left()) / track.width()).clamp(0.0, 1.0) as f64) * dur);
                            }
                            if dur > 0.0 {
                                ui.painter().text(
                                    egui::pos2(mid.right(), mid.center().y - 10.0),
                                    egui::Align2::RIGHT_CENTER,
                                    format!("{} / {}", fmt_duration(pos as f32), fmt_duration(dur as f32)),
                                    egui::FontId::proportional(11.0),
                                    pal.faint,
                                );
                            }
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let vol = player_icon(ui, pal, PIcon::Volume, false);
                                // Scroll over the speaker to change volume; click for a slim bar.
                                let scroll = ui.input(|i| i.smooth_scroll_delta.y);
                                if vol.hovered() && scroll != 0.0 {
                                    volume = (volume + scroll / 400.0).clamp(0.0, 1.0);
                                }
                                volume_hover(ui, pal, &vol, &mut volume);
                                if player_icon(ui, pal, PIcon::Lyrics, self.show_lyrics).clicked() {
                                    clicked = Some(PIcon::Lyrics);
                                }
                            });
                        });
                    });
            });
        if drag != egui::Vec2::ZERO {
            self.player.offset += drag;
        }
        if toggle_compact {
            self.player.compact = !self.player.compact;
        }
        if let Some(v) = pick_version.and_then(|i| versions.get(i)) {
            self.switch_version(v.path.clone());
        }
        if (volume - self.player.volume).abs() > f32::EPSILON {
            self.player.volume = volume;
            if let Some(e) = self.player.engine.as_mut() {
                e.set_volume(volume);
            }
        }
        if let (Some(t), Some(e)) = (seek_to, self.player.engine.as_mut()) {
            e.seek(t);
        }
        match go {
            // The title: show the song in the list.
            Some(Action::Play(_)) => {
                let tab = &self.tabs[self.active];
                if let Some(uid) = tab.rows.iter().find(|r| r.path == path).map(|r| r.uid) {
                    self.selected = Some(uid);
                    self.scroll_to_selected = true;
                } else {
                    self.tabs[self.active].search = title;
                }
                self.show_lyrics = false;
            }
            Some(a) => self.apply(a),
            None => {}
        }
        match clicked {
            Some(PIcon::Play) | Some(PIcon::Pause) => self.toggle_play(),
            Some(PIcon::Prev) => {
                // Back to the start first, like every player; again to go to the previous track.
                if pos > 3.0 {
                    if let Some(e) = self.player.engine.as_mut() {
                        e.seek(0.0);
                    }
                } else if let Some(p) = self.next_track(false) {
                    self.play(p);
                }
            }
            Some(PIcon::Next) => {
                if let Some(p) = self.next_track(true) {
                    self.play(p);
                }
            }
            Some(PIcon::Lyrics) => self.show_lyrics = !self.show_lyrics,
            Some(PIcon::Shuffle) => self.player.shuffle = !self.player.shuffle,
            Some(PIcon::Repeat) => self.player.repeat = !self.player.repeat,
            _ => {}
        }
    }

    /// The full-window Now Playing view (cover, controls, lyrics, ambient colours).
    /// `t` is how far it has slid in (1 = covering the window, drawn as the window's content).
    fn now_playing(&mut self, ui: &mut egui::Ui, t: f32) {
        let ctx = ui.ctx().clone();
        if t >= 1.0 {
            // While it slides, the list underneath keeps doing this.
            self.tick_player(&ctx);
            self.poll_mb();
        }
        let Some(path) = self.player.track.clone() else { return };
        // Lyrics and cover for the playing song, looked up once per song.
        if self.lyrics.as_ref().map(|(p, _)| p) != Some(&path) {
            self.lyrics = Some((path.clone(), lyrics::Lyrics::find_for(&path)));
        }
        if self.np_cover.as_ref().map(|(p, _)| p) != Some(&path) && self.np_cover_rx.is_none() {
            let (tx, rx) = mpsc::channel();
            let (p, c) = (path.clone(), ctx.clone());
            std::thread::spawn(move || {
                let _ = tx.send((p.clone(), art::still(&p)));
                c.request_repaint();
            });
            self.np_cover_rx = Some(rx);
        }
        if let Some(rx) = &self.np_cover_rx {
            if let Ok((p, img)) = rx.try_recv() {
                self.np_cover_rx = None;
                let tex = img.map(|img| {
                    self.np_state.set_palette(nowplaying::palette(&img));
                    ctx.load_texture("np-cover", img, egui::TextureOptions::LINEAR)
                });
                self.np_cover = Some((p, tex));
            }
        }
        let row = self.tabs.iter().flat_map(|t| t.rows.iter()).find(|r| r.path == path).cloned();
        let (title, artist, album, duration, tier) = match row.as_ref().map(|r| &r.state) {
            Some(State::Done(a)) => (a.title.clone(), a.artist.clone(), a.album.clone(), a.duration as f64, a.tier.clone()),
            _ => (path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(), String::new(), String::new(), 0.0, String::new()),
        };
        let (pos, dur, playing) = match &self.player.engine {
            Some(e) => (e.position(), e.duration().unwrap_or(duration), e.is_playing()),
            None => (0.0, duration, false),
        };
        let pal = theme::pal(ctx.theme() == egui::Theme::Dark);
        let versions = self.track_versions();
        let current = versions.iter().position(|v| v.path == path).unwrap_or(0);
        // A lossy file still gets a badge (its codec) when there are better versions to switch to.
        let badge = match quality_badge(&tier) {
            "" if versions.len() > 1 => versions[current].label.as_str(),
            b => b,
        };
        let cover = self.np_cover.as_ref().filter(|(p, _)| *p == path).and_then(|(_, t)| t.clone());
        let lyrics = self.lyrics.as_ref().and_then(|(_, l)| l.as_ref());
        let track = nowplaying::Track {
            title: &title,
            artist: &artist,
            album: &album,
            cover: cover.as_ref(),
            badge,
            versions: &versions,
            current,
            position: pos,
            duration: dur,
            playing,
            shuffle: self.player.shuffle,
            repeat: self.player.repeat,
            volume: self.player.volume,
            lyrics,
        };
        let opts = nowplaying::Options { ambient: self.settings.np_ambient, chill_after: self.settings.chill_after, text: pal.text, muted: pal.muted, background: pal.doc };
        let mut actions = Vec::new();
        if t >= 1.0 {
            egui::CentralPanel::default().frame(egui::Frame::new().fill(pal.doc)).show(ui, |ui| {
                actions = nowplaying::show(ui, &mut self.np_state, &track, &opts);
            });
        } else {
            // Slides up from the bottom, easing out (and back down, easing in).
            let screen = ctx.content_rect();
            let ease = 1.0 - (1.0 - t).powi(3);
            let id = egui::Id::unique("np-overlay");
            ctx.set_transform_layer(egui::LayerId::new(egui::Order::Foreground, id), egui::emath::TSTransform::from_translation(egui::vec2(0.0, (1.0 - ease) * screen.height())));
            egui::Area::new(id).order(egui::Order::Foreground).fixed_pos(screen.min).constrain(false).fade_in(false).show(&ctx, |ui| {
                // Takes the pointer so nothing underneath reacts through it.
                let (r, _) = ui.allocate_exact_size(screen.size(), egui::Sense::click_and_drag());
                ui.painter().rect_filled(r, 0.0, pal.doc);
                let mut inner = ui.new_child(egui::UiBuilder::new().max_rect(r));
                actions = nowplaying::show(&mut inner, &mut self.np_state, &track, &opts);
            });
        }
        for a in actions {
            match a {
                nowplaying::Action::Close => self.show_lyrics = false,
                nowplaying::Action::PlayPause => self.toggle_play(),
                nowplaying::Action::Prev => {
                    if pos > 3.0 {
                        if let Some(e) = self.player.engine.as_mut() {
                            e.seek(0.0);
                        }
                    } else if let Some(p) = self.next_track(false) {
                        self.play(p);
                    }
                }
                nowplaying::Action::Next => {
                    if let Some(p) = self.next_track(true) {
                        self.play(p);
                    }
                }
                nowplaying::Action::Shuffle => self.player.shuffle = !self.player.shuffle,
                nowplaying::Action::Repeat => self.player.repeat = !self.player.repeat,
                nowplaying::Action::Seek(t) => {
                    if let Some(e) = self.player.engine.as_mut() {
                        e.seek(t);
                    }
                }
                nowplaying::Action::Volume(v) => {
                    self.player.volume = v;
                    if let Some(e) = self.player.engine.as_mut() {
                        e.set_volume(v);
                    }
                }
                nowplaying::Action::Version(i) => {
                    if let Some(v) = versions.get(i) {
                        self.switch_version(v.path.clone());
                    }
                }
                nowplaying::Action::GoToArtist => self.apply(Action::Search(artist.clone())),
                nowplaying::Action::GoToAlbum => self.apply(Action::Search(album.clone())),
                nowplaying::Action::GoToTrack => {
                    if let Some(uid) = self.tabs[self.active].rows.iter().find(|r| r.path == path).map(|r| r.uid) {
                        self.selected = Some(uid);
                        self.scroll_to_selected = true;
                    }
                    self.show_lyrics = false;
                }
            }
        }
    }

    /// The sidebar: everything, folders, playlists and smart lists. It replaces tabs.
    fn sidebar(&mut self, ui: &mut egui::Ui, pal: &theme::Pal) {
        let fullscreen = ui.ctx().input(|i| i.viewport().fullscreen.unwrap_or(false));
        // Room for the window buttons on macOS, which sit at the sidebar's top.
        // Lists start below the title bar (where the window buttons are), plus the same air again as the gap between buttons.
        let top = if cfg!(target_os = "macos") && !fullscreen && self.lights.titlebar > 0.0 { (self.lights.titlebar + 2.0 * self.lights.gap) as f32 + 6.0 } else { 12.0 };
        let mut select: Option<usize> = None;
        let mut delete: Option<usize> = None;
        let mut rescan: Option<usize> = None;
        let mut export: Option<usize> = None;
        let mut dropped: Option<(usize, Vec<PathBuf>)> = None;
        let (mut new_playlist, mut new_smart, mut add_folder, open_settings) = (false, false, false, false);
        let active = self.active;
        let hover_mode = self.settings.sidebar_hover;
        let shown = [self.settings.side_library, self.settings.side_folders, self.settings.side_playlists, self.settings.side_smart];
        let counts = self.settings.side_counts;
        let root = ui.max_rect();
        let ctx = ui.ctx().clone();
        let was_open = self.side_open;
        let since_switch = self.switched_at.elapsed().as_secs_f32();
        let renaming = self.tabs.iter().any(|t| t.rename.is_some());
        let mut body = |ui: &mut egui::Ui| {
                // The top band is title bar.
                let band = egui::Rect::from_min_size(ui.max_rect().min - egui::vec2(10.0, 0.0), egui::vec2(214.0, top));
                let strip = ui.interact(band, egui::Id::unique("sidebar-drag"), egui::Sense::click_and_drag());
                if strip.drag_started() {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
                }
                if strip.double_clicked() {
                    let max = ui.ctx().input(|i| i.viewport().maximized.unwrap_or(false));
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Maximized(!max));
                }
                if hover_mode {
                    ui.add_space(14.0);
                } else {
                    ui.add_space(top);
                }
                let list_h = if hover_mode { (root.height() * 0.75 - 110.0).max(160.0) } else { ui.available_height() - 34.0 };
                egui::ScrollArea::vertical().id_salt("sidebar-lists").max_height(list_h).auto_shrink([false, hover_mode]).show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    let groups: [(Option<&str>, fn(&Kind) -> bool, &str); 4] = [
                        (None, |k| *k == Kind::Library, ""),
                        (Some("Folders"), |k| matches!(k, Kind::Folder(_)), "Add a folder"),
                        (Some("Playlists"), |k| *k == Kind::Playlist, "New playlist"),
                        (Some("Smart lists"), |k| *k == Kind::Smart, "New smart list from the current filters"),
                    ];
                    // The highlight behind the open list is drawn here and glides between lists.
                    let pill = ui.painter().add(egui::Shape::Noop);
                    let mut active_rect: Option<egui::Rect> = None;
                    for (gi, (title, belongs, plus_tip)) in groups.into_iter().enumerate() {
                        if !shown[gi] {
                            continue;
                        }
                        if let Some(title) = title {
                            if side_section(ui, pal, tr(title), tr(plus_tip)) {
                                match gi {
                                    1 => add_folder = true,
                                    2 => new_playlist = true,
                                    _ => new_smart = true,
                                }
                            }
                        }
                        let members: Vec<usize> = (0..self.tabs.len()).filter(|i| belongs(&self.tabs[*i].kind)).collect();
                        if members.is_empty() && gi > 0 {
                            ui.horizontal(|ui| {
                                ui.add_space(8.0);
                                ui.label(RichText::new(tr(match gi {
                                    1 => "Drop a folder here",
                                    2 => "Drag tracks here",
                                    _ => "Saved filters",
                                })).size(12.0).color(pal.faint));
                            });
                            ui.add_space(4.0);
                        }
                        for i in members {
                            let tab = &mut self.tabs[i];
                            let takes_drops = tab.kind == Kind::Playlist;
                            let resp = side_item(ui, pal, tab, i == active, takes_drops, counts);
                            if i == active {
                                active_rect = Some(resp.rect);
                            }
                            if resp.clicked() {
                                select = Some(i);
                            }
                            if takes_drops {
                                if let Some(p) = resp.dnd_release_payload::<RowDrag>() {
                                    dropped = Some((i, p.0.clone()));
                                }
                            }
                            if resp.double_clicked() && tab.kind != Kind::Library {
                                tab.rename = Some((tab.name.clone(), false));
                            }
                            let kind = tab.kind.clone();
                            resp.context_menu(|ui| {
                                if kind != Kind::Library && ui.button(tr("Rename")).clicked() {
                                    self.tabs[i].rename = Some((self.tabs[i].name.clone(), false));
                                    ui.close();
                                }
                                if kind != Kind::Library {
                                    ui.menu_button(tr("Colour"), |ui| self.color_menu(ui, i));
                                }
                                match &kind {
                                    Kind::Playlist => {
                                        if ui.button(tr("Export as playlist file…")).clicked() {
                                            export = Some(i);
                                            ui.close();
                                        }
                                    }
                                    Kind::Folder(root) => {
                                        if ui.button(tr("Rescan")).clicked() {
                                            rescan = Some(i);
                                            ui.close();
                                        }
                                        if ui.button(tr(REVEAL_LABEL)).clicked() {
                                            open_path(root);
                                            ui.close();
                                        }
                                    }
                                    _ => {}
                                }
                                if kind != Kind::Library {
                                    ui.separator();
                                    let label = match kind {
                                        Kind::Folder(_) => tr("Remove folder from Otodori"),
                                        Kind::Smart => tr("Delete smart list"),
                                        _ => tr("Delete playlist"),
                                    };
                                    if ui.button(label).clicked() {
                                        delete = Some(i);
                                        ui.close();
                                    }
                                }
                            });
                        }
                    }
                    if let Some(r) = active_rect {
                        // The highlight fades in on the list just opened.
                        let a = (since_switch / 0.16).min(1.0);
                        if a < 1.0 {
                            ui.ctx().request_repaint();
                        }
                        ui.painter().set(pill, egui::Shape::rect_filled(r, 6.0, pal.selected.gamma_multiply(1.0 - (1.0 - a).powi(2))));
                    }
                });
                // Bottom row: settings.
                let mark = self.mark.clone();
                let bottom_row = |ui: &mut egui::Ui| {
                    ui.allocate_ui_with_layout(egui::vec2(ui.available_width(), 26.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.add_space(8.0);
                        if let Some(m) = &mark {
                            ui.add(egui::Image::new((m.id(), egui::vec2(14.0, 14.0))).tint(pal.muted));
                        }
                        ui.label(RichText::new(APP_NAME).size(12.5).color(pal.muted));
                    });
                };
                if hover_mode {
                    ui.add_space(8.0);
                    bottom_row(ui);
                } else {
                    ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| bottom_row(ui));
                }
        };
        const W: f32 = 214.0;
        if !hover_mode {
            egui::Panel::left("sidebar")
                .show_separator_line(false)
                .resizable(false)
                .exact_size(W)
                .frame(egui::Frame::new().fill(pal.chrome).inner_margin(egui::Margin { left: 10, right: 10, top: 0, bottom: 6 }))
                .show(ui, |ui| body(ui));
            self.side_open = false;
            self.want_lights_hidden = false;
        } else {
            // Hover mode: the sidebar slides in over the list when the pointer reaches the left edge,
            // and slides away once it leaves (not while a menu or a rename is open).
            let t = ctx.animate_bool_with_time(egui::Id::unique("side-overlay"), was_open, 0.16);
            let ease = 1.0 - (1.0 - t).powi(3);
            const INSET: f32 = 8.0;
            let x = root.left() - W + (W + INSET) * ease;
            let pointer = ctx.pointer_hover_pos();
            // A card sized to its lists, centred on the window's height (its size from the last frame).
            let area_id = egui::Id::unique("sidebar-overlay");
            let last = ctx.memory(|m| m.area_rect(area_id));
            let h = last.map_or(root.height() * 0.6, |r| r.height());
            let y = (root.center().y - h / 2.0).max(root.top() + INSET);
            let edge = pointer.is_some_and(|p| p.x <= root.left() + 6.0);
            let inside = pointer.is_some_and(|p| t > 0.0 && last.is_some_and(|r| r.expand(14.0).contains(p)));
            let busy = egui::Popup::is_any_open(&ctx) || renaming;
            if t > 0.0 {
                egui::Area::new(area_id)
                    .order(egui::Order::Foreground)
                    .fixed_pos(egui::pos2(x, y))
                    .show(&ctx, |ui| {
                        // No box: the lists float over the music on a soft wash that fades out to the right.
                        ui.multiply_opacity(ease);
                        let wash_h = last.map_or(h, |r| r.height());
                        let wash = egui::Rect::from_min_size(egui::pos2(root.left(), y - 40.0), egui::vec2(W + 140.0, wash_h + 80.0));
                        side_wash(ui.painter(), wash, pal.doc);
                        egui::Frame::new()
                            .inner_margin(egui::Margin { left: 10, right: 10, top: 0, bottom: 6 })
                            .show(ui, |ui| {
                                ui.set_width(W - 20.0);
                                body(ui)
                            });
                    });
            }
            let pinned_for_test = std::env::var_os("OTODORI_SIDE_OPEN").is_some();
            let open = edge || pinned_for_test || (was_open && (inside || busy));
            if open != self.side_open {
                self.side_open = open;
                ctx.request_repaint();
            }
            self.want_lights_hidden = false;
        }

        if let Some(i) = select {
            if self.active != i {
                self.active = i;
                self.selected = None;
            }
        }
        if let Some((i, paths)) = dropped {
            self.add_to(i, &paths);
            *self.notice.lock().unwrap_or_else(|e| e.into_inner()) = Some((tr("Added to playlist"), Instant::now()));
        }
        if new_playlist {
            let ctx = self.ctx.clone();
            self.command(Cmd::NewTab, &ctx);
        }
        if new_smart {
            // Starts from whatever filters are on now; change them any time while it's open.
            let rules = self.tabs[self.active].rules();
            let base = tr("New smart list");
            let name = (1..)
                .map(|n| if n == 1 { base.to_string() } else { format!("{base} {n}") })
                .find(|n| !self.tabs.iter().any(|t| &t.name == n))
                .unwrap_or_default();
            let i = self.new_tab(name.clone());
            self.tabs[i].kind = Kind::Smart;
            self.tabs[i].set_rules(rules);
            self.tabs[i].rename = Some((name, false));
            self.active = i;
            self.selected = None;
        }
        if add_folder {
            if let Some(dirs) = rfd::FileDialog::new().set_title(tr("Add a folder")).pick_folders() {
                self.handle_drop(dirs);
            }
        }
        if let Some(i) = rescan {
            if let Kind::Folder(root) = self.tabs[i].kind.clone() {
                let t = &mut self.tabs[i];
                t.rows.retain(|r| r.path.exists());
                t.paths = t.rows.iter().map(|r| r.path.clone()).collect();
                self.add_to(i, &[root]);
            }
        }
        if let Some(i) = export {
            self.export_playlist(i);
        }
        if let Some(i) = delete {
            self.close_tab(i);
            self.selected = None;
        }
        if open_settings {
            self.show_settings = true;
            self.settings_shown = false;
        }
    }

    /// Saves a playlist as an .m3u8 file other apps (and DJ software) can open.
    fn export_playlist(&self, i: usize) {
        let t = &self.tabs[i];
        let Some(dest) = rfd::FileDialog::new().set_title(tr("Export as playlist file…")).set_file_name(format!("{}.m3u8", t.name)).add_filter("M3U", &["m3u8", "m3u"]).save_file() else {
            return;
        };
        let mut out = String::from("#EXTM3U\n");
        for r in &t.rows {
            let (secs, label) = match &r.state {
                State::Done(a) if !a.artist.is_empty() => (a.duration.round() as i64, format!("{} - {}", a.artist, a.title)),
                State::Done(a) => (a.duration.round() as i64, a.title.clone()),
                _ => (-1, r.name.clone()),
            };
            out.push_str(&format!("#EXTINF:{secs},{label}\n{}\n", r.path.display()));
        }
        let ok = std::fs::write(&dest, out).is_ok();
        *self.notice.lock().unwrap_or_else(|e| e.into_inner()) = Some((if ok { tr("Playlist exported") } else { tr("Couldn't save the playlist file") }, Instant::now()));
    }

    fn settings_window(&mut self, ctx: &egui::Context) {
        if !self.show_settings {
            return;
        }
        const SIZE: [f32; 2] = [780.0, 520.0];
        if !self.settings_shown || self.settings_pos.is_none() {
            // Open centred on the main window, wherever it is.
            self.settings_pos = ctx.input(|i| i.viewport().outer_rect).map(|r| r.center() - egui::vec2(SIZE[0], SIZE[1]) / 2.0);
        }
        let mut builder = egui::ViewportBuilder::default()
            .with_title(tr("Settings"))
            .with_inner_size(SIZE)
            .with_resizable(false)
            .with_minimize_button(false)
            .with_maximize_button(false);
        if let Some(p) = self.settings_pos {
            builder = builder.with_position(p);
        }
        // One surface on macOS: the sidebar runs up behind the window buttons.
        #[cfg(target_os = "macos")]
        {
            builder = builder.with_fullsize_content_view(true).with_titlebar_shown(false).with_title_shown(false);
        }
        if let Ok(icon) = eframe::icon_data::from_png_bytes(ICON_PNG) {
            builder = builder.with_icon(Arc::new(icon));
        }
        let mut open = true;
        let vid = egui::ViewportId::from_hash_of("otodori-settings");
        if !self.settings_shown {
            ctx.send_viewport_cmd_to(vid, egui::ViewportCommand::Focus);
            self.settings_shown = true;
        }
        let title = tr("Settings");
        ctx.show_viewport_immediate(vid, builder, |ui, _class| {
            #[cfg(target_os = "macos")]
            keep_only_close_button(title);
            if ui.input(|i| i.viewport().close_requested() || i.key_pressed(egui::Key::Escape)) {
                open = false;
            }
            // The top band moves the window, as a title bar would.
            let band = egui::Rect::from_min_size(ui.max_rect().min, egui::vec2(ui.max_rect().width(), 38.0));
            let drag = ui.interact(band, egui::Id::unique("settings-drag"), egui::Sense::drag());
            if drag.drag_started() {
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
            }
            self.settings_contents(ui);
        });
        if !open {
            self.show_settings = false;
            self.settings_shown = false;
        }
    }

    fn settings_contents(&mut self, ui: &mut egui::Ui) {
        let pal = theme::pal(ui.visuals().dark_mode);
        let mut check_now = false;
        let mut install_now: Option<update::Release> = None;
        let mut restart_now = false;
        let mut clear_cache = false;
        let mut reset_columns = false;
        const SECTIONS: [&str; 8] = ["General", "Appearance", "Sidebar", "Analysis", "Library", "Updates", "Plugins", "About"];
        let top = if cfg!(target_os = "macos") { 44 } else { 18 };
        let mut copy_diag = false;
        let mut report = false;

        egui::Panel::left("settings-nav")
            .show_separator_line(false)
            .frame(egui::Frame::new().fill(pal.doc).inner_margin(egui::Margin { left: 14, right: 6, top, bottom: 12 }))
            .exact_size(190.0)
            .resizable(false)
            .show(ui, |ui| {
                // The name row always takes the same room, so the list never moves; on About,
                // where the page shows the logo itself, it's left empty (never two logos at once).
                let (row, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 22.0), egui::Sense::hover());
                if self.settings_section != 7 {
                    let x = row.left() + 6.0;
                    if let Some(mark) = &self.mark {
                        egui::Image::new((mark.id(), egui::vec2(18.0, 18.0)))
                            .tint(pal.text)
                            .paint_at(ui, egui::Rect::from_center_size(egui::pos2(x + 9.0, row.center().y), egui::vec2(18.0, 18.0)));
                    }
                    ui.painter().text(egui::pos2(x + 26.0, row.center().y), egui::Align2::LEFT_CENTER, APP_NAME, theme::medium(14.0), pal.text);
                }
                // The section list sits in the middle of the column's height.
                let list_h = SECTIONS.len() as f32 * 32.0;
                ui.add_space(((ui.available_height() - list_h) / 2.0 - 24.0).max(14.0));
                for (i, s) in SECTIONS.iter().enumerate() {
                    let selected = self.settings_section == i;
                    let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 30.0), egui::Sense::click());
                    if selected {
                        ui.painter().rect_filled(rect, 7.0, pal.raised);
                        ui.painter().rect_stroke(rect, 7.0, egui::Stroke::new(1.0, pal.border), egui::StrokeKind::Inside);
                    } else if resp.hovered() {
                        ui.painter().rect_filled(rect, 7.0, pal.hover);
                    }
                    ui.painter().text(
                        egui::pos2(rect.left() + 12.0, rect.center().y),
                        egui::Align2::LEFT_CENTER,
                        tr(s),
                        egui::FontId::proportional(13.0),
                        if selected { pal.text } else { pal.muted },
                    );
                    if resp.clicked() {
                        self.settings_section = i;
                    }
                    ui.add_space(2.0);
                }
            });

        let update_state = self.update.lock().map(|s| s.clone()).unwrap_or(UpdState::Idle);
        let cache_n = self.cache.map.len();
        let lib_n = self.library.map.len();
        let section = self.settings_section.min(SECTIONS.len() - 1);
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(pal.doc).inner_margin(egui::Margin { left: 28, right: 28, top: top + 2, bottom: 20 }))
            .show(ui, |ui| {
                let content_w = ui.available_width().min(560.0);
                egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                    // A cap, never wider than the space there is.
                    ui.set_max_width(content_w);
                    if section == 7 {
                        // About: the mark and name, the version, and what to do when something's wrong.
                        ui.add_space(24.0);
                        ui.vertical_centered(|ui| {
                            if let Some(mark) = &self.mark {
                                ui.add(egui::Image::new((mark.id(), egui::vec2(56.0, 56.0))).tint(pal.text));
                            }
                            ui.add_space(14.0);
                            ui.label(RichText::new(APP_NAME).font(theme::medium(20.0)).color(pal.text));
                            ui.add_space(4.0);
                            let build = if OFFICIAL_BUILD { tr("Official release") } else { tr("Community release") };
                            ui.label(RichText::new(format!("{} · {build}", short_version())).size(12.0).color(pal.muted));
                        });
                        ui.add_space(28.0);
                        card(ui, &pal, |ui| {
                            setting_row(ui, &pal, tr("Report a problem"), tr("Send what went wrong, with anonymous system details"), |ui| {
                                if ui.button(tr("Report")).clicked() {
                                    report = true;
                                }
                            });
                            rule(ui, &pal);
                            setting_row(ui, &pal, tr("Diagnostics"), tr("Version and system details, without file names"), |ui| {
                                if ui.button(tr("Copy")).clicked() {
                                    copy_diag = true;
                                }
                            });
                        });
                        return;
                    }
                    ui.label(RichText::new(tr(SECTIONS[section])).font(theme::medium(17.0)).color(pal.text));
                    ui.add_space(14.0);
                    let s = &mut self.settings;
                    card(ui, &pal, |ui| match section {
                        0 => {
                            setting_row(ui, &pal, tr("Language"), tr("Interface language"), |ui| {
                                let current = s.language.map_or(tr("System"), |l| l.native_name());
                                egui::ComboBox::from_id_salt("language").selected_text(current).width(140.0).show_ui(ui, |ui| {
                                    ui.selectable_value(&mut s.language, None, tr("System"));
                                    for l in Lang::ALL {
                                        ui.selectable_value(&mut s.language, Some(l), l.native_name());
                                    }
                                });
                            });
                            rule(ui, &pal);
                            setting_row(ui, &pal, tr("Restore tabs on launch"), tr("Open the tabs you had last time"), |ui| {
                                switch(ui, &pal, &mut s.restore_session);
                            });
                        }
                        1 => {
                            setting_row(ui, &pal, tr("Theme"), tr("Follow the system, or always light or dark"), |ui| {
                                segmented(ui, &pal, &mut s.theme, &[(ThemeChoice::System, tr("System")), (ThemeChoice::Dark, tr("Dark")), (ThemeChoice::Light, tr("Light"))]);
                            });
                            rule(ui, &pal);
                            setting_row(ui, &pal, tr("Motion artwork"), tr("Play animated covers from Apple Music downloads. Needs ffmpeg."), |ui| {
                                switch(ui, &pal, &mut s.motion_art);
                            });
                            rule(ui, &pal);
                            setting_row(ui, &pal, tr("Now Playing colours"), tr("Take the background from the cover, or keep the app's colours"), |ui| {
                                segmented(ui, &pal, &mut s.np_ambient, &[(true, tr("From cover")), (false, tr("App"))]);
                            });
                            rule(ui, &pal);
                            setting_row(ui, &pal, tr("Row stripes"), tr("Shade every other row in the track list, or keep all rows the same"), |ui| {
                                segmented(ui, &pal, &mut s.striped_rows, &[(true, tr("Striped")), (false, tr("Plain"))]);
                            });
                            rule(ui, &pal);
                            setting_row(ui, &pal, tr("Chill mode"), tr("When you leave it playing, only the lyrics stay on screen"), |ui| {
                                let mut secs = s.chill_after as u32;
                                egui::ComboBox::from_id_salt("chill-after")
                                    .selected_text(match secs { 0 => tr("Off").to_string(), n => trf("After {n} s", &[("n", &n.to_string())]) })
                                    .show_ui(ui, |ui| {
                                        for n in [0u32, 15, 30, 45, 60, 120] {
                                            let label = if n == 0 { tr("Off").to_string() } else { trf("After {n} s", &[("n", &n.to_string())]) };
                                            ui.selectable_value(&mut secs, n, label);
                                        }
                                    });
                                s.chill_after = secs as f32;
                            });
                            rule(ui, &pal);
                            setting_row(ui, &pal, tr("Accent"), tr("Colour for active filters and highlights"), |ui| {
                                const ACCENTS: [[u8; 3]; 6] = [[0x6f, 0xb0, 0x8e], [0x7a, 0xa6, 0xd0], [0xd9, 0xa4, 0x6c], [0xd0, 0x7a, 0x7a], [0xaa, 0x92, 0xd6], [0xd6, 0x8a, 0xb8]];
                                for c in ACCENTS.iter().rev() {
                                    let (r, resp) = ui.allocate_exact_size(egui::vec2(20.0, 20.0), egui::Sense::click());
                                    ui.painter().circle_filled(r.center(), 7.0, Color32::from_rgb(c[0], c[1], c[2]));
                                    if s.accent == Some(*c) {
                                        ui.painter().circle_stroke(r.center(), 9.5, egui::Stroke::new(1.2, pal.text));
                                    }
                                    if resp.clicked() {
                                        s.accent = Some(*c);
                                    }
                                }
                                let (r, resp) = ui.allocate_exact_size(egui::vec2(20.0, 20.0), egui::Sense::click());
                                ui.painter().circle_stroke(r.center(), 6.5, egui::Stroke::new(1.2, pal.faint));
                                ui.painter().line_segment([r.center() + egui::vec2(-4.5, 4.5), r.center() + egui::vec2(4.5, -4.5)], egui::Stroke::new(1.2, pal.faint));
                                if s.accent.is_none() {
                                    ui.painter().circle_stroke(r.center(), 9.5, egui::Stroke::new(1.2, pal.text));
                                }
                                if resp.on_hover_text(tr("None")).clicked() {
                                    s.accent = None;
                                }
                            });
                            rule(ui, &pal);
                            setting_row(ui, &pal, tr("Zoom"), tr("Size of everything in the window"), |ui| {
                                let mut z = (s.zoom * 100.0).round() as i32;
                                let before = z;
                                segmented(ui, &pal, &mut z, &[(90, "90%"), (100, "100%"), (110, "110%"), (125, "125%"), (150, "150%")]);
                                if z != before {
                                    s.zoom = z as f32 / 100.0;
                                }
                            });
                        }
                        2 => {
                            setting_row(ui, &pal, tr("Sidebar"), tr("Keep it open, or slide it in when the pointer reaches the window's left edge"), |ui| {
                                segmented(ui, &pal, &mut s.sidebar_hover, &[(false, tr("Always shown")), (true, tr("Show on hover"))]);
                            });
                            rule(ui, &pal);
                            setting_row(ui, &pal, tr("All tracks"), tr("Every track from your folders and playlists"), |ui| {
                                switch(ui, &pal, &mut s.side_library);
                            });
                            rule(ui, &pal);
                            setting_row(ui, &pal, tr("Folders"), tr("Music folders you added"), |ui| {
                                switch(ui, &pal, &mut s.side_folders);
                            });
                            rule(ui, &pal);
                            setting_row(ui, &pal, tr("Playlists"), tr("Lists you put tracks in"), |ui| {
                                switch(ui, &pal, &mut s.side_playlists);
                            });
                            rule(ui, &pal);
                            setting_row(ui, &pal, tr("Smart lists"), tr("Lists that follow saved filters"), |ui| {
                                switch(ui, &pal, &mut s.side_smart);
                            });
                            rule(ui, &pal);
                            setting_row(ui, &pal, tr("Track counts"), tr("The number beside each list"), |ui| {
                                switch(ui, &pal, &mut s.side_counts);
                            });
                        }
                        3 => {
                            setting_row(ui, &pal, tr("Key names"), tr("How keys are spelled"), |ui| {
                                segmented(ui, &pal, &mut s.spelling, &[(Spelling::Mixed, tr("Standard")), (Spelling::Sharps, tr("Sharps")), (Spelling::Flats, tr("Flats"))]);
                            });
                            rule(ui, &pal);
                            setting_row(ui, &pal, tr("Key wheel"), tr("Notation for harmonic mixing"), |ui| {
                                segmented(ui, &pal, &mut s.wheel, &[(WheelNotation::Camelot, "Camelot"), (WheelNotation::OpenKey, "Open Key")]);
                            });
                            rule(ui, &pal);
                            setting_row(ui, &pal, tr("BPM range"), tr("Doubles or halves detected tempos to fit this range"), |ui| {
                                let current = TEMPO_FLOORS.iter().find(|f| f.0 == s.tempo_floor).map_or(tr("Custom"), |f| if f.0 == 0.0 { tr("Auto") } else { f.1 });
                                egui::ComboBox::from_id_salt("tempo-range").selected_text(current).width(120.0).show_ui(ui, |ui| {
                                    for (v, label) in TEMPO_FLOORS {
                                        ui.selectable_value(&mut s.tempo_floor, v, if v == 0.0 { tr("Auto") } else { label });
                                    }
                                });
                            });
                            rule(ui, &pal);
                            setting_row(ui, &pal, tr("Advanced analysis"), tr("Loudness, true peak, lossless check and confidence. Runs after the basic result."), |ui| {
                                switch(ui, &pal, &mut s.advanced);
                            });
                            rule(ui, &pal);
                            setting_row(ui, &pal, tr("Analysis threads"), tr("Tracks analysed at once. Takes effect after restart."), |ui| {
                                ui.add(egui::DragValue::new(&mut s.threads).range(0..=32).custom_formatter(|v, _| {
                                    if v == 0.0 { tr("Auto").to_string() } else { format!("{v:.0}") }
                                }));
                            });
                        }
                        4 => {
                            setting_row(ui, &pal, tr("Group versions of a song"), tr("Atmos, lossless and MP3 files of one song show as one row; every version is in the details"), |ui| {
                                switch(ui, &pal, &mut s.group_versions);
                            });
                            rule(ui, &pal);
                            setting_row(ui, &pal, tr("Look inside subfolders"), tr("When you add a folder"), |ui| {
                                switch(ui, &pal, &mut s.import_subfolders);
                            });
                            rule(ui, &pal);
                            setting_row(ui, &pal, tr("Skip videos without sound"), tr("Like Apple Music's animated artwork"), |ui| {
                                switch(ui, &pal, &mut s.skip_silent_video);
                            });
                            rule(ui, &pal);
                            setting_row(ui, &pal, tr("Skip music videos"), tr("Video files that also have sound"), |ui| {
                                switch(ui, &pal, &mut s.skip_music_video);
                            });
                            rule(ui, &pal);
                            setting_row(ui, &pal, tr("Cache"), &trf("{n} tracks", &[("n", &group_thousands(cache_n))]), |ui| {
                                if ui.button(tr("Clear")).clicked() {
                                    clear_cache = true;
                                }
                            });
                            rule(ui, &pal);
                            setting_row(ui, &pal, tr("Ratings & tags"), tr("Kept by Otodori, never written into your files"), |ui| {
                                ui.label(RichText::new(trf("{n} tracks", &[("n", &group_thousands(lib_n))])).color(pal.muted));
                            });
                            rule(ui, &pal);
                            setting_row(ui, &pal, tr("Columns"), tr("Back to the default columns"), |ui| {
                                if ui.button(tr("Reset")).clicked() {
                                    reset_columns = true;
                                }
                            });
                            rule(ui, &pal);
                            setting_row(ui, &pal, tr("Data folder"), tr("Where settings, cache and ratings are kept"), |ui| {
                                if ui.button(tr("Open")).clicked() {
                                    if let Some(dir) = config_dir() {
                                        open_path(&dir);
                                    }
                                }
                            });
                        }
                        6 => {
                            setting_row(ui, &pal, "MusicBrainz", tr("Look up titles, albums and years for a song from the ⋯ menu in its details"), |ui| {
                                switch(ui, &pal, &mut s.mb_enabled);
                            });
                            if s.mb_enabled {
                                rule(ui, &pal);
                                setting_row(ui, &pal, tr("Access token"), tr("Optional. Kept on this computer only"), |ui| {
                                    ui.add(egui::TextEdit::singleline(&mut s.mb_token).password(true).desired_width(180.0).hint_text(tr("None")));
                                });
                            }
                        }
                        _ if !OFFICIAL_BUILD => {
                            setting_row(ui, &pal, tr("Check automatically"), tr("Look for a new version when Otodori opens"), |ui| {
                                switch(ui, &pal, &mut s.auto_check_updates);
                            });
                            rule(ui, &pal);
                            let status = match &update_state {
                                UpdState::Checking => tr("Checking…").to_string(),
                                UpdState::UpToDate => tr("Otodori is up to date").to_string(),
                                UpdState::Available(r) => trf("{v} is available — pull and rebuild", &[("v", &r.version)]),
                                UpdState::Failed(e) => e.clone(),
                                _ => tr("Update with git pull and cargo build. Automatic updates are off for source builds.").to_string(),
                            };
                            setting_row(ui, &pal, tr("Built from source"), &status, |ui| {
                                if matches!(update_state, UpdState::Checking) {
                                    ui.spinner();
                                } else if ui.button(tr("Check for Updates")).clicked() {
                                    check_now = true;
                                }
                            });
                        }
                        _ => {
                            setting_row(ui, &pal, tr("Check automatically"), tr("Look for a new version when Otodori opens"), |ui| {
                                switch(ui, &pal, &mut s.auto_check_updates);
                            });
                            rule(ui, &pal);
                            setting_row(ui, &pal, tr("Install automatically"), tr("Download in the background; it applies on the next launch"), |ui| {
                                switch(ui, &pal, &mut s.auto_install_updates);
                            });
                            rule(ui, &pal);
                            let status = match &update_state {
                                UpdState::Checking => tr("Checking…").to_string(),
                                UpdState::UpToDate => tr("Otodori is up to date").to_string(),
                                UpdState::Available(r) => trf("{v} is available", &[("v", &r.version)]),
                                UpdState::Downloading(_) => tr("Downloading…").to_string(),
                                UpdState::Installed(v) => trf("{v} installed", &[("v", v)]),
                                UpdState::Failed(e) => e.clone(),
                                UpdState::Idle => String::new(),
                            };
                            let title = trf("Version {v}", &[("v", update::VERSION)]);
                            setting_row(ui, &pal, &title, &status, |ui| match &update_state {
                                UpdState::Available(r) if r.asset.is_some() => {
                                    if ui.button(tr("Install")).clicked() {
                                        install_now = Some(r.clone());
                                    }
                                }
                                UpdState::Installed(_) => {
                                    if ui.button(tr("Restart")).clicked() {
                                        restart_now = true;
                                    }
                                }
                                UpdState::Checking | UpdState::Downloading(_) => {
                                    ui.spinner();
                                }
                                _ => {
                                    if ui.button(tr("Check for Updates")).clicked() {
                                        check_now = true;
                                    }
                                }
                            });
                        }
                    });
                });
            });

        if copy_diag {
            ui.ctx().copy_text(diagnostics(self));
        }
        if report {
            let ctx = ui.ctx().clone();
            self.command(Cmd::ReportProblem, &ctx);
        }
        if clear_cache {
            self.cache.map.clear();
            self.cache.dirty = true;
            self.cache.save(true);
        }
        if reset_columns {
            self.settings.columns = COLS.iter().filter(|c| !c.2.is_empty() && c.3).map(|c| c.2.to_string()).collect();
        }
        if check_now {
            self.check_updates();
        }
        if let Some(r) = install_now {
            self.install_update(r);
        }
        if restart_now {
            let ctx = ui.ctx().clone();
            self.restart(&ctx);
        }
    }

    /// Shortcuts. On macOS the menu bar owns the ones it lists (it gets the keys first).
    fn keyboard(&mut self, ctx: &egui::Context) {
        use egui::{Key, KeyboardShortcut, Modifiers};
        let mut cmds = Vec::new();
        ctx.input_mut(|i| {
            let mut take = |m: Modifiers, k: Key, c: Cmd| {
                if i.consume_shortcut(&KeyboardShortcut::new(m, k)) {
                    cmds.push(c);
                }
            };
            take(Modifiers::COMMAND, Key::O, Cmd::Open);
            take(Modifiers::COMMAND, Key::N, Cmd::NewTab);
            take(Modifiers::COMMAND, Key::F, Cmd::Find);
            take(Modifiers::COMMAND, Key::I, Cmd::ToggleDetails);
            take(Modifiers::COMMAND, Key::Comma, Cmd::Settings);
            take(Modifiers::COMMAND | Modifiers::SHIFT, Key::CloseBracket, Cmd::NextTab);
            take(Modifiers::COMMAND | Modifiers::SHIFT, Key::OpenBracket, Cmd::PrevTab);
            take(Modifiers::CTRL, Key::Tab, Cmd::NextTab);
            take(Modifiers::CTRL | Modifiers::SHIFT, Key::Tab, Cmd::PrevTab);
            let digits = [Key::Num1, Key::Num2, Key::Num3, Key::Num4, Key::Num5, Key::Num6, Key::Num7, Key::Num8, Key::Num9];
            for (n, k) in digits.into_iter().enumerate() {
                take(Modifiers::COMMAND, k, Cmd::Tab(n));
            }
        });
        for c in cmds {
            self.command(c, ctx);
        }

        // List keys, unless someone is typing.
        if ctx.egui_wants_keyboard_input() {
            return;
        }
        let tab = &mut self.tabs[self.active];
        // The visible order from the last frame; rows removed since then are skipped.
        let order: Vec<u64> = tab
            .view
            .as_ref()
            .map(|(_, items)| items.iter().filter_map(|it| tab.rows.get(it.idx).map(|r| r.uid)).collect())
            .unwrap_or_default();
        let pos = self.selected.and_then(|uid| order.iter().position(|u| *u == uid));
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Space)) {
            match (self.selected.and_then(|uid| self.tabs[self.active].rows.iter().find(|r| r.uid == uid)).map(|r| r.path.clone()), &self.player.track) {
                (Some(sel), Some(cur)) if sel != *cur && !self.player.playing => self.play(sel),
                (_, Some(_)) => self.toggle_play(),
                (Some(sel), None) => self.play(sel),
                _ => {}
            }
        }
        // Now Playing and the spatial room handle their own keys (Esc closes them).
        if (self.show_lyrics && self.player.track.is_some()) || self.room_open {
            return;
        }
        if ctx.input_mut(|i| i.consume_shortcut(&KeyboardShortcut::new(Modifiers::COMMAND, Key::A))) {
            self.picked = self.view_order().into_iter().collect();
            if self.selected.is_none() {
                self.selected = self.view_order().first().copied();
            }
        }
        let tab = &mut self.tabs[self.active];
        let (down, up, esc, del, copy) = ctx.input_mut(|i| {
            (
                i.consume_key(Modifiers::NONE, Key::ArrowDown),
                i.consume_key(Modifiers::NONE, Key::ArrowUp),
                i.consume_key(Modifiers::NONE, Key::Escape),
                i.consume_key(Modifiers::NONE, Key::Backspace) || i.consume_key(Modifiers::NONE, Key::Delete),
                i.consume_shortcut(&KeyboardShortcut::new(Modifiers::COMMAND, Key::C)),
            )
        });
        if (down || up) && !self.picked.is_empty() {
            self.picked.clear();
        }
        if down && !order.is_empty() {
            self.selected = Some(order[pos.map_or(0, |p| (p + 1).min(order.len() - 1))]);
        }
        if up && !order.is_empty() {
            self.selected = Some(order[pos.map_or(0, |p| p.saturating_sub(1))]);
        }
        if esc && !self.picked.is_empty() {
            self.picked.clear();
        } else if esc {
            if self.selected.is_some() {
                self.selected = None;
            } else if !tab.search.is_empty() {
                tab.search.clear();
            }
        }
        if del {
            for uid in self.picked_or_selected() {
                self.apply_inner(Action::Remove(uid));
            }
            self.selected = None;
            self.picked.clear();
            self.apply(Action::Select(0));
            self.selected = None;
        }
        if copy {
            let tab = &self.tabs[self.active];
            if let Some(row) = self.selected.and_then(|uid| tab.rows.iter().find(|r| r.uid == uid)) {
                if let State::Done(a) = &row.state {
                    let e = eff(row, a, tab.speed, tab.key_lock, &self.settings);
                    ctx.copy_text(format!("{:.1} BPM  {}  {}", e.bpm, self.settings.key_name(e.tonic, e.minor), self.settings.wheel(e.tonic, e.minor)));
                }
            }
        }
    }

    fn command(&mut self, c: Cmd, _ctx: &egui::Context) {
        match c {
            Cmd::Open => {
                let dialog = rfd::FileDialog::new().set_title(tr("Open…")).add_filter(tr("Audio"), &EXTS);
                #[cfg(target_os = "macos")]
                let picked = dialog.pick_files_or_folders();
                #[cfg(not(target_os = "macos"))]
                let picked = dialog.pick_files();
                if let Some(paths) = picked {
                    self.handle_drop(paths);
                }
            }
            Cmd::NewTab => {
                let n = self.next_tab_name();
                let i = self.new_tab(n.clone());
                self.tabs[i].rename = Some((n, false));
                self.active = i;
            }
            Cmd::NextTab => {
                self.active = (self.active + 1) % self.tabs.len();
                self.scroll_to_active = true;
            }
            Cmd::PrevTab => {
                self.active = (self.active + self.tabs.len() - 1) % self.tabs.len();
                self.scroll_to_active = true;
            }
            Cmd::Tab(n) => {
                self.active = n.min(self.tabs.len() - 1);
                self.scroll_to_active = true;
            }
            Cmd::Find => self.focus_search = true,
            Cmd::Settings => {
                self.show_settings = true;
                self.settings_shown = false;
            }
            Cmd::About => {
                self.show_settings = true;
                self.settings_shown = false;
                self.settings_section = 7;
            }
            Cmd::CheckUpdates => {
                self.show_settings = true;
                self.settings_shown = false;
                self.settings_section = 5;
                self.check_updates();
            }
            Cmd::ToggleDetails => self.inspector_open = !self.inspector_open,
            Cmd::ReportProblem => {
                self.report = Some(ReportForm { message: String::new(), include_crash: self.crash.is_some(), state: ReportState::Editing, focused: false });
            }
        }
    }

    fn report_on_github(&self, ctx: &egui::Context) {
        let mut body = format!("**What happened?**\n\n\n**What did you expect?**\n\n\n---\n{}", diagnostics(self));
        if let Some(c) = &self.crash {
            body.push_str(&format!("\n\n**Crash report**\n```\n{}\n```", c.chars().take(3000).collect::<String>()));
        }
        let url = format!("https://github.com/{}/issues/new?template=bug.yml&diagnostics={}", update::REPO, url_encode(&body));
        ctx.open_url(egui::OpenUrl::new_tab(url));
    }

    /// Report a problem: a small window, no account needed.
    fn report_window(&mut self, ctx: &egui::Context) {
        if self.report.is_none() {
            return;
        }
        // A send that finished in the background.
        if let Some(rx) = &self.report_rx {
            if let Ok(result) = rx.try_recv() {
                if let Some(f) = self.report.as_mut() {
                    f.state = match result {
                        Ok(()) => ReportState::Sent,
                        Err(e) => ReportState::Failed(e),
                    };
                }
                self.report_rx = None;
            }
        }
        let center = ctx.input(|i| i.viewport().outer_rect).map(|r| r.center());
        let mut builder = egui::ViewportBuilder::default()
            .with_title(tr("Report a problem"))
            .with_inner_size([520.0, 470.0])
            .with_min_inner_size([440.0, 400.0])
            .with_max_inner_size([760.0, 720.0])
            .with_minimize_button(false)
            .with_maximize_button(false);
        if let (Some(c), false) = (center, form_focused(&self.report)) {
            builder = builder.with_position(c - egui::vec2(260.0, 235.0));
        }
        #[cfg(target_os = "macos")]
        {
            builder = builder.with_fullsize_content_view(true).with_titlebar_shown(false).with_title_shown(false);
        }
        let diag = diagnostics(self);
        let crash = self.crash.clone();
        let recent = {
            let now = now_secs();
            self.settings.report_times.iter().filter(|t| now.saturating_sub(**t) < 3600).count()
        };
        let mut close = false;
        let mut send = false;
        let mut github = false;
        let vid = egui::ViewportId::from_hash_of("otodori-report");
        let form = self.report.as_mut().expect("checked above");
        if !form.focused {
            ctx.send_viewport_cmd_to(vid, egui::ViewportCommand::Focus);
        }
        let report_title = tr("Report a problem");
        ctx.show_viewport_immediate(vid, builder, |ui, _| {
            #[cfg(target_os = "macos")]
            keep_only_close_button(report_title);
            let pal = theme::pal(ui.visuals().dark_mode);
            if ui.input(|i| i.viewport().close_requested() || i.key_pressed(egui::Key::Escape)) {
                close = true;
            }
            let top = if cfg!(target_os = "macos") { 40 } else { 20 };
            egui::CentralPanel::default()
                .frame(egui::Frame::new().fill(pal.doc).inner_margin(egui::Margin { left: 24, right: 24, top, bottom: 20 }))
                .show(ui, |ui| {
                    let band = egui::Rect::from_min_size(ui.max_rect().min - egui::vec2(24.0, top as f32), egui::vec2(ui.max_rect().width() + 48.0, 36.0));
                    if ui.interact(band, egui::Id::unique("report-drag"), egui::Sense::drag()).drag_started() {
                        ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
                    }
                    ui.label(RichText::new(tr("Report a problem")).font(theme::medium(17.0)).color(pal.text));
                    ui.add_space(4.0);
                    ui.label(RichText::new(tr("System details are sent with it, without file names. Reports are public, so leave out personal details.")).size(12.0).color(pal.muted));
                    ui.add_space(14.0);
                    match form.state.clone() {
                        ReportState::Sent => {
                            ui.add_space(30.0);
                            ui.vertical_centered(|ui| {
                                ui.label(RichText::new(tr("Thank you — your report was sent.")).size(14.0).color(pal.text));
                                ui.add_space(16.0);
                                if ui.button(tr("Close")).clicked() {
                                    close = true;
                                }
                            });
                        }
                        state => {
                            let sending = matches!(state, ReportState::Sending);
                            let r = ui.add_sized(
                                [ui.available_width(), 150.0],
                                egui::TextEdit::multiline(&mut form.message).hint_text(tr("What happened? (optional)")).margin(egui::Margin::same(10)),
                            );
                            if !form.focused {
                                r.request_focus();
                                form.focused = true;
                            }
                            ui.add_space(10.0);
                            if crash.is_some() {
                                ui.checkbox(&mut form.include_crash, tr("Include the crash report from last time"));
                                ui.add_space(6.0);
                            }
                            egui::CollapsingHeader::new(RichText::new(tr("What's sent")).size(12.0).color(pal.muted)).show(ui, |ui| {
                                let mut text = diag.clone();
                                if form.include_crash {
                                    if let Some(c) = &crash {
                                        text.push_str("\n\n");
                                        text.push_str(c);
                                    }
                                }
                                ui.add(egui::Label::new(RichText::new(text).size(11.0).monospace().color(pal.muted)).wrap());
                            });
                            ui.add_space(10.0);
                            if let ReportState::Failed(e) = &state {
                                ui.label(RichText::new(trf("Couldn't send: {e}", &[("e", e)])).size(12.0).color(ui.visuals().error_fg_color));
                                ui.add_space(6.0);
                            }
                            let limited = recent >= 3;
                            if limited {
                                ui.label(RichText::new(tr("You've sent a few reports already — please wait a little before sending another.")).size(12.0).color(pal.muted));
                                ui.add_space(6.0);
                            }
                            ui.horizontal(|ui| {
                                let ok = true;
                                let label = if sending { tr("Sending…") } else { tr("Send") };
                                if ui.add_enabled(ok && !sending && !limited, egui::Button::new(label).min_size(egui::vec2(90.0, 28.0))).clicked() {
                                    send = true;
                                }
                                if ui.button(tr("Cancel")).clicked() {
                                    close = true;
                                }
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    let l = ui.add(egui::Label::new(RichText::new(tr("Report on GitHub instead")).size(12.0).color(pal.muted).underline()).sense(egui::Sense::click()));
                                    if l.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                                        github = true;
                                    }
                                });
                            });
                        }
                    }
                });
        });
        if send {
            let form = self.report.as_mut().expect("open");
            form.state = ReportState::Sending;
            let r = report::Report {
                message: form.message.trim().to_string(),
                crash: if form.include_crash { self.crash.clone() } else { None },
                diagnostics: diag,
                install_id: self.settings.install_id.clone(),
            };
            let (tx, rx) = mpsc::channel();
            let ctx2 = ctx.clone();
            std::thread::spawn(move || {
                let _ = tx.send(report::send(&r));
                ctx2.request_repaint();
            });
            self.report_rx = Some(rx);
            self.settings.report_times.retain(|t| now_secs().saturating_sub(*t) < 86_400);
            self.settings.report_times.push(now_secs());
            if r_has_crash(&self.report) {
                self.crash = None;
                if let Some(d) = config_dir() {
                    let _ = std::fs::remove_file(d.join("crash.log"));
                }
            }
        }
        if github {
            self.report_on_github(ctx);
            close = true;
        }
        if close {
            self.report = None;
        }
    }

    /// Counts, progress and notices, drawn in the top bar's free space (right-aligned).
    fn status_inline(&mut self, ui: &mut egui::Ui, pal: &theme::Pal, slot: egui::Rect) {
        let tab = &self.tabs[self.active];
        let pending = tab.rows.iter().filter(|r| matches!(r.state, State::Pending)).count();
        let total = tab.rows.len();
        let update = self.update_state();
        let mut crash_report = false;
        let mut crash_dismiss = false;
        let mut restart = false;
        let mut install: Option<update::Release> = None;
        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .layer_id(egui::LayerId::new(egui::Order::Middle, egui::Id::unique("status-line")))
                .max_rect(slot)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        child.set_clip_rect(slot);
        {
            let ui = &mut child;
            {
                {
                    let meta = |s: String| RichText::new(s).size(12.0).color(pal.muted);
                    // One line of status: a fresh notice, else progress, else the counts.
                    let notice = *self.notice.lock().unwrap_or_else(|e| e.into_inner());
                    let text = if let Some((text, at)) = notice.filter(|(_, at)| at.elapsed() < Duration::from_secs(6)) {
                        ui.ctx().request_repaint_after(Duration::from_secs(6).saturating_sub(at.elapsed()));
                        text.to_string()
                    } else {
                        String::new()
                    };
                    let _ = (pending, total);
                    ui.spacing_mut().item_spacing.x = 10.0;
                    if !text.is_empty() {
                        ui.add(egui::Label::new(meta(text)).selectable(false));
                    }
                    match &update {
                        UpdState::Installed(_) => {
                            if ui.add(egui::Label::new(meta(tr("Restart to update").to_string()).underline()).sense(egui::Sense::click())).clicked() {
                                restart = true;
                            }
                        }
                        UpdState::Available(r) if r.asset.is_some() => {
                            let l = ui.add(egui::Label::new(meta(trf("Update to {v}", &[("v", &r.version)])).underline()).sense(egui::Sense::click()));
                            let l = if r.notes.trim().is_empty() { l } else { l.on_hover_text(r.notes.trim()) };
                            if l.clicked() {
                                install = Some(r.clone());
                            }
                        }
                        UpdState::Downloading(t) => {
                            let done = self.update_progress.load(std::sync::atomic::Ordering::Relaxed);
                            let pct = if *t > 0 { (done as f32 / *t as f32 * 100.0) as u32 } else { 0 };
                            ui.label(meta(trf("Updating… {p}%", &[("p", &pct.to_string())])));
                        }
                        _ => {}
                    }
                    if self.crash.is_some() {
                        ui.label(RichText::new(tr("Otodori closed unexpectedly last time")).size(12.0).color(theme::tier_color("Hi-Res", pal)));
                        if ui.add(egui::Label::new(RichText::new(tr("Send report")).size(12.0).color(pal.text).underline()).sense(egui::Sense::click())).on_hover_text(tr("Sends the crash log and system details. No file names.")).clicked() {
                            crash_report = true;
                        }
                        if ui.add(egui::Label::new(RichText::new(tr("Dismiss")).size(12.0).color(pal.muted)).sense(egui::Sense::click())).clicked() {
                            crash_dismiss = true;
                        }
                    }
                }
            }
        }
        if crash_report {
            // One click: the crash log and diagnostics go as they are, nothing to write.
            let r = report::Report {
                message: String::new(),
                crash: self.crash.take(),
                diagnostics: diagnostics(self),
                install_id: self.settings.install_id.clone(),
            };
            let ctx = ui.ctx().clone();
            let note = self.notice.clone();
            std::thread::spawn(move || {
                let ok = report::send(&r).is_ok();
                *note.lock().unwrap_or_else(|e| e.into_inner()) = Some((if ok { tr("Report sent — thank you") } else { tr("Couldn't send the report") }, Instant::now()));
                ctx.request_repaint();
            });
            if let Some(d) = config_dir() {
                let _ = std::fs::remove_file(d.join("crash.log"));
            }
        }
        if crash_dismiss {
            self.crash = None;
            if let Some(d) = config_dir() {
                let _ = std::fs::remove_file(d.join("crash.log"));
            }
        }
        if let Some(r) = install {
            self.install_update(r);
        }
        if restart {
            let ctx = ui.ctx().clone();
            self.restart(&ctx);
        }
    }

    /// Everything about the selected track, for when a quick look isn't enough.
    /// One spacing scale throughout: 20 between sections, 8 between rows, labels in a 92 px column.
    /// Loads the selected track's cover off the UI thread, and keeps motion artwork playing.
    fn update_art(&mut self, ctx: &egui::Context, path: Option<PathBuf>) {
        if self.art.path != path {
            self.art = ArtView { path: path.clone(), ..Default::default() };
            if let Some(p) = path {
                let (tx, rx) = mpsc::channel();
                let ctx2 = ctx.clone();
                std::thread::spawn(move || {
                    let _ = tx.send((art::still(&p), art::motion_file(&p)));
                    ctx2.request_repaint();
                });
                self.art.loading = Some(rx);
            }
        }
        if let Some(rx) = &self.art.loading {
            if let Ok((still, motion)) = rx.try_recv() {
                self.art.loading = None;
                if let Some(img) = still {
                    self.art.texture = Some(ctx.load_texture("cover-art", img, egui::TextureOptions::LINEAR));
                }
                if self.settings.motion_art {
                    self.art.motion = motion.and_then(|m| art::Motion::start(m, ctx.clone()));
                }
            }
        }
        if let Some(frame) = self.art.motion.as_ref().and_then(|m| m.take()) {
            match &mut self.art.texture {
                Some(t) => t.set(frame, egui::TextureOptions::LINEAR),
                None => self.art.texture = Some(ctx.load_texture("cover-art", frame, egui::TextureOptions::LINEAR)),
            }
        }
    }

    fn inspector(&mut self, ui: &mut egui::Ui, pal: &theme::Pal, action: &mut Option<Action>) {
        const SECTION: f32 = 20.0;
        const LABEL_W: f32 = 92.0;
        // What the panel describes: the selected song, else the one playing.
        let focus: Option<Row> = self
            .selected
            .and_then(|uid| self.tabs[self.active].rows.iter().find(|r| r.uid == uid))
            .or_else(|| self.player.track.as_ref().and_then(|p| self.tabs.iter().flat_map(|t| t.rows.iter()).find(|r| &r.path == p)))
            .cloned();
        let showing_playing = self.selected.is_none() && focus.is_some();
        let multi = self.picked.len() > 1;
        let picked_rows: Vec<Row> = if multi {
            let t = &self.tabs[self.active];
            t.rows.iter().filter(|r| self.picked.contains(&r.uid)).cloned().collect()
        } else {
            Vec::new()
        };
        let selected_path = focus.as_ref().map(|r| r.path.clone());
        self.update_art(&ui.ctx().clone(), selected_path.clone());
        let cover = self.art.texture.clone();
        // An edit belongs to one file; picking another track ends it (unless it's being saved).
        if self.meta_edit.as_ref().is_some_and(|e| Some(&e.path) != selected_path.as_ref() && e.saving.is_none()) {
            self.meta_edit = None;
        }
        let mut edit = self.meta_edit.take();
        let mut edit_cmd: Option<EditCmd> = None;
        let mb_view = self.mb.take();
        let mut mb_pick: Option<usize> = None;
        let mut open_room = false;
        // Live channel levels when the selected track is the one playing.
        let levels: Vec<f32> = match (&self.player.engine, &self.player.track) {
            (Some(e), Some(p)) if Some(p) == selected_path.as_ref() && e.is_playing() => spatial::perceptual(&e.levels()),
            _ => Vec::new(),
        };
        // Other files of this song, from the list's grouping.
        let versions: Vec<Row> = {
            let t = &self.tabs[self.active];
            let sel_idx = self.selected.and_then(|u| t.rows.iter().position(|r| r.uid == u));
            t.view
                .as_ref()
                .and_then(|(_, items)| items.iter().find(|it| Some(it.idx) == sel_idx || sel_idx.is_some_and(|s| it.versions.contains(&s))))
                .filter(|it| !it.versions.is_empty())
                .map(|it| std::iter::once(it.idx).chain(it.versions.iter().copied()).filter_map(|i| t.rows.get(i).cloned()).collect())
                .unwrap_or_default()
        };
        let tab = &self.tabs[self.active];
        let user = focus.as_ref().map(|r| self.library.get(&r.path)).unwrap_or_default();
        let settings = &self.settings;
        let (speed, key_lock) = (tab.speed, tab.key_lock);
        let mut open = self.inspector_open;
        let mut menu_cmd: Option<InspectorCmd> = None;
        // Slides in and out; stays put (and keeps its width) while the selection changes.
        egui::Panel::right("inspector")
            .show_separator_line(false)
            // The cover's top lines up with the toolbar's (window margin + card padding); sides and
            // bottom on the same scale.
            .frame(egui::Frame::new().fill(pal.chrome).inner_margin(egui::Margin { left: S4 as i8, right: (S4 - S2) as i8, top: S3 as i8, bottom: S4 as i8 }))
            .resizable(true)
            .default_size(320.0)
            .size_range(280.0..=520.0)
            .max_size(520.0)
            .show_collapsible(ui, &mut open, |ui| {
                // Back to the top when the panel starts describing another song.
                let scroll_id = egui::Id::unique(("inspector-scroll", selected_path.as_ref().map(|p| p.to_string_lossy().into_owned())));
                egui::ScrollArea::vertical().id_salt(scroll_id).auto_shrink(false).show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    if multi {
                        // Several songs: a short summary instead of one song's details.
                        let secs: f32 = picked_rows.iter().filter_map(|r| if let State::Done(a) = &r.state { Some(a.duration) } else { None }).sum();
                        let bytes: u64 = picked_rows.iter().map(|r| r.size).sum();
                        ui.label(RichText::new(trf("{n} songs selected", &[("n", &picked_rows.len().to_string())])).font(theme::medium(15.0)).color(pal.text));
                        ui.add_space(6.0);
                        ui.label(RichText::new(format!("{} · {}", fmt_duration(secs), fmt_size(bytes))).size(12.0).color(pal.muted));
                        ui.add_space(16.0);
                        for r in picked_rows.iter().take(12) {
                            let t = if let State::Done(a) = &r.state { a.title.clone() } else { r.name.clone() };
                            ui.add(egui::Label::new(RichText::new(t).size(12.0).color(pal.muted)).truncate());
                            ui.add_space(4.0);
                        }
                        if picked_rows.len() > 12 {
                            ui.label(RichText::new("…").color(pal.faint));
                        }
                        return;
                    }
                    let Some(row) = focus.clone() else {
                        ui.add_space(ui.available_height() / 2.0 - 20.0);
                        ui.vertical_centered(|ui| ui.label(RichText::new(tr("No song selected")).size(13.0).color(pal.faint)));
                        return;
                    };
                    let a = match &row.state {
                        State::Done(a) => Some(a),
                        _ => None,
                    };
                    let section = |ui: &mut egui::Ui, title: &str| {
                        ui.add_space(SECTION);
                        ui.label(RichText::new(title).size(11.0).color(pal.faint));
                        ui.add_space(8.0);
                    };
                    let kv = |ui: &mut egui::Ui, k: &str, v: RichText| {
                        ui.horizontal(|ui| {
                            ui.set_min_height(24.0);
                            label_cell(ui, LABEL_W, RichText::new(k).size(12.0).color(pal.faint));
                            ui.add(egui::Label::new(v.size(12.0)).wrap());
                        });
                    };

                    // The cover, full width, as in a music app.
                    if let Some(tex) = &cover {
                        let w = ui.available_width();
                        ui.add(egui::Image::new((tex.id(), egui::vec2(w, w))).corner_radius(10.0));
                        ui.add_space(16.0);
                    }
                    if let Some(m) = mb_view.as_ref().filter(|m| m.path == row.path) {
                        ui.label(RichText::new("MusicBrainz").size(11.0).color(pal.faint));
                        ui.add_space(6.0);
                        if m.rx.is_some() {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label(RichText::new(tr("Searching…")).size(12.0).color(pal.muted));
                            });
                        } else if let Some(e) = &m.error {
                            ui.label(RichText::new(e).size(12.0).color(ui.visuals().error_fg_color));
                        } else if m.results.is_empty() {
                            ui.label(RichText::new(tr("No matches")).size(12.0).color(pal.muted));
                        }
                        for (i, c) in m.results.iter().take(6).enumerate() {
                            let (r, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 40.0), egui::Sense::click());
                            if resp.hovered() {
                                ui.painter().rect_filled(r, 6.0, pal.hover);
                            }
                            let line2 = [c.artist.clone(), c.album.clone(), c.year.map(|y| y.to_string()).unwrap_or_default()].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ");
                            let p = ui.painter().with_clip_rect(r.shrink2(egui::vec2(8.0, 0.0)));
                            p.text(r.left_top() + egui::vec2(8.0, 6.0), egui::Align2::LEFT_TOP, &c.title, egui::FontId::proportional(12.5), pal.text);
                            p.text(r.left_top() + egui::vec2(8.0, 22.0), egui::Align2::LEFT_TOP, &line2, egui::FontId::proportional(11.0), pal.muted);
                            ui.painter().text(r.right_top() + egui::vec2(-8.0, 6.0), egui::Align2::RIGHT_TOP, format!("{}%", c.score), egui::FontId::proportional(11.0), pal.faint);
                            if resp.on_hover_text(tr("Fill the form with this match")).clicked() {
                                mb_pick = Some(i);
                            }
                        }
                        if m.cover_rx.is_some() {
                            ui.label(RichText::new(tr("Fetching cover…")).size(11.5).color(pal.muted));
                        }
                        ui.add_space(14.0);
                    }
                    if let Some(ed) = edit.as_mut().filter(|e| e.path == row.path) {
                        let detected = a.map(|a| {
                            let e = eff(&row, a, 0.0, false, settings);
                            (format!("{:.1}", e.bpm).trim_end_matches(".0").to_string(), settings.key_name(e.tonic, e.minor).to_string())
                        });
                        meta_form(ui, pal, ed, detected, &mut edit_cmd);
                        return;
                    }
                    // Title and artist, with the song's actions behind ⋯.
                    if showing_playing {
                        ui.label(RichText::new(tr("Now playing")).size(11.0).color(pal.faint));
                        ui.add_space(4.0);
                    }
                    let title = a.map_or(row.name.as_str(), |a| a.title.as_str());
                    ui.horizontal(|ui| {
                        let w = ui.available_width() - 30.0;
                        ui.allocate_ui_with_layout(egui::vec2(w, 0.0), egui::Layout::top_down(egui::Align::Min), |ui| {
                            ui.set_width(w);
                            ui.add(egui::Label::new(RichText::new(title).font(theme::medium(15.0)).color(pal.text)).wrap());
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                            let more = more_button(ui, pal);
                            egui::Popup::menu(&more).gap(4.0).align(egui::RectAlign::BOTTOM_END).show(|ui| {
                                ui.set_min_width(200.0);
                                if a.is_some() && ui.button(tr("Find compatible tracks")).clicked() {
                                    menu_cmd = Some(InspectorCmd::Compatible(row.uid));
                                }
                                if ui.button(tr("Edit info")).clicked() {
                                    menu_cmd = Some(InspectorCmd::Edit);
                                }
                                if settings.mb_enabled && ui.button(tr("Look up on MusicBrainz…")).clicked() {
                                    menu_cmd = Some(InspectorCmd::MusicBrainz);
                                }
                                ui.separator();
                                if ui.button(tr(REVEAL_LABEL)).clicked() {
                                    reveal(&row.path);
                                }
                                if ui.button(tr("Copy file path")).clicked() {
                                    ui.ctx().copy_text(row.path.display().to_string());
                                }
                            });
                        });
                    });
                    if let Some(artist) = a.map(|a| a.artist.as_str()).filter(|s| !s.is_empty()) {
                        ui.add_space(3.0);
                        ui.label(RichText::new(artist).size(12.5).color(pal.muted));
                    }

                    if let Some(a) = a {
                        // The three figures, in equal columns.
                        ui.add_space(SECTION);
                        let e = eff(&row, a, speed, key_lock, settings);
                        let figures = [
                            (format!("{:.1}", e.bpm), "BPM"),
                            (settings.key_name(e.tonic, e.minor).to_string(), tr("Key")),
                            (settings.wheel(e.tonic, e.minor), header_name(Col::Camelot, settings)),
                        ];
                        ui.columns(3, |cols| {
                            for (c, (value, label)) in cols.iter_mut().zip(figures) {
                                let r = c.add(egui::Label::new(RichText::new(&value).font(theme::medium(22.0)).color(pal.text)).sense(egui::Sense::click()));
                                if r.on_hover_text(tr("Click to copy")).clicked() {
                                    c.ctx().copy_text(value.clone());
                                }
                                c.add_space(2.0);
                                c.label(RichText::new(label).size(11.0).color(pal.faint));
                            }
                        });
                    } else if let State::Failed(err) = &row.state {
                        ui.add_space(SECTION);
                        ui.add(egui::Label::new(RichText::new(err).size(12.0).color(ui.visuals().error_fg_color)).wrap());
                    }

                    // Rating, star and tags
                    ui.add_space(SECTION);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 2.0;
                        let file_rating = a.and_then(|a| a.rating).unwrap_or(0);
                        let rating = if user.rating > 0 { user.rating } else { file_rating };
                        for s in 1..=5u8 {
                            let on = s <= rating;
                            let c = if on { theme::star_color(pal) } else { pal.faint };
                            if ui.add(egui::Label::new(RichText::new(if on { "★" } else { "☆" }).size(15.0).color(c)).sense(egui::Sense::click())).clicked() {
                                *action = Some(Action::SetRating(row.path.clone(), if user.rating == s { 0 } else { s }));
                            }
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let (t, c) = if user.star { ("★", theme::star_color(pal)) } else { ("☆", pal.muted) };
                            let r = ui.add(egui::Label::new(RichText::new(t).size(15.0).color(c)).sense(egui::Sense::click()));
                            if r.on_hover_text(if user.star { tr("Unstar") } else { tr("Star") }).clicked() {
                                *action = Some(Action::ToggleStar(row.path.clone()));
                            }
                        });
                    });
                    ui.add_space(8.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
                        for t in &user.tags {
                            chip_tag(ui, pal, t, true);
                        }
                        for t in a.map(|a| a.tags.as_slice()).unwrap_or(&[]) {
                            if !user.tags.contains(t) {
                                chip_tag(ui, pal, t, false);
                            }
                        }
                        let add = ui.add(egui::Label::new(RichText::new(format!("+ {}", tr("Add tag"))).size(12.0).color(pal.muted)).sense(egui::Sense::click()));
                        if add.clicked() {
                            *action = Some(Action::EditTags(row.path.clone()));
                        }
                    });

                    if let Some(a) = a {
                            let layout_name = qparts(&a.quality).channels;
                            let n = (channel_count(layout_name).round() as usize).max(levels.len());
                            if n > 2 {
                                // Where each channel sits around the listener, lit by what's playing now.
                                section(ui, tr("Spatial"));
                                let speakers = spatial::layout(n, layout_name);
                                let style = spatial::SpatialStyle { line: pal.border, dot: pal.muted, glow: pal.text, text: pal.text };
                                let r = ui.scope(|ui| spatial::show(ui, &speakers, &levels, &style, ui.available_width())).response;
                                let r = ui.interact(r.rect, egui::Id::unique("spatial-open"), egui::Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text(tr("Open in full view"));
                                // Says it opens: a soft wash on hover and an expand mark in the corner.
                                let hot = ui.ctx().animate_bool_with_time(egui::Id::unique("spatial-open-h"), r.hovered(), 0.12);
                                if hot > 0.0 {
                                    ui.painter().rect_filled(r.rect, 8.0, pal.hover.gamma_multiply(hot));
                                }
                                let c = egui::pos2(r.rect.right() - 12.0, r.rect.top() + 12.0);
                                let s = egui::Stroke::new(1.3, if r.hovered() { pal.text } else { pal.muted });
                                let (a, b) = (3.0, 6.0);
                                // Two corner arrows pointing out (↗ ↙), as macOS's full-screen mark.
                                ui.painter().line_segment([c + egui::vec2(-a, a), c + egui::vec2(b - a, -(b - a))], s);
                                ui.painter().line_segment([c + egui::vec2(b - a - 4.0, -(b - a)), c + egui::vec2(b - a, -(b - a))], s);
                                ui.painter().line_segment([c + egui::vec2(b - a, -(b - a)), c + egui::vec2(b - a, -(b - a) + 4.0)], s);
                                ui.painter().line_segment([c + egui::vec2(a, -a), c + egui::vec2(-(b - a), b - a)], s);
                                ui.painter().line_segment([c + egui::vec2(-(b - a) + 4.0, b - a), c + egui::vec2(-(b - a), b - a)], s);
                                ui.painter().line_segment([c + egui::vec2(-(b - a), b - a), c + egui::vec2(-(b - a), b - a - 4.0)], s);
                                if r.clicked() {
                                    open_room = true;
                                }
                            }
                        section(ui, tr("Analysis"));
                        ui.horizontal(|ui| {
                            ui.set_min_height(24.0);
                            label_cell(ui, LABEL_W, RichText::new(tr("Quality")).size(12.0).color(pal.faint));
                            let (r, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                            ui.painter().circle_filled(r.center(), 3.5, theme::tier_color(&a.tier, pal));
                            ui.label(RichText::new(&a.tier).size(12.0).color(pal.text));
                        });
                        if let Some(c) = a.bpm_conf {
                            let mut v = confidence_word(c).to_string();
                            if let Some(alt) = a.bpm_alt {
                                v.push_str(&format!(" · {} {:.1}", tr("also fits"), settings.fold_tempo(alt) * row.bpm_mult));
                            }
                            kv(ui, tr("Tempo"), RichText::new(v).color(pal.text));
                        }
                        if let Some(c) = a.key_conf {
                            let mut v = confidence_word(c).to_string();
                            if let Some((t, m)) = a.key_alt {
                                v.push_str(&format!(" · {} {} / {}", tr("close to"), settings.key_name(t, m), settings.wheel(t, m)));
                            }
                            kv(ui, tr("Key"), RichText::new(v).color(pal.text));
                        }
                        if let Some(l) = a.lufs {
                            let tp = a.true_peak.map(|p| format!(" · {p:.1} dBTP")).unwrap_or_default();
                            kv(ui, tr("Loudness"), RichText::new(format!("{l:.1} LUFS{tp}")).color(pal.text));
                        }
                        if let Some(c) = a.cutoff_hz {
                            let f = format!("{:.1}", c / 1000.0);
                            if a.looks_upscaled() {
                                kv(ui, tr("Spectrum"), RichText::new(trf("Stops at {f} kHz — may be from a lossy file", &[("f", &f)])).color(theme::tier_color("Hi-Res", pal)));
                            } else {
                                kv(ui, tr("Spectrum"), RichText::new(trf("Up to {f} kHz", &[("f", &f)])).color(pal.text));
                            }
                        }

                        section(ui, tr("File"));
                        let q = qparts(&a.quality);
                        kv(ui, tr("Format"), RichText::new([q.codec, q.rate, q.bits].iter().filter(|s| !s.is_empty()).copied().collect::<Vec<_>>().join(" · ")).color(pal.text));
                        kv(ui, tr("Channels"), RichText::new(q.channels).color(pal.text));
                        kv(ui, tr("Bitrate"), RichText::new(q.bitrate).color(pal.text));
                        kv(ui, tr("Length"), RichText::new(fmt_duration(a.duration)).color(pal.text));
                        if !a.album.is_empty() {
                            kv(ui, tr("Album"), RichText::new(&a.album).color(pal.text));
                        }
                        if !a.genre.is_empty() {
                            kv(ui, tr("Genre"), RichText::new(&a.genre).color(pal.text));
                        }
                        if let Some(y) = a.year {
                            kv(ui, tr("Year"), RichText::new(y.to_string()).color(pal.text));
                        }
                    } else {
                        section(ui, tr("File"));
                    }
                    kv(ui, tr("Size"), RichText::new(fmt_size(row.size)).color(pal.text));
                    kv(ui, tr("Modified"), RichText::new(fmt_date(row.mtime)).color(pal.text));
                    let folder = row.path.parent().and_then(|p| p.file_name()).map(|n| analyze::clean_text(&n.to_string_lossy())).unwrap_or_default();
                    ui.horizontal(|ui| {
                        ui.set_min_height(24.0);
                        label_cell(ui, LABEL_W, RichText::new(tr("Folder")).size(12.0).color(pal.faint));
                        let r = ui.add(egui::Label::new(RichText::new(&folder).size(12.0).color(pal.text).underline()).truncate().sense(egui::Sense::click()));
                        if r.on_hover_text(analyze::clean_text(&row.path.to_string_lossy())).clicked() {
                            reveal(&row.path);
                        }
                    });

                    if versions.len() > 1 {
                        section(ui, tr("Versions"));
                        for v in &versions {
                            let (tier, detail) = match &v.state {
                                State::Done(va) => {
                                    let q = qparts(&va.quality);
                                    (va.tier.clone(), [q.codec, q.rate, q.bits].iter().filter(|s| !s.is_empty()).copied().collect::<Vec<_>>().join(" · "))
                                }
                                _ => (String::new(), v.name.clone()),
                            };
                            let is_this = v.uid == row.uid;
                            let (r, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 26.0), egui::Sense::click());
                            if is_this {
                                ui.painter().rect_filled(r, 5.0, pal.selected);
                            } else if resp.hovered() {
                                ui.painter().rect_filled(r, 5.0, pal.hover);
                            }
                            ui.painter().circle_filled(egui::pos2(r.left() + 9.0, r.center().y), 3.5, theme::tier_color(&tier, pal));
                            ui.painter().text(egui::pos2(r.left() + 20.0, r.center().y), egui::Align2::LEFT_CENTER, &tier, egui::FontId::proportional(12.0), pal.text);
                            // Size on the right; the format gets the room left between, cut off with … if it's long.
                            let size_g = ui.painter().layout_no_wrap(fmt_size(v.size), egui::FontId::proportional(11.5), pal.faint);
                            let size_w = size_g.size().x;
                            ui.painter().galley(egui::pos2(r.right() - 6.0 - size_w, r.center().y - size_g.size().y / 2.0), size_g, pal.faint);
                            let max_w = (r.right() - 6.0 - size_w - 10.0) - (r.left() + 110.0);
                            let mut job = egui::text::LayoutJob::simple_singleline(detail.clone(), egui::FontId::proportional(11.5), pal.muted);
                            job.wrap = egui::text::TextWrapping::truncate_at_width(max_w.max(10.0));
                            let g = ui.painter().layout_job(job);
                            ui.painter().galley(egui::pos2(r.left() + 110.0, r.center().y - g.size().y / 2.0), g, pal.muted);
                            let resp = resp.on_hover_text(analyze::clean_text(&v.path.to_string_lossy()));
                            if resp.clicked() && !is_this {
                                *action = Some(Action::Select(v.uid));
                            }
                        }
                    }
                    ui.add_space(SECTION);
                });
            });
        self.inspector_open = open;
        self.meta_edit = edit;
        self.mb = mb_view;
        if let Some(i) = mb_pick {
            self.mb_apply(i);
        }
        if open_room {
            self.room_open = true;
            self.room_view = room::View::default();
        }
        match menu_cmd {
            Some(InspectorCmd::Compatible(uid)) => *action = Some(Action::SetReference(Some(uid))),
            Some(InspectorCmd::Edit) => edit_cmd = Some(EditCmd::Start),
            Some(InspectorCmd::MusicBrainz) => {
                if let Some(p) = selected_path.clone() {
                    self.mb_lookup(p);
                }
            }
            None => {}
        }
        if let (Some(c), Some(p)) = (edit_cmd, selected_path) {
            self.edit_command(c, p);
        }
    }

    /// Looks the song up on MusicBrainz (plugin) and offers the matches above the edit form.
    fn mb_lookup(&mut self, path: PathBuf) {
        if self.meta_edit.as_ref().map(|e| &e.path) != Some(&path) {
            self.edit_command(EditCmd::Start, path.clone());
        }
        let row = self.tabs.iter().flat_map(|t| t.rows.iter()).find(|r| r.path == path);
        let (title, artist, album, dur) = match row.map(|r| &r.state) {
            Some(State::Done(a)) => (a.title.clone(), a.artist.clone(), a.album.clone(), Some(a.duration as f64)),
            _ => (path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(), String::new(), String::new(), None),
        };
        let token = Some(self.settings.mb_token.trim().to_string()).filter(|t| !t.is_empty());
        let (tx, rx) = mpsc::channel();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let client = musicbrainz::Client::new(update::VERSION, token);
            let _ = tx.send(client.search(&title, &artist, &album, dur));
            ctx.request_repaint();
        });
        self.mb = Some(MbState { path, rx: Some(rx), results: Vec::new(), error: None, cover_rx: None });
    }

    fn poll_mb(&mut self) {
        let Some(m) = self.mb.as_mut() else { return };
        if let Some(rx) = &m.rx {
            if let Ok(r) = rx.try_recv() {
                m.rx = None;
                match r {
                    Ok(v) => m.results = v,
                    Err(e) => m.error = Some(e),
                }
            }
        }
        if let Some(rx) = &m.cover_rx {
            if let Ok(r) = rx.try_recv() {
                m.cover_rx = None;
                if let (Some(p), Some(ed)) = (r, self.meta_edit.as_mut()) {
                    ed.cover = tags::Cover::Set(p);
                }
            }
        }
        // The lookup belongs to the edit; it ends with it.
        if self.meta_edit.as_ref().map(|e| &e.path) != Some(&m.path) {
            self.mb = None;
        }
    }

    /// Fills the edit form from a MusicBrainz match (and fetches its cover if the file has none).
    fn mb_apply(&mut self, i: usize) {
        let (Some(m), Some(ed)) = (self.mb.as_mut(), self.meta_edit.as_mut()) else { return };
        let Some(c) = m.results.get(i).cloned() else { return };
        let f = &mut ed.fields;
        f.title = c.title.clone();
        f.artist = c.artist.clone();
        if !c.album.is_empty() {
            f.album = c.album.clone();
        }
        if !c.album_artist.is_empty() {
            f.album_artist = c.album_artist.clone();
        }
        if let Some(y) = c.year {
            f.year = y.to_string();
        }
        if let Some(g) = &c.genre {
            f.genre = g.clone();
        }
        if !ed.has_cover && c.release_id.is_some() {
            let token = Some(self.settings.mb_token.trim().to_string()).filter(|t| !t.is_empty());
            let (tx, rx) = mpsc::channel();
            let ctx = self.ctx.clone();
            std::thread::spawn(move || {
                let client = musicbrainz::Client::new(update::VERSION, token);
                let path = client.cover_for(&c).ok().flatten().and_then(|bytes| {
                    let p = std::env::temp_dir().join(format!("otodori-cover-{}.jpg", c.recording_id));
                    std::fs::write(&p, bytes).ok().map(|_| p)
                });
                let _ = tx.send(path);
                ctx.request_repaint();
            });
            m.cover_rx = Some(rx);
        }
    }

    fn edit_command(&mut self, c: EditCmd, path: PathBuf) {
        match c {
            EditCmd::Start => match tags::read(&path) {
                Ok((fields, has_cover)) => {
                    self.meta_edit = Some(MetaEdit { path, fields, has_cover, cover: tags::Cover::Keep, error: None, saving: None });
                }
                Err(_) => {
                    *self.notice.lock().unwrap_or_else(|e| e.into_inner()) = Some((tr("This file's format can't be edited"), Instant::now()));
                }
            },
            EditCmd::Cancel => self.meta_edit = None,
            EditCmd::PickCover => {
                let picked = rfd::FileDialog::new().set_title(tr("Choose a cover")).add_filter(tr("Image"), &["jpg", "jpeg", "png"]).pick_file();
                if let (Some(img), Some(ed)) = (picked, self.meta_edit.as_mut()) {
                    ed.cover = tags::Cover::Set(img);
                }
            }
            EditCmd::RemoveCover => {
                if let Some(ed) = self.meta_edit.as_mut() {
                    ed.cover = tags::Cover::Remove;
                }
            }
            EditCmd::Save => {
                let Some(ed) = self.meta_edit.as_mut() else { return };
                let (p, f, cover) = (ed.path.clone(), ed.fields.clone(), ed.cover.clone());
                let (tx, rx) = mpsc::channel();
                let ctx = self.ctx.clone();
                std::thread::spawn(move || {
                    let _ = tx.send(tags::write(&p, &f, &cover));
                    ctx.request_repaint();
                });
                ed.saving = Some(rx);
                ed.error = None;
            }
        }
    }

    /// A save that finished: refresh what Otodori shows from the file, or show why it failed.
    fn poll_meta_save(&mut self) {
        let Some(ed) = self.meta_edit.as_mut() else { return };
        let Some(rx) = &ed.saving else { return };
        let Ok(result) = rx.try_recv() else { return };
        ed.saving = None;
        match result {
            Err(e) => ed.error = Some(e),
            Ok(()) => {
                let path = ed.path.clone();
                self.meta_edit = None;
                // Re-read the tags into every row of this file (the analysis itself is unchanged).
                let job = self.id();
                let mut prev: Option<Analysis> = None;
                for row in self.tabs.iter_mut().flat_map(|t| t.rows.iter_mut()).filter(|r| r.path == path) {
                    row.job = job;
                    if let (State::Done(a), None) = (&row.state, &prev) {
                        prev = Some(a.clone());
                    }
                    if let Some((size, mtime)) = file_sig(&row.path) {
                        (row.size, row.mtime) = (size, mtime / 1_000_000_000);
                    }
                }
                if let Some(a) = prev {
                    let _ = self.jobs.send((job, path, JobKind::Tags(Box::new(a))));
                }
                self.art = ArtView::default();
                *self.notice.lock().unwrap_or_else(|e| e.into_inner()) = Some((tr("Saved to the file"), Instant::now()));
            }
        }
    }

    fn tag_editor(&mut self, ctx: &egui::Context) {
        let Some(te) = &mut self.tag_edit else { return };
        let suggestions = self.library.all_tags();
        let pal = theme::pal(ctx.theme() == egui::Theme::Dark);
        let mut save = false;
        let resp = egui::Modal::new(egui::Id::unique("tag-editor")).show(ctx, |ui| {
            ui.set_width(420.0);
            ui.heading(tr("Tags"));
            ui.weak(&te.title);
            ui.add_space(6.0);
            if !te.file_tags.is_empty() {
                ui.horizontal_wrapped(|ui| {
                    ui.weak(tr("From file"));
                    for t in &te.file_tags {
                        chip_tag(ui, &pal, t, false);
                    }
                });
            }
            let r = ui.add(egui::TextEdit::singleline(&mut te.text).desired_width(f32::INFINITY).hint_text(tr("Add tags separated by commas")));
            if !r.has_focus() && te.text.is_empty() {
                r.request_focus();
            }
            if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                save = true;
            }
            let current: Vec<String> = te.text.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
            let others: Vec<&String> = suggestions.iter().filter(|s| !current.contains(s)).collect();
            if !others.is_empty() {
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    ui.weak(tr("Suggestions"));
                    for t in others {
                        if chip_tag(ui, &pal, t, true).clicked() {
                            let mut c = current.clone();
                            c.push(t.clone());
                            te.text = c.join(", ");
                        }
                    }
                });
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button(tr("Save")).clicked() {
                    save = true;
                }
                if ui.button(tr("Cancel")).clicked() {
                    ui.close();
                }
            });
        });
        if save {
            let tags: Vec<String> = te
                .text
                .split([',', '\u{3001}', '\u{ff0c}'])
                .map(analyze::clean_text)
                .filter(|s| !s.is_empty())
                .fold(Vec::new(), |mut v, t| {
                    if !v.contains(&t) {
                        v.push(t);
                    }
                    v
                });
            let path = te.path.clone();
            self.library.update(&path, |m| m.tags = tags);
            self.tag_edit = None;
            self.data_gen += 1;
        } else if resp.should_close() {
            self.tag_edit = None;
        }
    }

    fn apply_settings(&mut self, ctx: &egui::Context) {
        // Cmd/Ctrl +/- zooms too: remember that size as the setting.
        if let Some(applied) = &self.applied {
            let z = ctx.zoom_factor();
            if (applied.zoom - self.settings.zoom).abs() < 1e-6 && (z - applied.zoom).abs() > 1e-3 {
                self.settings.zoom = z;
                if let Some(a) = &mut self.applied {
                    a.zoom = z;
                }
                self.zoom_edit = None;
            }
        }
        if self.applied.as_ref() == Some(&self.settings) {
            return;
        }
        self.data_gen += 1;
        let prev = self.applied.clone();
        i18n::set(self.settings.language.unwrap_or_else(Lang::system));
        theme::set_accent(self.settings.accent);
        if prev.as_ref().map(|p| p.theme) != Some(self.settings.theme) {
            ctx.set_theme(match self.settings.theme {
                ThemeChoice::System => egui::ThemePreference::System,
                ThemeChoice::Dark => egui::ThemePreference::Dark,
                ThemeChoice::Light => egui::ThemePreference::Light,
            });
        }
        if prev.as_ref().map(|p| p.zoom) != Some(self.settings.zoom) {
            ctx.set_zoom_factor(self.settings.zoom);
        }
        if prev.as_ref().is_some_and(|p| !p.advanced) && self.settings.advanced {
            let todo: Vec<(u64, PathBuf)> = self
                .tabs
                .iter()
                .flat_map(|t| t.rows.iter())
                .filter(|r| matches!(&r.state, State::Done(a) if !a.advanced))
                .map(|r| (r.job, r.path.clone()))
                .collect();
            let mut seen = std::collections::HashSet::new();
            for (job, path) in todo {
                if seen.insert(path.clone()) {
                    let _ = self.jobs.send((job, path, JobKind::Full(true)));
                }
            }
        }
        if prev.is_some() {
            write_config("settings.json", &self.settings);
        }
        self.applied = Some(self.settings.clone());
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.cache.save(true);
        self.library.save(true);
        self.save_session(true);
        self.settings.window_size = self.window_size;
        self.settings.inspector_open = self.inspector_open;
        write_config("settings.json", &self.settings);
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let frame_start = Instant::now();
        let ctx = ui.ctx().clone();
        if self.boot_frame(ui, _frame) {
            return;
        }
        if let Some(r) = ctx.input(|i| i.viewport().inner_rect) {
            let s = [r.width().round(), r.height().round()];
            if s[0] >= 640.0 && s[1] >= 320.0 {
                self.window_size = Some(s);
            }
        }
        self.apply_settings(&ctx);

        // Files from background scans.
        let mut scanned = 0;
        while let Ok(msg) = self.scans.try_recv() {
            match msg {
                ScanMsg::Batch { tab, files } => {
                    scanned += files.len();
                    self.add_rows(tab, files);
                }
                ScanMsg::Done { tab } => {
                    if let Some(t) = self.tabs.iter_mut().find(|t| t.id == tab) {
                        t.scanning = t.scanning.saturating_sub(1);
                    }
                    self.data_gen += 1;
                }
            }
            if scanned > 1500 {
                ctx.request_repaint(); // keep the window responsive; pick up the rest next frame
                break;
            }
        }
        if self.tabs.iter().any(|t| t.scanning > 0) {
            ctx.request_repaint_after(Duration::from_millis(150));
        }

        // Results from the workers; a job can have rows in several tabs.
        let mut got_results = false;
        while let Ok((job, result)) = self.results.try_recv() {
            got_results = true;
            // A file that turned out to have no sound (an artwork video) isn't a song: drop it quietly.
            if matches!(&result, Err(e) if e.contains("no audio track")) && self.settings.skip_silent_video {
                for t in &mut self.tabs {
                    t.rows.retain(|r| r.job != job);
                    t.paths = t.rows.iter().map(|r| r.path.clone()).collect();
                }
                got_results = true;
                continue;
            }
            let state = match result {
                Ok(a) => State::Done(a),
                Err(e) => State::Failed(e),
            };
            let mut cached = false;
            for row in self.tabs.iter_mut().flat_map(|t| t.rows.iter_mut()).filter(|r| r.job == job) {
                if let (State::Done(a), false) = (&state, cached) {
                    self.cache.put(&row.path, a.clone(), row.bpm_mult);
                    cached = true;
                }
                row.state = state.clone();
            }
        }
        if got_results {
            self.data_gen += 1;
        }
        self.cache.save(false);
        self.library.save(false);
        self.save_session(false);
        if self.cache.dirty || self.library.dirty {
            ctx.request_repaint_after(Duration::from_secs(2));
        }

        let dropped: Vec<PathBuf> =
            ctx.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).collect());
        if !dropped.is_empty() {
            self.handle_drop(dropped);
        }
        let hovering: Vec<PathBuf> = ctx.input(|i| i.raw.hovered_files.iter().filter_map(|f| f.path.clone()).collect());
        let hovering_any = ctx.input(|i| !i.raw.hovered_files.is_empty());

        self.keyboard(&ctx);
        while let Ok(c) = self.cmd_rx.try_recv() {
            self.command(c, &ctx);
        }
        // The details panel only shows when there's a track to describe.
        if let Some(uid) = self.selected {
            if !self.tabs[self.active].rows.iter().any(|r| r.uid == uid) {
                self.selected = None;
            }
        }

        let mut action: Option<Action> = None;
        let pal = theme::pal(ctx.theme() == egui::Theme::Dark);
        self.refresh_union();
        self.poll_meta_save();
        // Now Playing slides up over the list and back down; once it covers the window, only it is drawn.
        let np_t = ctx.animate_bool_with_time(egui::Id::unique("np-open"), self.show_lyrics && self.player.track.is_some(), 0.38);
        if np_t >= 1.0 && self.show_lyrics && self.player.track.is_some() {
            // Full screen for the music: the window buttons hide, and come back while the pointer
            // is at the top of the window (so the window can still be closed or moved).
            #[cfg(target_os = "macos")]
            {
                let near_top = ctx.input(|i| i.pointer.hover_pos()).is_some_and(|p| p.y - ctx.content_rect().top() < 44.0);
                let hide = !near_top;
                if hide != self.lights_hidden {
                    set_window_buttons_hidden(_frame, hide);
                    self.lights_hidden = hide;
                }
            }
            self.now_playing(ui, 1.0);
            return;
        }
        if np_t > 0.0 && self.player.track.is_some() {
            self.now_playing(ui, np_t);
        }
        self.tick_player(&ctx);
        self.poll_mb();
        #[cfg(target_os = "macos")]
        if self.want_lights_hidden != self.lights_hidden {
            set_window_buttons_hidden(_frame, self.want_lights_hidden);
            self.lights_hidden = self.want_lights_hidden;
        }
        #[cfg(target_os = "macos")]
        {
            // The window buttons' place: in the top bar's row (centred on it) when the sidebar is
            // hidden, otherwise where macOS normally puts them. Re-applied every frame, since macOS
            // lays them out again on resize and focus changes.
            let fullscreen = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
            if !fullscreen {
                // Hidden sidebar: on the top bar's middle (app points scaled by the interface size to
                // window points). Otherwise: on the title bar's middle, as macOS would.
                let zoom = ctx.zoom_factor() as f64;
                let row = (self.settings.sidebar_hover && !self.show_lyrics).then(|| self.toolbar_mid as f64 * zoom);
                if let Some(l) = place_window_buttons(_frame, row) {
                    self.lights = Lights { titlebar: l.titlebar / zoom, right: l.right / zoom, gap: l.gap / zoom };
                }
            }
        }

        if self.tabs[self.active].id != self.shown_list {
            self.shown_list = self.tabs[self.active].id;
            self.picked.clear();
            self.switched_at = Instant::now();
        }
        self.sidebar(ui, &pal);
        let mut new_selection: Option<u64> = None;
        let open_inspector = false;
        let mut deselect = false;
        let selected = self.selected;
        let picked = self.picked.clone();
        let scroll_to = std::mem::take(&mut self.scroll_to_selected);
        let mut click: Option<(u64, usize)> = None;
        // The list sits on a rounded card: beside the sidebar when it's pinned, inset from every
        // edge when the sidebar floats.
        let card_left = if self.settings.sidebar_hover { S2 as i8 } else { 0 };

        // The 3D spatial view of the selected (or playing) song.
        // Opened later in this frame (by the details panel) means no data yet; that's not a reason to close it.
        let room_was_open = self.room_open;
        let room_data: Option<(Vec<spatial::Speaker>, Vec<f32>, String)> = if self.room_open {
            let focus = self
                .selected
                .and_then(|uid| self.tabs[self.active].rows.iter().find(|r| r.uid == uid))
                .or_else(|| self.player.track.as_ref().and_then(|p| self.tabs.iter().flat_map(|t| t.rows.iter()).find(|r| &r.path == p)));
            focus.and_then(|r| match &r.state {
                State::Done(a) => {
                    let layout_name = qparts(&a.quality).channels.to_string();
                    let playing = self.player.track.as_ref() == Some(&r.path);
                    let levels = if playing { self.player.engine.as_ref().map(|e| spatial::perceptual(&e.levels())).unwrap_or_default() } else { Vec::new() };
                    let n = (channel_count(&layout_name).round() as usize).max(levels.len());
                    Some((spatial::layout(n, &layout_name), levels, a.title.clone()))
                }
                _ => None,
            })
        } else {
            None
        };
        let mut room_view = std::mem::take(&mut self.room_view);
        let mut room_closed = false;
        let mut list_rect = egui::Rect::NOTHING;
        let mut toggle_insp = false;
        let mut toolbar_mid_now: Option<f32> = None;
        let lights = self.lights;
        let mut open_settings_tb = false;
        let inspector_on = self.inspector_open;
        let mut play_now: Option<PathBuf> = None;
        let player_on = self.player.track.is_some();
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(pal.chrome).inner_margin(egui::Margin { left: card_left, right: S2 as i8, top: S2 as i8, bottom: S2 as i8 }))
            .show(ui, |ui| {
        let card = ui.max_rect();
        self.inspector(ui, &pal, &mut action);
        if !self.inspector_open && self.art.path.is_some() {
            // Panel closed: drop the cover and stop any motion artwork.
            self.art = ArtView::default();
        }
        // While a track is dragged, a small label follows the pointer.
        if let (Some(p), Some(pos)) = (egui::DragAndDrop::payload::<RowDrag>(&ctx), ctx.pointer_interact_pos()) {
            drag_card(&ctx, &pal, "row-drag", pos + egui::vec2(16.0, 14.0), &p.1, &p.2, p.0.len(), false);
            ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
        }
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(pal.doc).inner_margin(egui::Margin { left: S3 as i8, right: S3 as i8, top: S3 as i8, bottom: 0 }))
            .show(ui, |ui| {
            list_rect = ui.max_rect().expand2(egui::vec2(S3, 0.0));
            // The strip above the list is the title bar: drag moves the window, double-click zooms.
            let band = egui::Rect::from_min_max(ui.max_rect().min - egui::vec2(S3, S3), egui::pos2(ui.max_rect().right() + S3, ui.max_rect().top() + 34.0));
            let strip = ui.interact(band, egui::Id::unique("toolbar-drag"), egui::Sense::click_and_drag());
            if strip.drag_started() {
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
            }
            if strip.double_clicked() {
                let max = ui.ctx().input(|i| i.viewport().maximized.unwrap_or(false));
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Maximized(!max));
            }
            if let Some((speakers, levels, title)) = &room_data {
                list_rect = ui.max_rect().expand2(egui::vec2(12.0, 0.0));
                let style = room::Style { line: pal.faint, dot: pal.text, glow: pal.text, text: pal.text, background: pal.doc };
                let area = ui.max_rect().expand2(egui::vec2(12.0, 10.0));
                let mut child = ui.new_child(egui::UiBuilder::new().max_rect(area));
                room_closed = room::show(&mut child, &mut room_view, speakers, levels, title, &style);
                return;
            }
            // Another list just opened: it fades in.
            let fade = (self.switched_at.elapsed().as_secs_f32() / 0.18).min(1.0);
            if fade < 1.0 {
                ui.multiply_opacity(0.35 + 0.65 * (1.0 - (1.0 - fade).powi(2)));
                ui.ctx().request_repaint();
            }
            let hover_mode = self.settings.sidebar_hover;
            let active = self.active;
            let active_kind = self.tabs[active].kind.clone();
            // Playlists a track can be added to.
            let tab_names: Vec<(usize, String)> = self
                .tabs
                .iter()
                .enumerate()
                .filter(|(i, t)| *i != active && t.kind == Kind::Playlist)
                .map(|(i, t)| (i, t.name.clone()))
                .collect();
            let data_gen = self.data_gen;
            let focus_search = &mut self.focus_search;
            let settings = &mut self.settings;
            let library = &self.library;
            let drag_col = &mut self.drag_col;
            let tab = &mut self.tabs[active];

            if tab.rows.is_empty() {
                ui.vertical_centered(|ui| {
                    ui.add_space((ui.available_height() / 2.0 - 44.0).max(0.0));
                    if let Some(mark) = &self.mark {
                        ui.add(egui::Image::new((mark.id(), egui::vec2(40.0, 40.0))).tint(pal.faint));
                    }
                    ui.add_space(14.0);
                    let msg = if tab.scanning > 0 { tr("Scanning…") } else { tr("Drop music here") };
                    ui.label(RichText::new(msg).size(14.0).color(pal.muted));
                });
                return;
            }

            // ---- filter bar
            // Tags in this tab, most used first.
            let tab_tags: Vec<(String, usize)> = match &tab.tag_cache {
                Some((g, v)) if *g == data_gen => v.clone(),
                _ => {
                    let mut counts: HashMap<String, usize> = HashMap::new();
                    for row in &tab.rows {
                        let user = library.get(&row.path);
                        let mut seen_here: Vec<String> = user.tags.clone();
                        if let State::Done(a) = &row.state {
                            for t in &a.tags {
                                if !seen_here.contains(t) {
                                    seen_here.push(t.clone());
                                }
                            }
                        }
                        for t in seen_here {
                            *counts.entry(t).or_default() += 1;
                        }
                    }
                    let mut v: Vec<(String, usize)> = counts.into_iter().collect();
                    v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| fold(&a.0).cmp(&fold(&b.0))));
                    tab.tag_cache = Some((data_gen, v.clone()));
                    v
                }
            };
            tab.tag_filter.retain(|t| tab_tags.iter().any(|(n, _)| n == t));
            // The key picker decides which Camelot keys pass.
            tab.key_filter = match tab.key_pick {
                None => Vec::new(),
                Some(t) => {
                    let (n, l) = camelot(t, tab.key_minor);
                    let mut keys = vec![(n, l)];
                    if tab.key_compat {
                        let other = if l == 'A' { 'B' } else { 'A' };
                        keys.extend([((n % 12) + 1, l), ((n + 10) % 12 + 1, l), (n, other)]);
                    }
                    keys
                }
            };
            ui.horizontal(|ui| {
                // Controls in a group sit S2 apart; groups (sidebar · search · filters) S4 apart.
                ui.spacing_mut().item_spacing.x = S2;
                // The first control lines up with the table's text, not the row edge.
                ui.add_space((CELL_PAD - S2).max(0.0));
                if hover_mode && cfg!(target_os = "macos") && !ui.ctx().input(|i| i.viewport().fullscreen.unwrap_or(false)) {
                    // Clear the window buttons, then leave the gap macOS puts between them, doubled.
                    let clear = lights.right as f32 + 2.0 * lights.gap as f32;
                    ui.add_space((clear - (ui.cursor().left() - ui.ctx().content_rect().left())).max(0.0));
                }
                if side_toggle(ui, &pal, !hover_mode).on_hover_text(if hover_mode { tr("Keep the sidebar open") } else { tr("Hide the sidebar") }).clicked() {
                    settings.sidebar_hover = !settings.sidebar_hover;
                }
                // The search box gives up width before the filters start to crowd.
                let filtering = tab.bpm_lo > 0.0 || tab.bpm_hi > 0.0 || tab.key_pick.is_some() || tab.star_only || tab.min_rating > 0 || !tab.tag_filter.is_empty() || tab.speed != 0.0 || !tab.search.is_empty();
                let search_w = (ui.available_width() - if filtering { 700.0 } else { 560.0 }).clamp(120.0, 260.0);
                search_field(ui, &pal, &mut tab.search, focus_search, search_w);
                toolbar_mid_now = Some(ui.min_rect().center().y);
                ui.add_space(S4 - S2);
                let mut any_active = false;

                // BPM: one tempo or a range
                let bpm_set = tab.bpm_lo > 0.0 || tab.bpm_hi > 0.0;
                let bpm_label = match (tab.bpm_exact, tab.bpm_lo > 0.0, tab.bpm_hi > 0.0) {
                    (true, true, _) => format!("{:.0} BPM", tab.bpm_lo),
                    (false, true, true) => format!("{:.0}–{:.0} BPM", tab.bpm_lo, tab.bpm_hi),
                    (false, true, false) => format!("≥ {:.0} BPM", tab.bpm_lo),
                    (false, false, true) => format!("≤ {:.0} BPM", tab.bpm_hi),
                    _ => "BPM".to_string(),
                };
                any_active |= bpm_set;
                let mut clear = false;
                chip(ui, &pal, &bpm_label, bpm_set, &mut clear, |ui| {
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.radio_value(&mut tab.bpm_exact, true, tr("Exact"));
                            ui.radio_value(&mut tab.bpm_exact, false, tr("Range"));
                        });
                        ui.add_space(12.0);
                        let num = |ui: &mut egui::Ui, v: &mut f32| {
                            ui.add_sized([56.0, 24.0], egui::DragValue::new(v).range(0.0..=300.0).speed(0.5).custom_formatter(|v, _| if v <= 0.0 { String::new() } else { format!("{v:.0}") }));
                        };
                        if tab.bpm_exact {
                            num(ui, &mut tab.bpm_lo);
                            tab.bpm_hi = tab.bpm_lo;
                        } else {
                            num(ui, &mut tab.bpm_lo);
                            ui.label(RichText::new("–").color(pal.muted));
                            num(ui, &mut tab.bpm_hi);
                        }
                    });
                    popover_footer(ui, &pal, bpm_set, || {
                        tab.bpm_lo = 0.0;
                        tab.bpm_hi = 0.0;
                    });
                });
                if clear {
                    tab.bpm_lo = 0.0;
                    tab.bpm_hi = 0.0;
                }

                // Key: piano layout, major/minor, optional harmonic neighbours
                let key_label = match tab.key_pick {
                    None => tr("Key").to_string(),
                    Some(t) => {
                        let mut s = format!("{} · {}", settings.key_name(t, tab.key_minor), settings.wheel(t, tab.key_minor));
                        if tab.key_compat {
                            s.push_str(" +");
                        }
                        s
                    }
                };
                any_active |= tab.key_pick.is_some();
                let mut clear = false;
                chip(ui, &pal, &key_label, tab.key_pick.is_some(), &mut clear, |ui| {
                    ui.set_width(268.0);
                    ui.horizontal(|ui| {
                        let w = (ui.available_width() - 6.0) / 2.0;
                        if ui.add_sized([w, 26.0], egui::Button::selectable(!tab.key_sharps, tr("Flat keys"))).clicked() {
                            tab.key_sharps = false;
                        }
                        if ui.add_sized([w, 26.0], egui::Button::selectable(tab.key_sharps, tr("Sharp keys"))).clicked() {
                            tab.key_sharps = true;
                        }
                    });
                    ui.add_space(8.0);
                    const FLAT: [&str; 12] = ["C", "Db", "D", "Eb", "E", "F", "Gb", "G", "Ab", "A", "Bb", "B"];
                    const SHARP: [&str; 12] = ["C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B"];
                    let names = if tab.key_sharps { SHARP } else { FLAT };
                    let key_btn = |ui: &mut egui::Ui, t: u8, pick: &mut Option<u8>| {
                        let on = *pick == Some(t);
                        if ui.add_sized([34.0, 28.0], egui::Button::selectable(on, names[t as usize])).clicked() {
                            *pick = if on { None } else { Some(t) };
                        }
                    };
                    // Black keys sit between the white ones, as on a piano.
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        ui.add_space(19.0);
                        for t in [1u8, 3] {
                            key_btn(ui, t, &mut tab.key_pick);
                        }
                        ui.add_space(38.0);
                        for t in [6u8, 8, 10] {
                            key_btn(ui, t, &mut tab.key_pick);
                        }
                    });
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        for t in [0u8, 2, 4, 5, 7, 9, 11] {
                            key_btn(ui, t, &mut tab.key_pick);
                        }
                    });
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        let w = (ui.available_width() - 6.0) / 2.0;
                        if ui.add_sized([w, 26.0], egui::Button::selectable(!tab.key_minor, tr("Major"))).clicked() {
                            tab.key_minor = false;
                        }
                        if ui.add_sized([w, 26.0], egui::Button::selectable(tab.key_minor, tr("Minor"))).clicked() {
                            tab.key_minor = true;
                        }
                    });
                    ui.add_space(6.0);
                    ui.checkbox(&mut tab.key_compat, tr("Include compatible keys"));
                    let set = tab.key_pick.is_some();
                    popover_footer(ui, &pal, set, || tab.key_pick = None);
                });
                if clear {
                    tab.key_pick = None;
                }

                // Rating / starred
                let rating_label = match (tab.star_only, tab.min_rating) {
                    (true, 0) => format!("★ {}", tr("Starred")),
                    (_, 0) => tr("Rating").to_string(),
                    (s, r) => format!("{}{}+", if s { "★ · " } else { "" }, "★".repeat(r as usize)),
                };
                let rating_set = tab.star_only || tab.min_rating > 0;
                any_active |= rating_set;
                let mut clear = false;
                chip(ui, &pal, &rating_label, rating_set, &mut clear, |ui| {
                    ui.checkbox(&mut tab.star_only, tr("Starred"));
                    ui.add_space(4.0);
                    ui.radio_value(&mut tab.min_rating, 0, tr("Any rating"));
                    for r in 1..=5u8 {
                        ui.radio_value(&mut tab.min_rating, r, format!("{}+", "★".repeat(r as usize)));
                    }
                    popover_footer(ui, &pal, rating_set, || {
                        tab.star_only = false;
                        tab.min_rating = 0;
                    });
                });
                if clear {
                    tab.star_only = false;
                    tab.min_rating = 0;
                }

                // Tags
                let tag_label = match tab.tag_filter.len() {
                    0 => tr("Tags").to_string(),
                    1 => tab.tag_filter[0].clone(),
                    n => format!("{} ({n})", tr("Tags")),
                };
                any_active |= !tab.tag_filter.is_empty();
                let mut clear = false;
                chip(ui, &pal, &tag_label, !tab.tag_filter.is_empty(), &mut clear, |ui| {
                    // A search box over a short scrolling list, most-used tags first, with counts.
                    ui.set_width(260.0);
                    if tab_tags.is_empty() {
                        ui.label(RichText::new(tr("No tags yet")).color(pal.faint));
                    } else {
                        ui.add(egui::TextEdit::singleline(&mut tab.tag_query).hint_text(tr("Search tags")).desired_width(f32::INFINITY).margin(egui::Margin::symmetric(8, 5)));
                        ui.add_space(6.0);
                        let q = fold(tab.tag_query.trim());
                        egui::ScrollArea::vertical().max_height(260.0).auto_shrink([false, true]).show(ui, |ui| {
                            let mut shown = 0;
                            for (t, n) in tab_tags.iter().filter(|(t, _)| q.is_empty() || fold(t).contains(&q)) {
                                let mut on = tab.tag_filter.contains(t);
                                ui.horizontal(|ui| {
                                    if ui.checkbox(&mut on, RichText::new(t).size(12.5)).changed() {
                                        if on { tab.tag_filter.push(t.clone()) } else { tab.tag_filter.retain(|x| x != t) }
                                    }
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                        ui.label(RichText::new(n.to_string()).size(11.5).color(pal.faint));
                                    });
                                });
                                shown += 1;
                            }
                            if shown == 0 {
                                ui.label(RichText::new(tr("No matching tags")).color(pal.faint));
                            }
                        });
                    }
                    let set = !tab.tag_filter.is_empty();
                    popover_footer(ui, &pal, set, || tab.tag_filter.clear());
                });
                if clear {
                    tab.tag_filter.clear();
                }

                // Speed preview
                let speed_label = if tab.speed != 0.0 { format!("{} {:+.1}%", tr("Speed"), tab.speed) } else { tr("Speed").to_string() };
                any_active |= tab.speed != 0.0;
                let mut clear = false;
                chip(ui, &pal, &speed_label, tab.speed != 0.0, &mut clear, |ui| {
                    ui.label(RichText::new(tr("Preview tempo and key at a different playback speed")).color(pal.muted).size(11.5));
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.add_sized([72.0, 24.0], egui::DragValue::new(&mut tab.speed).range(-50.0..=100.0).speed(0.1).fixed_decimals(1).suffix(" %"));
                        if tab.speed != 0.0 && !tab.key_lock {
                            let st = 12.0 * (1.0 + tab.speed / 100.0).log2();
                            ui.label(RichText::new(format!("{st:+.2} st")).color(pal.muted));
                        }
                    });
                    ui.add_space(4.0);
                    ui.checkbox(&mut tab.key_lock, tr("Key lock")).on_hover_text(tr("Keep the original key when changing speed"));
                    let set = tab.speed != 0.0;
                    popover_footer(ui, &pal, set, || tab.speed = 0.0);
                });
                if clear {
                    tab.speed = 0.0;
                }

                if any_active {
                    ui.add_space(4.0);
                    let r = ui.add(egui::Label::new(RichText::new(tr("Clear all filters")).size(12.5).color(pal.muted)).sense(egui::Sense::click()));
                    if r.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                        tab.bpm_lo = 0.0;
                        tab.bpm_hi = 0.0;
                        tab.key_pick = None;
                        tab.star_only = false;
                        tab.min_rating = 0;
                        tab.tag_filter.clear();
                        tab.speed = 0.0;
                        tab.search.clear();
                    }
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = S1;
                    if gear_button(ui).on_hover_text(tr("Settings")).clicked() {
                        open_settings_tb = true;
                    }
                    if sidebar_button(ui, &pal, inspector_on).on_hover_text(tr("Details")).clicked() {
                        toggle_insp = true;
                    }
                    let mut never = false;
                    chip_aligned(ui, &pal, "", false, &mut never, egui::RectAlign::BOTTOM_END, |ui| {
                        ui.label(RichText::new(tr("Columns")).size(11.0).color(pal.faint));
                        ui.add_space(4.0);
                        let mut cols = settings.visible();
                        for (col, _, id, _, _) in COLS {
                            if id.is_empty() {
                                continue;
                            }
                            let mut on = cols.contains(&col);
                            if ui.checkbox(&mut on, header_name(col, settings)).changed() {
                                if on {
                                    cols.push(col);
                                } else if cols.len() > 1 {
                                    cols.retain(|c| *c != col);
                                }
                                settings.set_visible(&cols);
                            }
                        }
                    });

                });
            });
            ui.add_space(8.0);

            // ---- reference (match)
            let ref_eff = tab.reference.and_then(|uid| {
                let row = tab.rows.iter().find(|r| r.uid == uid)?;
                match &row.state {
                    State::Done(a) => Some((eff(row, a, tab.speed, tab.key_lock, settings), a.title.clone(), a.artist.clone())),
                    _ => None,
                }
            });
            if ref_eff.is_none() {
                tab.reference = None;
            }

            // ---- filter + sort (rebuilt only when an input changes)
            let view_key = {
                use std::hash::{Hash, Hasher};
                let mut h = std::collections::hash_map::DefaultHasher::new();
                data_gen.hash(&mut h);
                tab.search.hash(&mut h);
                (tab.bpm_lo.to_bits(), tab.bpm_hi.to_bits(), tab.speed.to_bits(), tab.tolerance.to_bits()).hash(&mut h);
                (tab.star_only, tab.min_rating, &tab.tag_filter, &tab.key_filter, tab.key_lock, tab.reference, tab.half_double, tab.key_match, tab.bpm_exact).hash(&mut h);
                tab.sort.map(|(c, a)| (c as u8, a)).hash(&mut h);
                settings.group_versions.hash(&mut h);
                h.finish()
            };
            let cached = match tab.view.take() {
                // Reuse only if it still fits the rows (never index past a removed row).
                Some((k, v)) if k == view_key && v.iter().all(|it| it.idx < tab.rows.len()) => Some(v),
                _ => None,
            };
            let items: Vec<Item> = if let Some(v) = cached { v } else {
            let needle = fold(tab.search.trim());
            let mut items: Vec<Item> = Vec::new();
            for (idx, row) in tab.rows.iter().enumerate() {
                let user = library.get(&row.path);
                let (e, m, file_rating, file_tags) = match &row.state {
                    State::Done(a) => {
                        let e = eff(row, a, tab.speed, tab.key_lock, settings);
                        let m = ref_eff.as_ref().map(|(r, _, _)| match_to(r, &e, tab.half_double, tab.key_lock));
                        (Some(e), m, a.rating, a.tags.as_slice())
                    }
                    _ => (None, None, None, &[][..]),
                };
                let (rating, from_file) = if user.rating > 0 { (user.rating, false) } else { (file_rating.unwrap_or(0), file_rating.is_some()) };
                let is_ref = tab.reference == Some(row.uid);
                if !needle.is_empty() {
                    let mut hay = row.name.clone();
                    if let (State::Done(a), Some(e)) = (&row.state, &e) {
                        hay.push_str(&format!(
                            "\n{}\n{}\n{}\n{}\n{}\n{}\n{}",
                            a.title, a.artist, a.album, settings.key_name(e.tonic, e.minor), settings.wheel(e.tonic, e.minor), a.tier, a.quality
                        ));
                    }
                    for t in user.tags.iter().chain(file_tags) {
                        hay.push('\n');
                        hay.push_str(t);
                    }
                    if !fold(&hay).contains(&needle) {
                        continue;
                    }
                }
                if tab.star_only && !user.star {
                    continue;
                }
                if tab.min_rating > 0 && rating < tab.min_rating {
                    continue;
                }
                if !tab.tag_filter.iter().all(|t| user.tags.contains(t) || file_tags.contains(t)) {
                    continue;
                }
                if !tab.key_filter.is_empty() {
                    let Some(e) = &e else { continue };
                    if !tab.key_filter.contains(&camelot(e.tonic, e.minor)) {
                        continue;
                    }
                }
                if tab.bpm_lo > 0.0 || tab.bpm_hi > 0.0 {
                    let Some(e) = &e else { continue };
                    // An exact tempo matches within half a beat per minute.
                    let slack = if tab.bpm_exact { 0.5 } else { 0.05 };
                    if (tab.bpm_lo > 0.0 && e.bpm < tab.bpm_lo - slack) || (tab.bpm_hi > 0.0 && e.bpm > tab.bpm_hi + slack) {
                        continue;
                    }
                }
                if ref_eff.is_some() && !is_ref {
                    let Some(m) = &m else { continue };
                    if m.pct.abs() > tab.tolerance + 0.005 || (tab.key_match && !m.compatible) {
                        continue;
                    }
                }
                items.push(Item { idx, versions: Vec::new(), eff: e, m, user, rating, file_rating: from_file });
            }
            if settings.group_versions {
                items = group_versions(items, &tab.rows);
            }
            match tab.sort {
                Some((col, asc)) => {
                    let mut keyed: Vec<(Option<SortVal>, Item)> =
                        items.into_iter().map(|it| (sort_val(col, &tab.rows[it.idx], &it), it)).collect();
                    keyed.sort_by(|(a, _), (b, _)| match (a, b) {
                        (None, None) => Ordering::Equal,
                        (None, _) => Ordering::Greater, // empty values always last
                        (_, None) => Ordering::Less,
                        (Some(a), Some(b)) => {
                            let o = match (a, b) {
                                (SortVal::Num(x), SortVal::Num(y)) => x.partial_cmp(y).unwrap_or(Ordering::Equal),
                                (SortVal::Text(x), SortVal::Text(y)) => x.cmp(y),
                                (SortVal::Nums(x), SortVal::Nums(y)) => {
                                    x.iter().zip(y).map(|(a, b)| a.partial_cmp(b).unwrap_or(Ordering::Equal)).find(|o| o.is_ne()).unwrap_or(Ordering::Equal)
                                }
                                _ => Ordering::Equal,
                            };
                            if asc { o } else { o.reverse() }
                        }
                    });
                    items = keyed.into_iter().map(|(_, it)| it).collect();
                }
                // While matching: the reference first, then the closest tempos.
                // While matching: the reference first, then the best harmonic fit, then the smallest tempo change.
                None if ref_eff.is_some() => items.sort_by(|a, b| {
                    let k = |it: &Item| {
                        if tab.reference == Some(tab.rows[it.idx].uid) {
                            (0u8, -1.0f32)
                        } else {
                            it.m.map_or((9, f32::MAX), |m| (1 + m.relation.rank(), m.pct.abs()))
                        }
                    };
                    let (ka, kb) = (k(a), k(b));
                    ka.0.cmp(&kb.0).then(ka.1.partial_cmp(&kb.1).unwrap_or(Ordering::Equal))
                }),
                None => {}
            }
            items
            };

            if let Some((r, title, artist)) = &ref_eff {
                // The track being mixed from, as a card, with the match controls as chips beside it.
                egui::Frame::new()
                    .fill(pal.raised)
                    .stroke(egui::Stroke::new(1.0, pal.hair))
                    .corner_radius(10.0)
                    .inner_margin(egui::Margin { left: 14, right: 10, top: 10, bottom: 10 })
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.label(RichText::new(tr("Mixing from")).size(11.0).color(pal.faint));
                                ui.add_space(2.0);
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new(title).font(theme::medium(14.0)).color(pal.text));
                                    if !artist.is_empty() {
                                        ui.label(RichText::new(artist).size(13.0).color(pal.muted));
                                    }
                                    ui.add_space(8.0);
                                    for s in [format!("{:.1} BPM", r.bpm), settings.key_name(r.tonic, r.minor).to_string(), settings.wheel(r.tonic, r.minor)] {
                                        ui.label(RichText::new(s).size(12.5).color(pal.text).background_color(pal.hover));
                                    }
                                });
                            });
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                let close = ui.add(egui::Button::new(RichText::new("×").size(15.0).color(pal.muted)).frame(false).min_size(egui::vec2(26.0, 26.0)));
                                if close.on_hover_text(tr("Done")).clicked() {
                                    action = Some(Action::SetReference(None));
                                }
                                if ui.add(egui::Button::new(tr("Open as tab")).min_size(egui::vec2(0.0, 28.0))).clicked() {
                                    action = Some(Action::MatchesToTab(items.iter().filter_map(|it| tab.rows.get(it.idx).map(|r| r.uid)).collect()));
                                }
                                let mut never = false;
                                chip(ui, &pal, &format!("{} ±{:.0}%", tr("Tempo"), tab.tolerance), true, &mut never, |ui| {
                                    ui.label(RichText::new(tr("Largest speed change to allow")).size(11.5).color(pal.muted));
                                    ui.add_space(6.0);
                                    ui.add(egui::Slider::new(&mut tab.tolerance, 1.0..=16.0).step_by(0.5).suffix(" %"));
                                    ui.add_space(6.0);
                                    ui.checkbox(&mut tab.half_double, tr("Half/double time"));
                                });
                                let label = if tab.key_match { tr("Harmonic only") } else { tr("Any key") };
                                let mut never2 = false;
                                chip(ui, &pal, label, tab.key_match, &mut never2, |ui| {
                                    ui.radio_value(&mut tab.key_match, true, tr("Harmonic only"));
                                    ui.radio_value(&mut tab.key_match, false, tr("Any key"));
                                });
                            });
                        });
                    });
                ui.add_space(10.0);
            }
            tab.shown = (items.len(), items.iter().map(|it| tab.rows[it.idx].size).sum());

            // ---- table
            let matching = ref_eff.is_some();
            let mut order: Vec<Col> = settings.visible();
            if matching {
                let at = order.iter().rposition(|c| matches!(c, Col::Bpm | Col::Key | Col::Camelot)).map_or(0, |i| i + 1);
                order.splice(at..at, [Col::Shift, Col::KeyAt]);
            }
            let cols: Vec<(Col, f32)> = order.iter().filter_map(|c| COLS.iter().find(|m| m.0 == *c)).map(|c| (c.0, c.4)).collect();
            let salt: Vec<u8> = cols.iter().map(|c| c.0 as u8).collect();
            let mut header_rects: Vec<(Col, egui::Rect)> = Vec::new();
            let any_errors = tab.rows.iter().any(|r| matches!(r.state, State::Failed(_)));
            let shifted = tab.speed != 0.0;
            let mut sort = tab.sort;
            let mut sort_click: Option<Col> = None;
            let rows = &tab.rows;
            let reference = tab.reference;
            let settings_ro: &Settings = settings;
            let visible_cols = settings_ro.visible();
            // The list ends with a quiet line of counts, as music apps do.
            let footer = {
                let pending = tab.rows.iter().filter(|r| matches!(r.state, State::Pending)).count();
                let total = tab.rows.len();
                let (shown, bytes) = tab.shown;
                let size = fmt_size(bytes);
                if tab.scanning > 0 {
                    tr("Scanning…").to_string()
                } else if pending > 0 {
                    trf("Analyzing {n}…", &[("n", &group_thousands(pending))])
                } else if shown == total {
                    trf("{total} tracks · {size}", &[("total", &group_thousands(total)), ("size", &size)])
                } else {
                    trf("{shown} of {total} tracks · {size}", &[("shown", &group_thousands(shown)), ("total", &group_thousands(total)), ("size", &size)])
                }
            };

            // Clicking the playing title in the player brings its row into view.
            let scroll_row = if scroll_to { selected.and_then(|s| items.iter().position(|it| rows.get(it.idx).is_some_and(|r| r.uid == s))) } else { None };
            // Sideways scrolling works by trackpad/shift-wheel; its bar stays out of sight.
            egui::ScrollArea::horizontal()
                .id_salt("table-h")
                .auto_shrink(false)
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                .show(ui, |ui| {
            // One continuous header strip that fades into the list (no hard line under it).
            let strip = egui::Rect::from_min_size(ui.cursor().min, egui::vec2(ui.available_width(), HEADER_H));
            ui.painter().rect_filled(strip, 0.0, pal.well);
            {
                let fade = egui::Rect::from_min_size(strip.left_bottom(), egui::vec2(strip.width(), 10.0));
                let mut mesh = egui::Mesh::default();
                mesh.colored_vertex(fade.left_top(), pal.well);
                mesh.colored_vertex(fade.right_top(), pal.well);
                mesh.colored_vertex(fade.right_bottom(), Color32::TRANSPARENT);
                mesh.colored_vertex(fade.left_bottom(), Color32::TRANSPARENT);
                mesh.add_triangle(0, 1, 2);
                mesh.add_triangle(0, 2, 3);
                ui.painter().clone().with_layer_id(egui::LayerId::new(egui::Order::Middle, egui::Id::unique("header-fade"))).add(egui::Shape::mesh(mesh));
            }
            ui.visuals_mut().widgets.noninteractive.bg_stroke.color = Color32::TRANSPARENT;
            // Selected rows keep full-strength text; hover is a lighter wash than selection.
            ui.visuals_mut().selection.stroke.color = pal.text;
            ui.visuals_mut().widgets.hovered.bg_fill = pal.hover;
            // Every other row a shade apart, so a row can be followed across a wide table.
            ui.visuals_mut().faint_bg_color = if pal.dark { Color32::from_white_alpha(4) } else { Color32::from_black_alpha(5) };
            // Columns start at their content width; spare room goes to names and paths. Refitted
            // when the window changes size noticeably (a user's drag holds until then).
            let gap = ui.spacing().item_spacing.x;
            let avail = ui.available_width();
            let need: f32 = cols.iter().map(|c| c.1).sum::<f32>() + gap * cols.len().saturating_sub(1) as f32;
            let spare = (avail - need).max(0.0);
            let weights: f32 = cols.iter().map(|c| flex_weight(c.0)).sum();
            let widths: Vec<f32> = cols.iter().map(|c| if weights > 0.0 { c.1 + spare * flex_weight(c.0) / weights } else { c.1 }).collect();
            let bucket = (avail / 160.0).round() as u32;
            let mut table = TableBuilder::new(ui)
                .id_salt(("tracks", salt, 2u8, bucket))
                .striped(settings_ro.striped_rows)
                .resizable(true)
                .sense(egui::Sense::click_and_drag())
                .cell_layout(egui::Layout::left_to_right(egui::Align::Center));
            if let Some(r) = scroll_row {
                table = table.scroll_to_row(r, Some(egui::Align::Center));
            }
            for (i, c) in cols.iter().enumerate() {
                table = table.column(if i + 1 == cols.len() {
                    Column::remainder().at_least(80.0).clip(true)
                } else if c.0 == Col::Star {
                    Column::exact(c.1)
                } else {
                    Column::initial(widths[i].round()).at_least(36.0).clip(true)
                });
            }
            table
                .header(HEADER_H, |mut header| {
                    let last = cols.len().saturating_sub(1);
                    for (ci, (col, _)) in cols.iter().enumerate() {
                        let (rect, _) = header.col(|ui| {
                            if ci < last {
                                let r = ui.max_rect();
                                ui.painter().vline(r.right() + gap / 2.0, r.y_range().shrink(9.0), egui::Stroke::new(1.0, pal.hair));
                            }
                            padded(ui, *col, |ui| header_label(ui, *col, sort, settings_ro, &pal, &visible_cols, drag_col, &mut sort_click));
                        });
                        header_rects.push((*col, rect));
                    }
                })
                .body(|body| {
                    // A footer row with the counts; with the player showing it's tall enough to scroll clear of it.
                    let footer_h = if player_on { 44.0 + 84.0 } else { 44.0 };
                    let heights = std::iter::repeat_n(ROW_H, items.len()).chain(std::iter::once(footer_h));
                    body.heterogeneous_rows(heights, |mut trow| {
                        if trow.index() >= items.len() {
                            trow.set_hovered(false);
                            trow.set_selected(false);
                            for (ci, _) in cols.iter().enumerate() {
                                trow.col(|ui| {
                                    if ci == 0 {
                                        let r = ui.max_rect();
                                        ui.painter().text(egui::pos2(r.left() + CELL_PAD, r.top() + 22.0), egui::Align2::LEFT_CENTER, &footer, egui::FontId::proportional(12.0), pal.faint);
                                    }
                                });
                            }
                            return;
                        }
                        let item = &items[trow.index()];
                        let row = &rows[item.idx];
                        trow.set_selected(reference == Some(row.uid) || selected == Some(row.uid) || picked.contains(&row.uid));
                        let mut clickable: Vec<egui::Response> = Vec::new();
                        for (col, _) in &cols {
                            trow.col(|ui| {
                                padded(ui, *col, |ui| cell(ui, *col, row, item, shifted, settings_ro, &pal, &mut clickable, &mut action));
                            });
                        }
                        let resp = trow.response();
                        if resp.clicked() || clickable.iter().any(|r| r.clicked()) {
                            click = Some((row.uid, trow.index()));
                        }
                        if resp.drag_started() {
                            // Drag a track onto a playlist in the sidebar.
                            let title = match &row.state {
                                State::Done(a) => a.title.clone(),
                                _ => row.name.clone(),
                            };
                            // Dragging one of several picked rows takes them all.
                            let paths: Vec<PathBuf> = if picked.len() > 1 && picked.contains(&row.uid) {
                                items.iter().filter_map(|it| rows.get(it.idx)).filter(|r| picked.contains(&r.uid)).map(|r| r.path.clone()).collect()
                            } else {
                                vec![row.path.clone()]
                            };
                            let artist = if let State::Done(a) = &row.state { a.artist.clone() } else { String::new() };
                            let (label, sub) = if paths.len() > 1 { (trf("{n} tracks", &[("n", &paths.len().to_string())]), title) } else { (title, artist) };
                            egui::DragAndDrop::set_payload(&resp.ctx, RowDrag(paths, label, sub));
                        }
                        if resp.double_clicked() {
                            // Double-click plays, as in a music app.
                            new_selection = Some(row.uid);
                            play_now = Some(row.path.clone());
                        }
                        trow.response().context_menu(|ui| row_menu(ui, row, item, reference, any_errors, &tab_names, &active_kind, settings_ro, &mut action));
                        for c in &clickable {
                            c.context_menu(|ui| row_menu(ui, row, item, reference, any_errors, &tab_names, &active_kind, settings_ro, &mut action));
                        }
                    });
                });
            });
            tab.sort = sort;
            if let Some(col) = sort_click {
                sort = match sort {
                    Some((c, true)) if c == col => Some((col, false)),
                    Some((c, false)) if c == col => None,
                    _ => Some((col, true)),
                };
            }
            tab.sort = sort;
            tab.view = Some((view_key, items));
            let rest = ui.available_rect_before_wrap();
            if rest.height() > 4.0 && ui.interact(rest, egui::Id::unique("table-empty"), egui::Sense::click()).clicked() {
                deselect = true;
            }

            // ---- drag a header onto another to reorder the columns
            if let Some(dragged) = *drag_col {
                let mut cols_vis = settings.visible();
                let pos = ctx.input(|i| i.pointer.latest_pos());
                let target = pos.and_then(|p| header_rects.iter().find(|(c, r)| r.x_range().contains(p.x) && cols_vis.contains(c)).copied());
                ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
                if let (Some(p), Some((tcol, rect))) = (pos, target) {
                    let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Tooltip, egui::Id::unique("col-drag")));
                    let from = cols_vis.iter().position(|c| *c == dragged).unwrap_or(0);
                    let to = cols_vis.iter().position(|c| *c == tcol).unwrap_or(0);
                    if tcol != dragged {
                        let x = if to > from { rect.right() + 4.0 } else { rect.left() - 4.0 };
                        painter.vline(x, rect.y_range().expand(2.0), egui::Stroke::new(2.0, theme::accent(&pal)));
                    }
                    // A card of the header, gliding along the header row with the pointer.
                    let name = header_name(dragged, settings);
                    drag_card(&ctx, &pal, "col-drag", egui::pos2(p.x, rect.center().y), name, "", 1, true);
                }
                if !ctx.input(|i| i.pointer.primary_down()) {
                    if let Some((tcol, _)) = target {
                        let from = cols_vis.iter().position(|c| *c == dragged);
                        let to = cols_vis.iter().position(|c| *c == tcol);
                        if let (Some(from), Some(to)) = (from, to) {
                            if from != to {
                                let c = cols_vis.remove(from);
                                cols_vis.insert(to, c);
                                settings.set_visible(&cols_vis);
                            }
                        }
                    }
                    *drag_col = None;
                }
            }
        });
        round_corners(ui, card, 10.0, pal.chrome, pal.hair);
            });
        if let Some(p) = play_now {
            self.play(p);
        }
        self.room_view = room_view;
        if room_closed || (room_was_open && room_data.is_none()) {
            self.room_open = false;
        }

        if toggle_insp {
            self.inspector_open = !self.inspector_open;
        }
        if let Some(m) = toolbar_mid_now {
            self.toolbar_mid = m;
        }
        if open_settings_tb {
            self.show_settings = true;
            self.settings_shown = false;
        }
        self.player_bar(&ctx, &pal, list_rect);
        if list_rect != egui::Rect::NOTHING {
            // Counts and progress float at the list's bottom-left (above the player when it shows).
            // Notices, updates and the crash note appear as a small toast; counts live at the list's end.
            let has_notice = self.notice.lock().unwrap_or_else(|e| e.into_inner()).is_some_and(|(_, at)| at.elapsed() < Duration::from_secs(6));
            let upd = self.update_state();
            let has_update = matches!(upd, UpdState::Installed(_) | UpdState::Downloading(_)) || matches!(&upd, UpdState::Available(r) if r.asset.is_some());
            if has_notice || has_update || self.crash.is_some() {
                let lift = if self.player.track.is_some() { 84.0 } else { 0.0 };
                let w = 520.0f32.min(list_rect.width() - 40.0);
                let slot = egui::Rect::from_center_size(egui::pos2(list_rect.center().x, list_rect.bottom() - 26.0 - lift), egui::vec2(w, 30.0));
                ui.painter().clone().with_layer_id(egui::LayerId::new(egui::Order::Middle, egui::Id::unique("status-line"))).rect_filled(slot, 15.0, pal.raised);
                self.status_inline(ui, &pal, slot.shrink2(egui::vec2(14.0, 0.0)));
            }
        }

        if let Some(uid) = new_selection {
            // Clicking the selected row again clears the selection.
            self.selected = if self.selected == Some(uid) && !open_inspector { None } else { Some(uid) };
        }
        if let Some((uid, pos)) = click {
            // ⌘-click adds or removes one row; ⇧-click picks the run from the anchor; a plain click picks one.
            let mods = ctx.input(|i| i.modifiers);
            let order = self.view_order();
            if mods.command {
                if self.picked.is_empty() {
                    if let Some(s) = self.selected {
                        self.picked.insert(s);
                    }
                }
                if !self.picked.remove(&uid) {
                    self.picked.insert(uid);
                }
                self.selected = Some(uid);
            } else if mods.shift && !order.is_empty() {
                let anchor = self.selected.and_then(|s| order.iter().position(|u| *u == s)).unwrap_or(pos);
                let (a, b) = (anchor.min(pos), anchor.max(pos).min(order.len() - 1));
                self.picked = order[a..=b].iter().copied().collect();
                if self.selected.is_none() {
                    self.selected = Some(uid);
                }
            } else {
                self.picked.clear();
                self.selected = if self.selected == Some(uid) { None } else { Some(uid) };
            }
        }
        if self.selected.is_none() && std::env::var_os("OTODORI_PROFILE").is_some() {
            self.selected = self.tabs[self.active].rows.first().map(|r| r.uid);
            // Screenshots of the mixing view and the report window.
            if std::env::var_os("OTODORI_MATCH").is_some() {
                let t = &mut self.tabs[self.active];
                t.reference = t.rows.iter().find(|r| matches!(r.state, State::Done(_))).map(|r| r.uid);
                t.key_match = false;
                t.tolerance = 12.0;
            }
            if let Some(title) = std::env::var_os("OTODORI_EDIT") {
                // Screenshot/test hook: open the editor; with a title, also save it.
                if let Some(path) = self.selected.and_then(|u| self.tabs[self.active].rows.iter().find(|r| r.uid == u)).map(|r| r.path.clone()) {
                    self.edit_command(EditCmd::Start, path.clone());
                    let title = title.to_string_lossy().into_owned();
                    if title != "1" {
                        if let Some(ed) = self.meta_edit.as_mut() {
                            ed.fields.title = title;
                            ed.fields.bpm = "128".into();
                        }
                        self.edit_command(EditCmd::Save, path);
                    }
                }
            }
            if std::env::var_os("OTODORI_PLAY").is_some() {
                if let Some(p) = self.selected.and_then(|u| self.tabs[self.active].rows.iter().find(|r| r.uid == u)).map(|r| r.path.clone()) {
                    self.player.volume = 0.08;
                    self.play(p);
                    self.show_lyrics = std::env::var_os("OTODORI_LYRICS").is_some();
                    self.player.compact = std::env::var_os("OTODORI_COMPACT").is_some();
                    if let (Some(s), Some(e)) = (std::env::var("OTODORI_SEEK").ok().and_then(|s| s.parse::<f64>().ok()), self.player.engine.as_mut()) {
                        e.seek(s);
                    }
                }
            }
            if std::env::var_os("OTODORI_REPORT").is_some() && self.report.is_none() {
                self.report = Some(ReportForm { message: String::new(), include_crash: false, state: ReportState::Editing, focused: false });
            }
        }
        if open_inspector {
            self.inspector_open = true;
        }
        if deselect {
            self.selected = None;
        }
        if let Some(a) = action {
            self.apply(a);
        }
        self.settings_window(&ctx);
        self.report_window(&ctx);
        self.tag_editor(&ctx);

        if hovering_any {
            let rect = ctx.content_rect();
            let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("drop")));
            painter.rect_filled(rect, 0.0, Color32::from_black_alpha(170));
            let folders: Vec<String> = hovering.iter().filter(|p| p.is_dir()).filter_map(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).collect();
            let msg = match folders.len() {
                0 => trf("Add to “{tab}”", &[("tab", &self.tabs[self.active].name)]),
                1 => trf("Open “{name}”", &[("name", &analyze::clean_text(&folders[0]))]),
                n => trf("Open {n} folders", &[("n", &n.to_string())]),
            };
            painter.text(rect.center(), egui::Align2::CENTER_CENTER, msg, egui::FontId::proportional(26.0), Color32::WHITE);
        }
        // OTODORI_PROFILE=1 prints the slowest frame each second (for performance testing).
        if std::env::var_os("OTODORI_PROFILE").is_some() {
            let ms = frame_start.elapsed().as_secs_f32() * 1000.0;
            let (worst, since) = &mut self.profile;
            *worst = worst.max(ms);
            if since.elapsed() > Duration::from_secs(1) {
                let rows: usize = self.tabs.iter().map(|t| t.rows.len()).sum();
                let pending: usize = self.tabs.iter().flat_map(|t| &t.rows).filter(|r| matches!(r.state, State::Pending)).count();
                eprintln!("slowest frame {:.1} ms · {rows} rows · {pending} pending", *worst);
                *worst = 0.0;
                *since = Instant::now();
            }
        }
    }
}

/// The search box: a 30 px pill with the icon at its start and a round clear button once there's
/// text (Splice's search field, in our colours).
fn search_field(ui: &mut egui::Ui, pal: &theme::Pal, text: &mut String, focus: &mut bool, width: f32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 30.0), egui::Sense::hover());
    ui.painter().rect_filled(rect, 15.0, ui.visuals().extreme_bg_color);
    let icon = egui::pos2(rect.left() + 18.0, rect.center().y);
    ui.painter().circle_stroke(icon - egui::vec2(1.0, 1.0), 4.8, egui::Stroke::new(1.4, pal.muted));
    ui.painter().line_segment([icon + egui::vec2(2.6, 2.6), icon + egui::vec2(5.6, 5.6)], egui::Stroke::new(1.4, pal.muted));
    let field = egui::Rect::from_min_max(egui::pos2(rect.left() + 32.0, rect.top()), egui::pos2(rect.right() - 30.0, rect.bottom()));
    // A child area, so the field doesn't move the toolbar's own cursor.
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(field).layout(egui::Layout::left_to_right(egui::Align::Center)));
    let r = child.add_sized(
        field.size(),
        egui::TextEdit::singleline(text)
            .hint_text(RichText::new(tr("Search")).color(pal.faint))
            .frame(egui::Frame::NONE)
            .font(egui::FontId::proportional(13.5))
            .align(egui::Align2::LEFT_CENTER)
            .margin(egui::Margin::symmetric(2, 0)),
    );
    if std::mem::take(focus) {
        r.request_focus();
    }
    if !text.is_empty() {
        let c = egui::pos2(rect.right() - 16.0, rect.center().y);
        let hit = ui.interact(egui::Rect::from_center_size(c, egui::vec2(20.0, 20.0)), egui::Id::unique("search-clear"), egui::Sense::click());
        ui.painter().circle_filled(c, 8.0, if hit.hovered() { pal.muted } else { pal.faint });
        let x = egui::Stroke::new(1.4, ui.visuals().extreme_bg_color);
        ui.painter().line_segment([c - egui::vec2(3.0, 3.0), c + egui::vec2(3.0, 3.0)], x);
        ui.painter().line_segment([c + egui::vec2(-3.0, 3.0), c + egui::vec2(3.0, -3.0)], x);
        if hit.clicked() {
            text.clear();
        }
    }
}

/// A filter button (Splice's): a 30 px rounded rectangle with a hairline border and a chevron.
/// Set, it fills, reads its value and swaps the chevron for an × that clears just this filter.
fn chip(ui: &mut egui::Ui, pal: &theme::Pal, label: &str, active: bool, clear: &mut bool, content: impl FnOnce(&mut egui::Ui)) {
    chip_aligned(ui, pal, label, active, clear, egui::RectAlign::BOTTOM_START, content)
}

/// A chip whose menu lines up with its left edge (BOTTOM_START) or, for buttons on the right, its right edge.
fn chip_aligned(ui: &mut egui::Ui, pal: &theme::Pal, label: &str, active: bool, clear: &mut bool, align: egui::RectAlign, content: impl FnOnce(&mut egui::Ui)) {
    let text_color = if active { theme::accent(pal) } else { pal.text };
    // No label: an icon button (the column chooser).
    if label.is_empty() {
        let (rect, resp) = ui.allocate_exact_size(egui::vec2(30.0, 30.0), egui::Sense::click());
        if resp.hovered() {
            ui.painter().rect_filled(rect, 8.0, pal.hover);
        }
        let c = if resp.hovered() { pal.text } else { pal.muted };
        let r = egui::Rect::from_center_size(rect.center(), egui::vec2(14.0, 12.0));
        ui.painter().rect_stroke(r, 2.5, egui::Stroke::new(1.2, c), egui::StrokeKind::Inside);
        for x in [r.left() + r.width() / 3.0, r.left() + 2.0 * r.width() / 3.0] {
            ui.painter().vline(x, r.y_range(), egui::Stroke::new(1.2, c));
        }
        let max_h = (ui.ctx().content_rect().height() - resp.rect.bottom() - 24.0).max(160.0);
        egui::Popup::menu(&resp)
            .align(align)
            .align_alternatives(&[egui::RectAlign::BOTTOM_END, egui::RectAlign::BOTTOM_START])
            .gap(6.0)
            .frame(egui::Frame::menu(ui.style()).inner_margin(egui::Margin::symmetric(12, 10)).corner_radius(10.0))
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .show(|ui| {
                ui.set_min_width(200.0);
                egui::ScrollArea::vertical().max_height(max_h).auto_shrink([true, true]).show(ui, content);
            });
        return;
    }
    let galley = ui.painter().layout_no_wrap(label.to_string(), egui::FontId::proportional(13.0), text_color);
    let size = egui::vec2(14.0 + galley.size().x + 6.0 + 12.0 + 10.0, 30.0);
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
    let icon_rect = egui::Rect::from_center_size(egui::pos2(rect.right() - 16.0, rect.center().y), egui::vec2(18.0, 18.0));
    let over_icon = active && ui.input(|i| i.pointer.hover_pos()).is_some_and(|p| icon_rect.contains(p));
    let fill = if active { pal.selected } else if resp.hovered() { pal.hover } else { Color32::TRANSPARENT };
    ui.painter().rect_filled(rect, 8.0, fill);
    if !active {
        ui.painter().rect_stroke(rect, 8.0, egui::Stroke::new(1.0, pal.border), egui::StrokeKind::Inside);
    }
    ui.painter().galley(egui::pos2(rect.left() + 14.0, rect.center().y - galley.size().y / 2.0), galley, text_color);
    let c = icon_rect.center();
    if active {
        if over_icon {
            ui.painter().circle_filled(c, 8.0, pal.hover);
        }
        let s = egui::Stroke::new(1.3, text_color);
        ui.painter().line_segment([c - egui::vec2(3.2, 3.2), c + egui::vec2(3.2, 3.2)], s);
        ui.painter().line_segment([c + egui::vec2(-3.2, 3.2), c + egui::vec2(3.2, -3.2)], s);
    } else {
        let s = egui::Stroke::new(1.3, pal.muted);
        ui.painter().line_segment([egui::pos2(c.x - 3.5, c.y - 1.5), egui::pos2(c.x, c.y + 2.0)], s);
        ui.painter().line_segment([egui::pos2(c.x, c.y + 2.0), egui::pos2(c.x + 3.5, c.y - 1.5)], s);
    }
    if resp.clicked() && over_icon {
        *clear = true;
        return;
    }
    // A little air between the button and its menu, and inside the menu.
    let max_h = (ui.ctx().content_rect().height() - resp.rect.bottom() - 24.0).max(160.0);
    egui::Popup::menu(&resp)
        .align(align)
        .align_alternatives(&[egui::RectAlign::BOTTOM_END, egui::RectAlign::BOTTOM_START, egui::RectAlign::TOP_END])
        .gap(6.0)
        .frame(egui::Frame::menu(ui.style()).inner_margin(egui::Margin::symmetric(12, 10)).corner_radius(10.0))
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| {
            ui.set_min_width(220.0);
            // Long menus scroll instead of running off the window.
            egui::ScrollArea::vertical().max_height(max_h).auto_shrink([true, true]).show(ui, content);
        });
}

/// A popover's footer: a hairline and a Clear link.
fn popover_footer(ui: &mut egui::Ui, pal: &theme::Pal, enabled: bool, clear: impl FnOnce()) {
    ui.add_space(10.0);
    let r = ui.available_rect_before_wrap();
    ui.painter().hline(r.x_range(), r.top(), egui::Stroke::new(1.0, pal.hair));
    ui.add_space(8.0);
    let color = if enabled { pal.text } else { pal.faint };
    let link = ui.add(egui::Label::new(RichText::new(tr("Clear")).size(12.5).color(color).underline()).sense(egui::Sense::click()));
    if enabled && link.clicked() {
        clear();
    }
}

fn chip_tag(ui: &mut egui::Ui, pal: &theme::Pal, text: &str, user: bool) -> egui::Response {
    let fg = if user { pal.text } else { pal.muted };
    let label = egui::Label::new(RichText::new(format!(" {text} ")).size(11.5).background_color(pal.hover).color(fg)).sense(egui::Sense::click());
    ui.add(label)
}

/// Toggle for the details panel, drawn as a window with a right-hand pane.
fn sidebar_button(ui: &mut egui::Ui, pal: &theme::Pal, on: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(24.0, 22.0), egui::Sense::click());
    if resp.hovered() {
        ui.painter().rect_filled(rect, 6.0, pal.hover);
    }
    let c = if resp.hovered() { pal.text } else { pal.faint };
    let r = egui::Rect::from_center_size(rect.center(), egui::vec2(14.0, 11.0));
    let p = ui.painter();
    p.rect_stroke(r, 2.0, egui::Stroke::new(1.1, c), egui::StrokeKind::Inside);
    let split = r.right() - 5.0;
    p.vline(split, r.y_range(), egui::Stroke::new(1.1, c));
    if on {
        p.rect_filled(egui::Rect::from_min_max(egui::pos2(split, r.top()), r.max), 1.0, c.gamma_multiply(0.7));
    }
    resp
}

#[allow(clippy::too_many_arguments)]
fn header_label(
    ui: &mut egui::Ui,
    col: Col,
    sort: Option<(Col, bool)>,
    settings: &Settings,
    pal: &theme::Pal,
    visible: &[Col],
    drag_col: &mut Option<Col>,
    sort_click: &mut Option<Col>,
) {
    let sorted = matches!(sort, Some((c, _)) if c == col);
    let arrow = match sort {
        Some((c, true)) if c == col => "  ↑",
        Some((c, false)) if c == col => "  ↓",
        _ => "",
    };
    let text = RichText::new(format!("{}{arrow}", header_name(col, settings))).size(12.0).color(if sorted { pal.text } else { pal.muted });
    let r = ui.add(egui::Label::new(text).selectable(false).truncate().sense(egui::Sense::click_and_drag()));
    if r.clicked() {
        *sort_click = Some(col);
    }
    if r.drag_started() && visible.contains(&col) {
        *drag_col = Some(col);
    }
}

/// A raised card holding rows of settings.
/// The tag editor in the details panel. Everything here is written into the file on Save.
fn meta_form(ui: &mut egui::Ui, pal: &theme::Pal, ed: &mut MetaEdit, detected: Option<(String, String)>, cmd: &mut Option<EditCmd>) {
    const LABEL_W: f32 = 92.0;
    let saving = ed.saving.is_some();
    ui.label(RichText::new(tr("Edit info")).font(theme::medium(15.0)).color(pal.text));
    ui.add_space(3.0);
    ui.label(RichText::new(tr("Saved into the file, so DJ apps see it too")).size(11.5).color(pal.faint));
    ui.add_space(14.0);
    ui.spacing_mut().item_spacing.y = 6.0;
    let row = |ui: &mut egui::Ui, label: &str, value: &mut String, extra: Option<(&str, String)>| {
        ui.horizontal(|ui| {
            label_cell(ui, LABEL_W, RichText::new(label).size(12.0).color(pal.faint));
            // Sized to fit exactly, so the panel never grows to hold the fields.
            const BTN: f32 = 76.0;
            let w = (ui.available_width() - if extra.is_some() { BTN + ui.spacing().item_spacing.x } else { 0.0 }).max(60.0);
            ui.add_enabled_ui(!saving, |ui| {
                ui.add_sized([w, 24.0], egui::TextEdit::singleline(value).margin(egui::Margin::symmetric(6, 4)).font(egui::FontId::proportional(12.5)));
            });
            if let Some((label, v)) = extra {
                let enabled = !saving && *value != v;
                let b = ui.add_enabled_ui(enabled, |ui| ui.add_sized([BTN, 24.0], egui::Button::new(RichText::new(label).size(11.5)))).inner;
                if b.on_hover_text(v.clone()).clicked() {
                    *value = v;
                }
            }
        });
    };
    let f = &mut ed.fields;
    row(ui, tr("Title"), &mut f.title, None);
    row(ui, tr("Artist"), &mut f.artist, None);
    row(ui, tr("Album"), &mut f.album, None);
    row(ui, tr("Album artist"), &mut f.album_artist, None);
    row(ui, tr("Genre"), &mut f.genre, None);
    row(ui, tr("Year"), &mut f.year, None);
    row(ui, "BPM", &mut f.bpm, detected.as_ref().map(|d| (tr("Detected"), d.0.clone())));
    row(ui, tr("Key"), &mut f.key, detected.as_ref().map(|d| (tr("Detected"), d.1.clone())));
    row(ui, tr("Comment"), &mut f.comment, None);
    ui.horizontal(|ui| {
        label_cell(ui, LABEL_W, RichText::new(tr("Cover")).size(12.0).color(pal.faint));
        let state = match &ed.cover {
            tags::Cover::Set(p) => p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            tags::Cover::Remove => tr("Will be removed").to_string(),
            tags::Cover::Keep if ed.has_cover => String::new(),
            tags::Cover::Keep => tr("None").to_string(),
        };
        if ui.add_enabled(!saving, egui::Button::new(RichText::new(tr("Choose…")).size(11.5))).clicked() {
            *cmd = Some(EditCmd::PickCover);
        }
        let can_remove = ed.has_cover && ed.cover == tags::Cover::Keep || matches!(ed.cover, tags::Cover::Set(_));
        if can_remove && ui.add_enabled(!saving, egui::Button::new(RichText::new(tr("Remove")).size(11.5))).clicked() {
            *cmd = Some(EditCmd::RemoveCover);
        }
        if !state.is_empty() {
            ui.add(egui::Label::new(RichText::new(state).size(11.5).color(pal.muted)).truncate());
        }
    });
    if let Some(e) = &ed.error {
        ui.add_space(6.0);
        ui.add(egui::Label::new(RichText::new(e).size(12.0).color(ui.visuals().error_fg_color)).wrap());
    }
    ui.add_space(14.0);
    ui.horizontal(|ui| {
        let save = ui.add_enabled(!saving, egui::Button::new(if saving { tr("Saving…") } else { tr("Save") }).min_size(egui::vec2(90.0, 28.0)));
        if save.clicked() {
            *cmd = Some(EditCmd::Save);
        }
        if ui.add_enabled(!saving, egui::Button::new(tr("Cancel")).min_size(egui::vec2(70.0, 28.0))).clicked() {
            *cmd = Some(EditCmd::Cancel);
        }
        if saving {
            ui.spinner();
        }
    });
    if ui.input(|i| i.key_pressed(egui::Key::Escape)) && !saving {
        *cmd = Some(EditCmd::Cancel);
    }
}

/// The card that follows the pointer while dragging songs or a column: it eases after the
/// pointer, pops in slightly, and shows a stack with a count for several songs.
#[allow(clippy::too_many_arguments)]
fn drag_card(ctx: &egui::Context, pal: &theme::Pal, key: &str, target: egui::Pos2, title: &str, sub: &str, count: usize, centered: bool) {
    let id = egui::Id::unique(("drag-card", key));
    let (now, dt) = ctx.input(|i| (i.time, i.stable_dt.min(0.05)));
    let (pos, start) = match ctx.data(|d| d.get_temp::<(egui::Pos2, f64, f64)>(id)) {
        // Seen last frame: keep easing after the pointer.
        Some((p, s, last)) if now - last < 0.12 => (p + (target - p) * (1.0 - (-dt * 20.0).exp()), s),
        _ => (target, now),
    };
    ctx.data_mut(|d| d.insert_temp(id, (pos, start, now)));
    let t = ((now - start) / 0.16).min(1.0) as f32;
    let e = 1.0 - (1.0 - t).powi(3);
    if t < 1.0 || (target - pos).length() > 0.5 {
        ctx.request_repaint();
    }
    let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Tooltip, id));
    let title_g = painter.layout_no_wrap(title.to_string(), theme::medium(13.0), pal.text);
    let sub_g = (!sub.is_empty()).then(|| painter.layout_no_wrap(sub.to_string(), egui::FontId::proportional(11.5), pal.muted));
    let w = (title_g.size().x.max(sub_g.as_ref().map_or(0.0, |g| g.size().x)) + 28.0).clamp(80.0, 300.0);
    let h = if sub_g.is_some() { 46.0 } else { 30.0 };
    let size = egui::vec2(w, h) * (0.9 + 0.1 * e);
    let rect = if centered { egui::Rect::from_center_size(pos, size) } else { egui::Rect::from_min_size(pos, size) };
    let fade = |c: Color32| c.gamma_multiply(e);
    // Several songs: a couple of cards peeking out behind.
    if count > 1 {
        for k in [2.0f32, 1.0] {
            let back = rect.translate(egui::vec2(4.0 * k, 4.0 * k));
            painter.rect_filled(back, 9.0, fade(pal.raised.gamma_multiply(0.8)));
            painter.rect_stroke(back, 9.0, egui::Stroke::new(1.0, fade(pal.border)), egui::StrokeKind::Inside);
        }
    }
    let shadow = egui::epaint::Shadow { offset: [0, 10], blur: 26, spread: 0, color: Color32::from_black_alpha((120.0 * e) as u8) };
    painter.add(shadow.as_shape(rect, egui::CornerRadius::same(9)));
    painter.rect_filled(rect, 9.0, fade(pal.raised));
    painter.rect_stroke(rect, 9.0, egui::Stroke::new(1.0, fade(pal.border)), egui::StrokeKind::Inside);
    let clip = rect.shrink(8.0);
    let p = painter.with_clip_rect(clip);
    match sub_g {
        Some(sg) => {
            p.galley(egui::pos2(rect.left() + 14.0, rect.top() + 8.0), title_g, fade(pal.text));
            p.galley(egui::pos2(rect.left() + 14.0, rect.top() + 26.0), sg, fade(pal.muted));
        }
        None => {
            let gs = title_g.size();
            p.galley(rect.center() - gs / 2.0, title_g, fade(pal.text));
        }
    }
    if count > 1 {
        let c = rect.right_top() + egui::vec2(-2.0, 2.0);
        painter.circle_filled(c, 10.0, fade(pal.text));
        painter.text(c, egui::Align2::CENTER_CENTER, count.to_string(), egui::FontId::proportional(10.5), fade(pal.doc));
    }
}

/// A round ⋯ button.
fn more_button(ui: &mut egui::Ui, pal: &theme::Pal) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(24.0, 24.0), egui::Sense::click());
    if resp.hovered() {
        ui.painter().circle_filled(rect.center(), 12.0, pal.hover);
    }
    let c = if resp.hovered() { pal.text } else { pal.muted };
    for dx in [-5.0, 0.0, 5.0] {
        ui.painter().circle_filled(rect.center() + egui::vec2(dx, 0.0), 1.4, c);
    }
    resp
}

/// The quality label shown next to the playing title, in Apple Music's words.
fn quality_badge(tier: &str) -> &'static str {
    match tier {
        "Hi-Res" => "Hi-Res Lossless",
        "Lossless" => "Lossless",
        "Atmos" => "Dolby Atmos",
        "Atmos master" | "ADM" => "Atmos Master",
        "DSD" => "DSD",
        _ => "",
    }
}

/// The volume slider that appears while the pointer is on the speaker (or on the slider itself),
/// on a frosted-glass pill above it.
fn volume_hover(ui: &egui::Ui, pal: &theme::Pal, icon: &egui::Response, volume: &mut f32) {
    let ctx = ui.ctx().clone();
    let id = egui::Id::unique("pb-volume-pop");
    let shown: Option<egui::Rect> = ctx.data(|d| d.get_temp(id));
    let held: bool = ctx.data(|d| d.get_temp(id.with("held"))).unwrap_or(false);
    let ptr = ctx.pointer_hover_pos();
    // The pill, plus the gap between it and the speaker, so moving up to it doesn't close it.
    let over = shown.zip(ptr).is_some_and(|(r, p)| r.expand(4.0).union(icon.rect).contains(p));
    let want = icon.hovered() || over || held;
    let t = ctx.animate_bool_with_time(id, want, if want { 0.12 } else { 0.18 });
    if t <= 0.0 {
        ctx.data_mut(|d| {
            d.remove::<egui::Rect>(id);
            d.remove::<bool>(id.with("held"));
        });
        return;
    }
    let gap = 8.0 + 4.0 * (1.0 - t);
    let area = egui::Area::new(id)
        .order(egui::Order::Foreground)
        .pivot(egui::Align2::CENTER_BOTTOM)
        .fixed_pos(icon.rect.center_top() - egui::vec2(0.0, gap))
        .interactable(t > 0.5)
        .show(&ctx, |ui| {
            ui.set_opacity(t);
            glass(pal).show(ui, |ui| volume_bar(ui, pal, volume));
        });
    let r = area.response.rect;
    // Frosted rim: a soft highlight along the top edge.
    let p = ctx.layer_painter(area.response.layer_id);
    let mut mesh = egui::Mesh::default();
    let top = egui::Rect::from_min_max(r.min + egui::vec2(r.height() * 0.5, 0.5), egui::pos2(r.right() - r.height() * 0.5, r.top() + 1.5));
    let xs = [top.left(), top.center().x, top.right()];
    let a = [0.0f32, 1.0, 0.0];
    for (i, x) in xs.iter().enumerate() {
        mesh.colored_vertex(egui::pos2(*x, top.top()), Color32::from_white_alpha((70.0 * a[i] * t) as u8));
        mesh.colored_vertex(egui::pos2(*x, top.bottom()), Color32::from_white_alpha((70.0 * a[i] * t) as u8));
    }
    for i in 0..2u32 {
        let k = i * 2;
        mesh.add_triangle(k, k + 1, k + 2);
        mesh.add_triangle(k + 1, k + 2, k + 3);
    }
    p.add(mesh);
    let pressed = ctx.input(|i| i.pointer.primary_down());
    let held = pressed && (held || ptr.is_some_and(|p| r.contains(p)));
    ctx.data_mut(|d| {
        d.insert_temp(id, r);
        d.insert_temp(id.with("held"), held);
    });
}

/// Apple-style glass: the surface colour let through, a light rim and a wide soft shadow.
fn glass(pal: &theme::Pal) -> egui::Frame {
    let dark = pal.doc.r() < 128;
    let fill = if dark { Color32::from_rgba_unmultiplied(pal.raised.r(), pal.raised.g(), pal.raised.b(), 170) } else { Color32::from_rgba_unmultiplied(255, 255, 255, 185) };
    egui::Frame::new()
        .fill(fill)
        .stroke(egui::Stroke::new(1.0, if dark { Color32::from_white_alpha(30) } else { Color32::from_black_alpha(18) }))
        .corner_radius(16.0)
        .inner_margin(egui::Margin::symmetric(14, 9))
        .shadow(egui::epaint::Shadow { offset: [0, 10], blur: 30, spread: 0, color: Color32::from_black_alpha(if dark { 110 } else { 45 }) })
}

/// A slim volume bar with a speaker at each end, like Apple Music's.
fn volume_bar(ui: &mut egui::Ui, pal: &theme::Pal, volume: &mut f32) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        let small = |ui: &mut egui::Ui, loud: bool| {
            let (r, resp) = ui.allocate_exact_size(egui::vec2(14.0, 16.0), egui::Sense::click());
            let m = r.center() - egui::vec2(2.0, 0.0);
            let v = egui::vec2;
            ui.painter().add(egui::Shape::convex_polygon(vec![m + v(-4.0, -2.0), m + v(-1.5, -2.0), m + v(1.5, -4.5), m + v(1.5, 4.5), m + v(-1.5, 2.0), m + v(-4.0, 2.0)], pal.muted, egui::Stroke::NONE));
            if loud {
                let pts: Vec<egui::Pos2> = (0..=6).map(|k| {
                    let t = -0.9 + 1.8 * k as f32 / 6.0;
                    m + v(3.0 + 4.0 * t.cos(), 4.0 * t.sin())
                }).collect();
                ui.painter().add(egui::Shape::line(pts, egui::Stroke::new(1.2, pal.muted)));
            }
            resp
        };
        if small(ui, false).clicked() {
            *volume = 0.0;
        }
        let (r, resp) = ui.allocate_exact_size(egui::vec2(150.0, 16.0), egui::Sense::click_and_drag());
        let track = egui::Rect::from_center_size(r.center(), egui::vec2(r.width(), if resp.hovered() || resp.dragged() { 6.0 } else { 4.0 }));
        ui.painter().rect_filled(track, 3.0, pal.hair);
        ui.painter().rect_filled(egui::Rect::from_min_size(track.min, egui::vec2(track.width() * *volume, track.height())), 3.0, pal.text);
        if let Some(p) = resp.interact_pointer_pos().filter(|_| resp.clicked() || resp.dragged()) {
            *volume = ((p.x - track.left()) / track.width()).clamp(0.0, 1.0);
        }
        if small(ui, true).clicked() {
            *volume = 1.0;
        }
    });
}

/// One of the player's buttons, drawn as simple line icons. "on" lights up shuffle and repeat.
fn player_icon(ui: &mut egui::Ui, pal: &theme::Pal, icon: PIcon, on: bool) -> egui::Response {
    let big = matches!(icon, PIcon::Play | PIcon::Pause);
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(if big { 36.0 } else { 30.0 }, 30.0), egui::Sense::click());
    if resp.hovered() {
        ui.painter().circle_filled(rect.center(), 15.0, pal.hover);
    }
    let c = if on { theme::accent(pal) } else if resp.hovered() || big { pal.text } else { pal.muted };
    let s = egui::Stroke::new(1.5, c);
    let p = ui.painter();
    let m = rect.center();
    let v = egui::vec2;
    let tri = |a: egui::Pos2, b: egui::Pos2, d: egui::Pos2| egui::Shape::convex_polygon(vec![a, b, d], c, egui::Stroke::NONE);
    match icon {
        PIcon::Play => {
            p.add(tri(m + v(-4.5, -7.0), m + v(7.0, 0.0), m + v(-4.5, 7.0)));
        }
        PIcon::Pause => {
            p.rect_filled(egui::Rect::from_center_size(m - v(3.5, 0.0), v(3.5, 13.0)), 1.0, c);
            p.rect_filled(egui::Rect::from_center_size(m + v(3.5, 0.0), v(3.5, 13.0)), 1.0, c);
        }
        PIcon::Prev | PIcon::Next => {
            let d = if matches!(icon, PIcon::Next) { 1.0 } else { -1.0 };
            p.add(tri(m + v(-7.0 * d, -5.0), m + v(0.0, 0.0), m + v(-7.0 * d, 5.0)));
            p.add(tri(m + v(0.0, -5.0), m + v(7.0 * d, 0.0), m + v(0.0, 5.0)));
        }
        PIcon::Shuffle => {
            p.line_segment([m + v(-7.0, -4.0), m + v(7.0, 4.0)], s);
            p.line_segment([m + v(-7.0, 4.0), m + v(7.0, -4.0)], s);
            for y in [-4.0, 4.0] {
                p.line_segment([m + v(7.0, y), m + v(4.0, y)], s);
                p.line_segment([m + v(7.0, y), m + v(7.0, y - y.signum() * 3.0)], s);
            }
        }
        PIcon::Repeat => {
            let r = egui::Rect::from_center_size(m, v(14.0, 9.0));
            p.rect_stroke(r, 3.5, s, egui::StrokeKind::Middle);
            p.add(tri(r.right_top() + v(-5.0, -3.0), r.right_top() + v(-1.0, 0.0), r.right_top() + v(-5.0, 3.0)));
        }
        PIcon::Lyrics => {
            let r = egui::Rect::from_center_size(m - v(0.0, 1.0), v(14.0, 11.0));
            p.rect_stroke(r, 3.0, s, egui::StrokeKind::Middle);
            p.line_segment([r.left_bottom() + v(3.0, 0.0), r.left_bottom() + v(2.0, 3.5)], s);
            p.circle_filled(r.center() - v(2.5, 0.0), 1.2, c);
            p.circle_filled(r.center() + v(2.5, 0.0), 1.2, c);
        }
        PIcon::Volume => {
            p.add(egui::Shape::convex_polygon(vec![m + v(-7.0, -2.5), m + v(-4.0, -2.5), m + v(0.0, -6.0), m + v(0.0, 6.0), m + v(-4.0, 2.5), m + v(-7.0, 2.5)], c, egui::Stroke::NONE));
            for (r, a) in [(4.0f32, 0.9f32), (7.0, 0.9)] {
                let pts: Vec<egui::Pos2> = (0..=8).map(|k| {
                    let t = -a + 2.0 * a * k as f32 / 8.0;
                    m + v(1.0 + r * t.cos(), r * t.sin())
                }).collect();
                p.add(egui::Shape::line(pts, s));
            }
        }
    }
    resp
}

/// A song's identity across files: title without track numbers and edition suffixes, and artist.
fn song_key(title: &str, artist: &str) -> (String, String) {
    let mut t = fold(title);
    // "1-01 song", "01. song", "01 - song"
    let trimmed = t.trim_start_matches(|c: char| c.is_ascii_digit() || c == '-' || c == '.' || c == ' ');
    if trimmed.len() + 1 < t.len() && trimmed.len() > 1 {
        t = trimmed.to_string();
    }
    for suffix in ["-adm", " adm", "-lossless", " lossless", "-ec-3", "-ec3", "-atmos", " (dolby atmos)", " (atmos)", " [atmos]", " (lossless)", " (hi-res)", "-hires", " (spatial audio)"] {
        if let Some(s) = t.strip_suffix(suffix) {
            t = s.to_string();
        }
    }
    (t.trim().to_string(), fold(artist).trim().to_string())
}

/// Folds files of the same song into one item: the best-quality version shows, the rest ride along.
fn group_versions(items: Vec<Item>, rows: &[Row]) -> Vec<Item> {
    let info = |it: &Item| match &rows[it.idx].state {
        State::Done(a) => Some((song_key(&a.title, &a.artist), a.duration, tier_rank(&a.tier))),
        _ => None,
    };
    let mut out: Vec<Item> = Vec::with_capacity(items.len());
    let mut by_title: HashMap<String, Vec<usize>> = HashMap::new();
    for it in items {
        let Some(((title, artist), dur, rank)) = info(&it) else {
            out.push(it);
            continue;
        };
        if title.is_empty() {
            out.push(it);
            continue;
        }
        // Same title, artists agree (or one is missing), lengths within 3 s.
        let slot = by_title.get(&title).and_then(|cands| {
            cands.iter().copied().find(|&o| {
                let Some(((_, oa), od, _)) = info(&out[o]) else { return false };
                (oa == artist || oa.is_empty() || artist.is_empty()) && (od - dur).abs() <= 3.0
            })
        });
        match slot {
            Some(o) => {
                let (_, _, orank) = info(&out[o]).unwrap_or(((String::new(), String::new()), 0.0, -1.0));
                if rank > orank {
                    // The better file leads; the old lead becomes a version.
                    let mut old = std::mem::replace(&mut out[o], it);
                    out[o].versions = std::mem::take(&mut old.versions);
                    out[o].versions.push(old.idx);
                } else {
                    out[o].versions.push(it.idx);
                }
            }
            None => {
                by_title.entry(title).or_default().push(out.len());
                out.push(it);
            }
        }
    }
    out
}

/// A soft backdrop for the floating sidebar: solid behind the text, fading out to the right and at
/// the top and bottom, so the lists read over the table without a box around them.
fn side_wash(p: &egui::Painter, r: egui::Rect, c: Color32) {
    let mut mesh = egui::Mesh::default();
    let xs = [r.left(), r.left() + r.width() * 0.62, r.right()];
    let xa = [1.0f32, 1.0, 0.0];
    let ys = [r.top(), r.top() + 40.0, r.bottom() - 40.0, r.bottom()];
    let ya = [0.0f32, 1.0, 1.0, 0.0];
    let _ = ya;
    let ya = [0.0f32, 1.0, 1.0, 0.0];
    for (j, y) in ys.iter().enumerate() {
        for (i, x) in xs.iter().enumerate() {
            mesh.colored_vertex(egui::pos2(*x, *y), c.gamma_multiply(xa[i] * ya[j]));
        }
    }
    for j in 0..3u32 {
        for i in 0..2u32 {
            let a = j * 3 + i;
            mesh.add_triangle(a, a + 1, a + 4);
            mesh.add_triangle(a, a + 4, a + 3);
        }
    }
    p.add(egui::Shape::mesh(mesh));
}

/// Rounds a rectangle's corners by painting the background over them, then outlines it.
fn round_corners(ui: &egui::Ui, r: egui::Rect, rad: f32, bg: Color32, line: Color32) {
    use std::f32::consts::{PI, TAU};
    let p = ui.painter();
    for (c, d) in [(r.left_top(), egui::vec2(1.0, 1.0)), (r.right_top(), egui::vec2(-1.0, 1.0)), (r.left_bottom(), egui::vec2(1.0, -1.0)), (r.right_bottom(), egui::vec2(-1.0, -1.0))] {
        let center = c + d * rad;
        let a0 = 0.0f32.atan2(-d.x);
        let mut a1 = (-d.y).atan2(0.0);
        if a1 - a0 > PI {
            a1 -= TAU;
        } else if a0 - a1 > PI {
            a1 += TAU;
        }
        let mut mesh = egui::Mesh::default();
        mesh.colored_vertex(c, bg);
        const N: u32 = 12;
        for k in 0..=N {
            let a = a0 + (a1 - a0) * k as f32 / N as f32;
            mesh.colored_vertex(center + egui::vec2(a.cos(), a.sin()) * rad, bg);
        }
        for k in 1..=N {
            mesh.add_triangle(0, k, k + 1);
        }
        p.add(egui::Shape::mesh(mesh));
    }
    p.rect_stroke(r, rad, egui::Stroke::new(1.0, line), egui::StrokeKind::Inside);
}

/// The sidebar button in the top bar: a window outline with its left column filled when the sidebar stays open.
fn side_toggle(ui: &mut egui::Ui, pal: &theme::Pal, on: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(28.0, 30.0), egui::Sense::click());
    if resp.hovered() {
        ui.painter().rect_filled(rect.shrink2(egui::vec2(0.0, 3.0)), 6.0, pal.hover);
    }
    let c = if resp.hovered() { pal.text } else { pal.muted };
    let r = egui::Rect::from_center_size(rect.center(), egui::vec2(16.0, 12.0));
    let p = ui.painter();
    p.rect_stroke(r, 2.5, egui::Stroke::new(1.2, c), egui::StrokeKind::Inside);
    let split = r.left() + 5.5;
    p.vline(split, r.y_range(), egui::Stroke::new(1.2, c));
    if on {
        p.rect_filled(egui::Rect::from_min_max(r.min, egui::pos2(split, r.bottom())), 1.5, c.gamma_multiply(0.6));
    }
    resp
}

/// A small heading in the sidebar with a + on the right. True when + is clicked.
fn side_section(ui: &mut egui::Ui, pal: &theme::Pal, title: &str, plus_tip: &str) -> bool {
    ui.add_space(16.0);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 20.0), egui::Sense::hover());
    ui.painter().text(egui::pos2(rect.left() + 8.0, rect.center().y), egui::Align2::LEFT_CENTER, title, egui::FontId::proportional(11.0), pal.faint);
    let plus = egui::Rect::from_center_size(egui::pos2(rect.right() - 10.0, rect.center().y), egui::vec2(18.0, 18.0));
    let r = ui.interact(plus, ui.scope_id().with(("side-plus", title)), egui::Sense::click()).on_hover_text(plus_tip);
    if r.hovered() {
        ui.painter().rect_filled(plus, 4.0, pal.hover);
    }
    let c = if r.hovered() { pal.text } else { pal.faint };
    let s = egui::Stroke::new(1.3, c);
    ui.painter().line_segment([plus.center() - egui::vec2(4.5, 0.0), plus.center() + egui::vec2(4.5, 0.0)], s);
    ui.painter().line_segment([plus.center() - egui::vec2(0.0, 4.5), plus.center() + egui::vec2(0.0, 4.5)], s);
    ui.add_space(2.0);
    r.clicked()
}

/// One list in the sidebar: name, count, renaming in place, and a drop highlight for playlists.
fn side_item(ui: &mut egui::Ui, pal: &theme::Pal, tab: &mut Tab, active: bool, takes_drops: bool, counts: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 28.0), egui::Sense::click());
    let drop_hover = takes_drops && resp.dnd_hover_payload::<RowDrag>().is_some();
    let p = ui.painter();
    // The open list's highlight is drawn by the sidebar so it can glide between items.
    if drop_hover {
        p.rect_filled(rect, 6.0, pal.selected);
    } else if resp.hovered() && !active {
        p.rect_filled(rect, 6.0, pal.hover);
    }
    if drop_hover {
        p.rect_stroke(rect, 6.0, egui::Stroke::new(1.0, pal.muted), egui::StrokeKind::Inside);
    }
    let mut x = rect.left() + 8.0;
    if let Some(c) = tab.color {
        p.circle_filled(egui::pos2(x + 3.0, rect.center().y), 3.5, Color32::from_rgb(c[0], c[1], c[2]));
        x += 12.0;
    }
    if let Some((text, focused)) = &mut tab.rename {
        let edit_rect = egui::Rect::from_min_max(egui::pos2(x - 2.0, rect.top() + 3.0), egui::pos2(rect.right() - 4.0, rect.bottom() - 3.0));
        // Same size and place as the name it replaces, so nothing shifts while typing.
        ui.painter().rect_filled(edit_rect, 5.0, pal.well);
        ui.painter().rect_stroke(edit_rect, 5.0, egui::Stroke::new(1.0, pal.border), egui::StrokeKind::Inside);
        let r = ui.put(edit_rect.shrink2(egui::vec2(4.0, 0.0)), egui::TextEdit::singleline(text).frame(egui::Frame::NONE).font(egui::FontId::proportional(13.0)).margin(egui::Margin::ZERO));
        if !*focused {
            r.request_focus();
            *focused = true;
        }
        let (enter, esc) = ui.input(|i| (i.key_pressed(egui::Key::Enter), i.key_pressed(egui::Key::Escape)));
        if esc {
            tab.rename = None;
        } else if enter || r.lost_focus() {
            let name = text.trim().to_string();
            if !name.is_empty() {
                tab.name = name;
            }
            tab.rename = None;
        }
        return resp;
    }
    let count = if tab.kind == Kind::Smart { tab.shown.0 } else { tab.rows.len() };
    let count_text = if counts && (count > 0 || !tab.kind.is_union()) { compact_count(count) } else { String::new() };
    let count_w = if count_text.is_empty() { 0.0 } else {
        let g = p.layout_no_wrap(count_text.clone(), egui::FontId::proportional(11.5), pal.faint);
        let w = g.size().x;
        p.galley(egui::pos2(rect.right() - 8.0 - w, rect.center().y - g.size().y / 2.0), g, pal.faint);
        w + 10.0
    };
    let name_color = if active { pal.text } else { pal.muted };
    let max_w = rect.right() - 8.0 - count_w - x;
    let mut job = egui::text::LayoutJob::simple_singleline(tab.label(), egui::FontId::proportional(13.0), name_color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(max_w.max(20.0));
    let g = p.layout_job(job);
    p.galley(egui::pos2(x, rect.center().y - g.size().y / 2.0), g, name_color);
    if tab.scanning > 0 {
        ui.ctx().request_repaint_after(Duration::from_millis(300));
    }
    resp
}

fn card(ui: &mut egui::Ui, pal: &theme::Pal, content: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(pal.raised)
        .stroke(egui::Stroke::new(1.0, pal.hair))
        .corner_radius(10.0)
        .inner_margin(egui::Margin::symmetric(16, 4))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            content(ui)
        });
}

/// One setting: its name and a one-line description on the left, its control on the right.
fn setting_row(ui: &mut egui::Ui, pal: &theme::Pal, title: &str, desc: &str, control: impl FnOnce(&mut egui::Ui)) {
    ui.horizontal(|ui| {
        ui.set_min_height(54.0);
        let w = (ui.available_width() - 220.0).max(120.0);
        ui.vertical(|ui| {
            ui.set_width(w);
            ui.add_space(9.0);
            ui.label(RichText::new(title).size(13.0).color(pal.text));
            if !desc.is_empty() {
                ui.add(egui::Label::new(RichText::new(desc).size(11.5).color(pal.muted)).wrap());
            }
            ui.add_space(9.0);
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), control);
    });
}

fn rule(ui: &mut egui::Ui, pal: &theme::Pal) {
    let r = ui.available_rect_before_wrap();
    ui.painter().hline(r.x_range(), r.top(), egui::Stroke::new(1.0, pal.hair));
}

/// An on/off switch.
fn switch(ui: &mut egui::Ui, pal: &theme::Pal, on: &mut bool) -> egui::Response {
    let (rect, mut resp) = ui.allocate_exact_size(egui::vec2(34.0, 20.0), egui::Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    let t = ui.ctx().animate_bool_responsive(resp.id, *on);
    let track = if *on { theme::accent(pal).gamma_multiply(if theme::accent(pal) == pal.text { 0.85 } else { 1.0 }) } else { pal.selected };
    ui.painter().rect_filled(rect, 10.0, track);
    let knob = if *on && theme::accent(pal) == pal.text { pal.doc } else { Color32::WHITE };
    let x = egui::lerp(rect.left() + 10.0..=rect.right() - 10.0, t);
    ui.painter().circle_filled(egui::pos2(x, rect.center().y), 7.5, knob);
    resp
}

/// A segmented control: one pill track, the chosen segment raised.
fn segmented<T: PartialEq + Copy>(ui: &mut egui::Ui, pal: &theme::Pal, value: &mut T, options: &[(T, &str)]) {
    let font = egui::FontId::proportional(12.5);
    let galleys: Vec<_> = options.iter().map(|(_, l)| ui.painter().layout_no_wrap(l.to_string(), font.clone(), pal.text)).collect();
    let widths: Vec<f32> = galleys.iter().map(|g| g.size().x + 20.0).collect();
    let total: f32 = widths.iter().sum::<f32>() + 4.0;
    let (rect, _) = ui.allocate_exact_size(egui::vec2(total, 26.0), egui::Sense::hover());
    ui.painter().rect_filled(rect, 8.0, pal.hover);
    let mut x = rect.left() + 2.0;
    for (i, ((v, _), g)) in options.iter().zip(galleys).enumerate() {
        let seg = egui::Rect::from_min_size(egui::pos2(x, rect.top() + 2.0), egui::vec2(widths[i], 22.0));
        let resp = ui.interact(seg, ui.scope_id().with(("seg", i)), egui::Sense::click());
        let selected = *value == *v;
        if selected {
            ui.painter().rect_filled(seg, 6.0, pal.raised.gamma_multiply(1.0));
            ui.painter().rect_stroke(seg, 6.0, egui::Stroke::new(1.0, pal.hair), egui::StrokeKind::Inside);
        }
        let color = if selected { pal.text } else if resp.hovered() { pal.text } else { pal.muted };
        ui.painter().galley_with_override_text_color(egui::pos2(seg.center().x - g.size().x / 2.0, seg.center().y - g.size().y / 2.0), g, color);
        if resp.clicked() {
            *value = *v;
        }
        x += widths[i];
    }
}

/// A fixed-width, left-aligned label column.
fn label_cell(ui: &mut egui::Ui, width: f32, text: RichText) {
    ui.allocate_ui_with_layout(egui::vec2(width, 24.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
        ui.set_min_width(width);
        ui.label(text);
    });
}

fn confidence_word(c: f32) -> &'static str {
    if c >= 0.5 {
        tr("Confident")
    } else if c >= 0.2 {
        tr("Fairly sure")
    } else {
        tr("Uncertain")
    }
}

fn plain(ui: &mut egui::Ui, text: impl Into<egui::WidgetText>) {
    ui.add(egui::Label::new(text).selectable(false).truncate());
}


/// A value that copies itself when clicked.
fn copyable(ui: &mut egui::Ui, text: String, shifted: bool, out: &mut Vec<egui::Response>) {
    let pal = theme::pal(ui.visuals().dark_mode);
    let rich = RichText::new(&text).color(if shifted { theme::tier_color("Hi-Res", &pal) } else { pal.text });
    let r = ui.add(egui::Label::new(rich).selectable(false).sense(egui::Sense::click())).on_hover_text(tr("Click to copy"));
    if r.clicked() {
        ui.ctx().copy_text(text);
    }
    out.push(r);
}

#[allow(clippy::too_many_arguments)]
fn cell(
    ui: &mut egui::Ui,
    col: Col,
    row: &Row,
    item: &Item,
    shifted: bool,
    settings: &Settings,
    pal: &theme::Pal,
    out: &mut Vec<egui::Response>,
    action: &mut Option<Action>,
) {
    // Star, rating and tags work for every row, analysed or not.
    match col {
        Col::Star => {
            // Empty stars only appear under the pointer, so unrated rows stay clean.
            if !item.user.star && !ui.ui_contains_pointer() {
                let r = ui.allocate_response(ui.available_size(), egui::Sense::click());
                if r.clicked() {
                    *action = Some(Action::ToggleStar(row.path.clone()));
                }
                out.push(r);
                return;
            }
            let (t, c) = if item.user.star { ("★", theme::star_color(pal)) } else { ("☆", pal.faint) };
            let r = ui.add(egui::Label::new(RichText::new(t).size(15.0).color(c)).selectable(false).sense(egui::Sense::click()));
            if r.clicked() {
                *action = Some(Action::ToggleStar(row.path.clone()));
            }
            out.push(r);
            return;
        }
        Col::Rating => {
            ui.spacing_mut().item_spacing.x = 0.0;
            if item.rating == 0 && !ui.ui_contains_pointer() {
                out.push(ui.allocate_response(ui.available_size(), egui::Sense::click()));
                return;
            }
            let color = if item.file_rating { theme::star_color(pal).gamma_multiply(0.55) } else { theme::star_color(pal) };
            for s in 1..=5u8 {
                let filled = s <= item.rating;
                let c = if filled { color } else { pal.faint.gamma_multiply(0.7) };
                let r = ui.add(egui::Label::new(RichText::new(if filled { "★" } else { "☆" }).size(13.0).color(c)).selectable(false).sense(egui::Sense::click()));
                if r.clicked() {
                    // Clicking the current rating again clears it.
                    let new = if !item.file_rating && item.rating == s { 0 } else { s };
                    *action = Some(Action::SetRating(row.path.clone(), new));
                }
                let r = if item.file_rating { r.on_hover_text(tr("Rating from file")) } else { r };
                out.push(r);
            }
            return;
        }
        Col::Size => {
            plain(ui, RichText::new(fmt_size(row.size)).color(pal.muted));
            return;
        }
        Col::Modified => {
            plain(ui, fmt_date(row.mtime));
            return;
        }
        Col::Folder => {
            let f = row.path.parent().and_then(|p| p.file_name()).map(|n| analyze::clean_text(&n.to_string_lossy())).unwrap_or_default();
            plain(ui, f);
            return;
        }
        Col::Path => {
            plain(ui, analyze::clean_text(&row.path.to_string_lossy()));
            return;
        }
        Col::Tags => {
            let file_tags: &[String] = match &row.state {
                State::Done(a) => &a.tags,
                _ => &[],
            };
            ui.spacing_mut().item_spacing.x = 3.0;
            let mut any = false;
            for t in &item.user.tags {
                out.push(chip_tag(ui, pal, t, true));
                any = true;
            }
            for t in file_tags.iter().filter(|t| !item.user.tags.contains(t)) {
                out.push(chip_tag(ui, pal, t, false));
                any = true;
            }
            if !any {
                let r = ui.add(egui::Label::new(RichText::new(format!("+ {}", tr("Add tag"))).weak().size(12.0)).selectable(false).sense(egui::Sense::click()));
                out.push(r);
            }
            if out.iter().rev().take(item.user.tags.len() + file_tags.len() + 1).any(|r| r.clicked()) {
                *action = Some(Action::EditTags(row.path.clone()));
            }
            return;
        }
        _ => {}
    }
    let (a, e) = match (&row.state, &item.eff) {
        (State::Done(a), Some(e)) => (a, e),
        (state, _) => {
            match col {
                Col::Bpm => match state {
                    State::Failed(err) => {
                        let text = RichText::new(tr("Failed")).color(ui.visuals().error_fg_color);
                        ui.add(egui::Label::new(text).selectable(false)).on_hover_text(err);
                    }
                    _ => {
                        ui.weak("…");
                    }
                },
                Col::Title | Col::File => plain(ui, row.name.as_str()),
                _ => {}
            }
            return;
        }
    };
    match col {
        Col::Bpm => {
            copyable(ui, format!("{:.1}", e.bpm), shifted || row.bpm_mult != 1.0, out);
            if a.bpm_conf.is_some_and(|c| c < 0.15) {
                ui.label(RichText::new("?").size(11.0).color(pal.faint)).on_hover_text(tr("Tempo is uncertain"));
            }
        }
        Col::Key => {
            copyable(ui, settings.key_name(e.tonic, e.minor).to_string(), shifted, out);
            if let Some((t, m)) = a.key_alt {
                let alt = format!("{} / {}", settings.key_name(t, m), settings.wheel(t, m));
                ui.label(RichText::new("?").size(11.0).color(pal.faint)).on_hover_text(trf("Could also be {k}", &[("k", &alt)]));
            }
        }
        Col::Camelot => copyable(ui, settings.wheel(e.tonic, e.minor), shifted, out),
        Col::Shift => {
            if let Some(m) = &item.m {
                let tag = if m.mult > 1.5 { " · 2×" } else if m.mult < 0.75 { " · ½×" } else { "" };
                plain(ui, RichText::new(format!("{:+.1}%{tag}", m.pct)).color(pal.text));
            }
        }
        Col::KeyAt => {
            if let Some(m) = &item.m {
                let color = match m.relation {
                    Relation::Same | Relation::Up | Relation::Down => theme::ok_color(pal),
                    Relation::Relative => theme::tier_color("Atmos", pal),
                    Relation::Clash => pal.faint,
                };
                let (r, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                ui.painter().circle_filled(r.center(), 3.5, color);
                let detail = format!(
                    "{} {} / {}{}",
                    tr("Plays in"),
                    settings.key_name(m.tonic, e.minor),
                    settings.wheel(m.tonic, e.minor),
                    if m.cents.abs() >= 25.0 { format!(" ({:+.0} cents)", m.cents) } else { String::new() }
                );
                ui.add(egui::Label::new(RichText::new(m.relation.label()).color(if m.relation == Relation::Clash { pal.faint } else { pal.text })).selectable(false))
                    .on_hover_text(detail);
            }
        }
        Col::Length => plain(ui, fmt_duration(a.duration)),
        Col::Quality => {
            let (r, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
            ui.painter().circle_filled(r.center(), 3.5, theme::tier_color(&a.tier, pal));
            plain(ui, RichText::new(a.tier.as_str()).color(pal.muted));
        }
        Col::Format => plain(ui, a.quality.as_str()),
        Col::Title => {
            plain(ui, a.title.as_str());
            if !item.versions.is_empty() {
                let n = item.versions.len() + 1;
                ui.label(RichText::new(n.to_string()).size(10.5).color(pal.faint)).on_hover_text(trf("{n} versions of this song", &[("n", &n.to_string())]));
            }
        }
        Col::Artist => plain(ui, a.artist.as_str()),
        Col::Album => plain(ui, a.album.as_str()),
        Col::File => plain(ui, row.name.as_str()),
        Col::Codec => plain(ui, qparts(&a.quality).codec),
        Col::Rate => plain(ui, qparts(&a.quality).rate),
        Col::Bits => plain(ui, qparts(&a.quality).bits),
        Col::Channels => plain(ui, qparts(&a.quality).channels),
        Col::Bitrate => plain(ui, qparts(&a.quality).bitrate),
        Col::Year => plain(ui, a.year.map(|y| y.to_string()).unwrap_or_default()),
        Col::Genre => plain(ui, a.genre.as_str()),
        Col::Lufs => plain(ui, RichText::new(a.lufs.map(|v| format!("{v:.1}")).unwrap_or_default()).color(pal.muted)),
        Col::Peak => plain(ui, RichText::new(a.true_peak.map(|v| format!("{v:.1}")).unwrap_or_default()).color(pal.muted)),
        Col::Spectrum => {
            if let Some(c) = a.cutoff_hz {
                let text = format!("{:.1} kHz", c / 1000.0);
                if a.looks_upscaled() {
                    plain(ui, RichText::new(format!("{text}  ⚠")).color(theme::tier_color("Hi-Res", pal)));
                } else {
                    plain(ui, RichText::new(text).color(pal.muted));
                }
            }
        }
        Col::Star | Col::Rating | Col::Tags | Col::Size | Col::Modified | Col::Folder | Col::Path => {}
    }
}

fn pick(ui: &mut egui::Ui, action: &mut Option<Action>, a: Action) {
    *action = Some(a);
    ui.close();
}

#[allow(clippy::too_many_arguments)]
fn row_menu(
    ui: &mut egui::Ui,
    row: &Row,
    item: &Item,
    reference: Option<u64>,
    any_errors: bool,
    tabs: &[(usize, String)],
    kind: &Kind,
    settings: &Settings,
    action: &mut Option<Action>,
) {
    // Five short groups, the rarer actions in submenus, so the menu stays well inside the window:
    // listen · find · organise · fix · file.
    let done = if let State::Done(a) = &row.state { Some(a) } else { None };
    if !matches!(row.state, State::Failed(_)) {
        if ui.button(tr("Play")).clicked() {
            pick(ui, action, Action::Play(row.path.clone()));
        }
        if ui.button(tr("Play next")).clicked() {
            pick(ui, action, Action::PlayNext(row.path.clone()));
        }
        if ui.button(tr("Add to queue")).clicked() {
            pick(ui, action, Action::Queue(row.path.clone()));
        }
        if ui.button(tr("Shuffle this list")).clicked() {
            pick(ui, action, Action::ShuffleList);
        }
        ui.separator();
    }
    if done.is_some() && item.eff.is_some() {
        if reference == Some(row.uid) {
            if ui.button(tr("Stop mixing")).clicked() {
                pick(ui, action, Action::SetReference(None));
            }
        } else if ui.button(tr("Find compatible tracks")).clicked() {
            pick(ui, action, Action::SetReference(Some(row.uid)));
        }
    }
    if let Some(a) = done.filter(|a| !a.artist.is_empty() || !a.album.is_empty()) {
        ui.menu_button(tr("Show"), |ui| {
            for name in [&a.artist, &a.album] {
                if !name.is_empty() && ui.button(name.as_str()).clicked() {
                    pick(ui, action, Action::Search(name.clone()));
                }
            }
        });
    }
    if done.is_some() {
        ui.separator();
    }
    if ui.button(if item.user.star { tr("Unstar") } else { tr("Star") }).clicked() {
        pick(ui, action, Action::ToggleStar(row.path.clone()));
    }
    ui.menu_button(tr("Rate"), |ui| {
        for r in (1..=5u8).rev() {
            if ui.button("★".repeat(r as usize)).clicked() {
                *action = Some(Action::SetRating(row.path.clone(), r));
                ui.close();
            }
        }
        ui.separator();
        if ui.button(tr("Clear rating")).clicked() {
            *action = Some(Action::SetRating(row.path.clone(), 0));
            ui.close();
        }
    });
    if ui.button(tr("Edit tags…")).clicked() {
        pick(ui, action, Action::EditTags(row.path.clone()));
    }
    // Moving only makes sense out of a playlist; elsewhere a track is just added.
    let options: &[(&str, bool)] = if *kind == Kind::Playlist { &[(tr("Add to playlist"), false), (tr("Move to playlist"), true)] } else { &[(tr("Add to playlist"), false)] };
    for &(label, remove) in options {
        ui.menu_button(label, |ui| {
            for (i, name) in tabs {
                if ui.button(name).clicked() {
                    *action = Some(Action::Send { uid: row.uid, to: Target::Tab(*i), remove });
                    ui.close();
                }
            }
            if !tabs.is_empty() {
                ui.separator();
            }
            if ui.button(tr("New playlist")).clicked() {
                *action = Some(Action::Send { uid: row.uid, to: Target::New, remove });
                ui.close();
            }
        });
    }
    ui.separator();
    ui.menu_button(tr("Copy"), |ui| {
        if let (Some(a), Some(e)) = (done, &item.eff) {
            let key = settings.key_name(e.tonic, e.minor);
            let wheel = settings.wheel(e.tonic, e.minor);
            if ui.button(tr("BPM & key")).clicked() {
                ui.ctx().copy_text(format!("{:.1} BPM  {key}  {wheel}", e.bpm));
                ui.close();
            }
            if ui.button(tr("Details")).clicked() {
                ui.ctx().copy_text(format!(
                    "{:.1}\t{key}\t{wheel}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                    e.bpm, fmt_duration(a.duration), a.tier, a.quality, a.title, a.artist, a.album, row.name
                ));
                ui.close();
            }
        }
        if let State::Failed(err) = &row.state {
            if ui.button(tr("Error")).clicked() {
                ui.ctx().copy_text(err.clone());
                ui.close();
            }
        }
        if ui.button(tr("File path")).clicked() {
            ui.ctx().copy_text(row.path.display().to_string());
            ui.close();
        }
    });
    if let Some(e) = &item.eff {
        ui.menu_button(tr("Tempo"), |ui| {
            if ui.button(format!("×2  ({:.1})", e.bpm * 2.0)).clicked() {
                pick(ui, action, Action::ScaleBpm(row.uid, 2.0));
            }
            if ui.button(format!("÷2  ({:.1})", e.bpm / 2.0)).clicked() {
                pick(ui, action, Action::ScaleBpm(row.uid, 0.5));
            }
        });
    }
    if !matches!(row.state, State::Pending) && ui.button(tr("Re-analyze")).clicked() {
        pick(ui, action, Action::Reanalyze(row.uid));
    }
    ui.separator();
    if ui.button(tr(REVEAL_LABEL)).clicked() {
        reveal(&row.path);
        ui.close();
    }
    let remove = match kind {
        Kind::Playlist => tr("Remove from playlist"),
        Kind::Folder(_) => tr("Hide from this folder"),
        _ => tr("Remove from Otodori"),
    };
    if ui.button(remove).clicked() {
        pick(ui, action, Action::Remove(row.uid));
    }
    if any_errors && matches!(row.state, State::Failed(_)) && ui.button(tr("Remove failed tracks")).clicked() {
        pick(ui, action, Action::RemoveErrors);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(bpm: f32, tonic: u8, minor: bool) -> Eff {
        Eff { bpm, tonic, minor }
    }

    #[test]
    fn search_ignores_case_accents_and_width() {
        assert!(fold("Cây Màu Đen (feat. MR LANH)").contains(&fold("cay mau den")));
        assert!(fold("CANCIÓN").contains(&fold("cancion")));
        assert!(fold("Où est la fête").contains(&fold("ou est la fete")));
        assert!(fold("ＢＵＺＺ ＣＵＴＺ").contains(&fold("buzz cutz")));
        assert!(fold("初めまして").contains(&fold("初めまして")));
        assert!(fold("아이유 - 좋은 날").contains(&fold("좋은 날")));
    }

    #[test]
    fn same_tempo_same_key_matches() {
        let m = match_to(&e(128.0, 9, true), &e(128.0, 9, true), true, false);
        assert!(m.pct.abs() < 1e-3 && m.compatible && m.tonic == 9);
    }

    #[test]
    fn half_time_is_matched_only_when_allowed() {
        let m = match_to(&e(128.0, 9, true), &e(64.0, 9, true), true, false);
        assert!(m.pct.abs() < 1e-3 && m.mult == 2.0 && m.compatible);
        let m = match_to(&e(128.0, 9, true), &e(64.0, 9, true), false, false);
        assert!((m.pct - 100.0).abs() < 1e-3 && m.mult == 1.0);
    }

    #[test]
    fn speeding_up_raises_the_key_unless_locked() {
        let m = match_to(&e(127.14, 10, true), &e(120.0, 9, true), true, false);
        assert!((m.pct - 5.95).abs() < 0.01 && m.tonic == 10 && m.compatible);
        let locked = match_to(&e(127.14, 10, true), &e(120.0, 9, true), true, true);
        assert!(locked.tonic == 9 && !locked.compatible);
    }

    #[test]
    fn camelot_neighbours_and_relatives_are_compatible() {
        let r = e(128.0, 9, true); // Am = 8A
        assert!(match_to(&r, &e(128.0, 0, false), true, true).compatible); // C = 8B
        assert!(match_to(&r, &e(128.0, 4, true), true, true).compatible); // Em = 9A
        assert!(match_to(&r, &e(128.0, 2, true), true, true).compatible); // Dm = 7A
        assert!(!match_to(&r, &e(128.0, 7, false), true, true).compatible); // G = 9B
        assert!(!match_to(&r, &e(128.0, 11, true), true, true).compatible); // Bm = 10A
    }

    fn analysis(bpm: f32) -> Analysis {
        Analysis {
            bpm, tonic: 0, minor: false, duration: 1.0,
            title: String::new(), artist: String::new(), album: String::new(),
            quality: String::new(), tier: "Lossy".into(), rating: None, tags: vec![], meta_version: 0, year: None, genre: String::new(),
            bpm_conf: None, bpm_alt: None, key_conf: None, key_alt: None, advanced: false, lufs: None, true_peak: None, cutoff_hz: None, cutoff_sharp: false,
        }
    }

    #[test]
    fn tab_speed_shifts_bpm_and_key() {
        let s = Settings::default();
        let row = Row { uid: 1, job: 1, path: PathBuf::new(), name: String::new(), state: State::Pending, bpm_mult: 2.0, size: 0, mtime: 0 };
        let up = eff(&row, &analysis(100.0), 12.25, false, &s);
        assert!((up.bpm - 224.5).abs() < 0.01 && up.tonic == 2);
        assert_eq!(eff(&row, &analysis(100.0), 12.25, true, &s).tonic, 0);
    }

    #[test]
    fn tempo_range_folds_half_and_double() {
        let s = Settings { tempo_floor: 90.0, ..Settings::default() };
        assert_eq!(s.fold_tempo(87.5), 175.0);
        assert_eq!(s.fold_tempo(200.0), 100.0);
        assert_eq!(s.fold_tempo(128.0), 128.0);
        assert_eq!(Settings::default().fold_tempo(87.5), 87.5);
    }

    #[test]
    fn open_key_and_spelling() {
        assert_eq!(open_key(8, 'B'), "1d"); // C
        assert_eq!(open_key(8, 'A'), "1m"); // Am
        assert_eq!(open_key(1, 'A'), "6m"); // G#m / Abm
        let s = Settings { spelling: Spelling::Flats, ..Settings::default() };
        assert_eq!(s.key_name(8, true), "Abm");
        let s = Settings { spelling: Spelling::Sharps, ..Settings::default() };
        assert_eq!(s.key_name(3, false), "D#");
    }

    #[test]
    fn quality_ranks_lossy_to_masters() {
        let order = ["Lossy", "Atmos", "Lossless", "Hi-Res", "DSD", "Atmos master"];
        assert!(order.windows(2).all(|w| tier_rank(w[0]) < tier_rank(w[1])));
        let mut a = analysis(120.0);
        a.tier = "Hi-Res".into();
        a.quality = "FLAC · 96 kHz · 24-bit · stereo · 3200 kbps".into();
        let mut b = a.clone();
        b.quality = "FLAC · 48 kHz · 24-bit · stereo · 1600 kbps".into();
        assert!(quality_key(&a) > quality_key(&b));
    }

}
