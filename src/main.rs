#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Otodori: drag-and-drop BPM / key / quality checker for DJs.

mod analyze;
mod update;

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
const ICON_PNG: &[u8] = include_bytes!("../assets/icon.png");

/// Anything else (lyrics, cover art, cue sheets, ...) is ignored when dropped.
const EXTS: [&str; 24] = [
    "mp4", "m4a", "m4b", "mov", "flac", "wav", "wave", "bwf", "caf", "mp3", "aiff", "aif", "ogg", "oga",
    "opus", "aac", "ac3", "ec3", "eac3", "mka", "mkv", "webm", "dsf", "dff",
];

const GOLD: Color32 = Color32::from_rgb(245, 190, 60);
const ACCENT: Color32 = Color32::from_rgb(90, 170, 255);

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

fn main() -> eframe::Result {
    // CLI mode: otodori <file>... prints results and exits; otodori --gui <file>... opens the window with them.
    let mut args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    let open_settings = args.iter().any(|a| a.as_os_str() == "--settings");
    args.retain(|a| a.as_os_str() != "--settings");
    let gui = open_settings || args.first().is_some_and(|a| a.as_os_str() == "--gui");
    if args.first().is_some_and(|a| a.as_os_str() == "--gui") {
        args.remove(0);
    }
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
            match analyze::analyze(&path) {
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
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(APP_NAME)
            .with_inner_size([1240.0, 640.0])
            .with_min_inner_size([640.0, 320.0])
            .with_icon(Arc::new(eframe::icon_data::from_png_bytes(ICON_PNG).unwrap_or_default()))
            .with_drag_and_drop(true),
        ..Default::default()
    };
    eframe::run_native(
        APP_NAME,
        options,
        Box::new(move |cc| {
            let mut app = App::new(cc.egui_ctx.clone());
            app.show_settings = open_settings;
            if !args.is_empty() {
                app.handle_drop(args);
            }
            Ok(Box::new(app))
        }),
    )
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
    fn get(&self, path: &Path) -> Option<&CacheEntry> {
        let e = self.map.get(&path_key(path))?;
        let (size, mtime) = file_sig(path)?;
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
}

/// (column, header, config id, shown by default, initial width). Shift / KeyAt only exist while matching.
const COLS: [(Col, &str, &str, bool, f32); 26] = [
    (Col::Star, "★", "star", true, 26.0),
    (Col::Bpm, "BPM", "bpm", true, 58.0),
    (Col::Key, "Key", "key", true, 50.0),
    (Col::Camelot, "Camelot", "camelot", true, 64.0),
    (Col::Shift, "To match", "", true, 86.0),
    (Col::KeyAt, "Key when matched", "", true, 130.0),
    (Col::Length, "Length", "length", true, 54.0),
    (Col::Rating, "Rating", "rating", true, 84.0),
    (Col::Quality, "Quality", "quality", true, 96.0),
    (Col::Format, "Format", "format", true, 280.0),
    (Col::Title, "Title", "title", true, 230.0),
    (Col::Artist, "Artist", "artist", true, 160.0),
    (Col::Album, "Album", "album", false, 160.0),
    (Col::Tags, "Tags", "tags", true, 180.0),
    (Col::File, "File", "file", false, 240.0),
    (Col::Size, "Size", "size", true, 76.0),
    (Col::Codec, "Codec", "codec", false, 90.0),
    (Col::Rate, "Sample rate", "rate", false, 84.0),
    (Col::Bits, "Bit depth", "bits", false, 66.0),
    (Col::Channels, "Channels", "channels", false, 120.0),
    (Col::Bitrate, "Bitrate", "bitrate", false, 86.0),
    (Col::Year, "Year", "year", false, 48.0),
    (Col::Genre, "Genre", "genre", false, 120.0),
    (Col::Folder, "Folder", "folder", false, 180.0),
    (Col::Modified, "Modified", "modified", false, 88.0),
    (Col::Path, "Path", "path", false, 360.0),
];

fn header_name(col: Col, settings: &Settings) -> &'static str {
    match (col, settings.wheel) {
        (Col::Camelot, WheelNotation::OpenKey) => "Open Key",
        _ => COLS.iter().find(|c| c.0 == col).map_or("", |c| c.1),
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

struct Tab {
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
    /// While renaming: (text being edited, name before editing, focus requested).
    rename: Option<(String, bool)>,
}

impl Tab {
    fn new(name: String) -> Self {
        Self {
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
        }
    }

    fn is_default_name(&self) -> bool {
        self.name == "Tracks" || (self.name.starts_with("Tab ") && self.name[4..].parse::<u32>().is_ok())
    }
}

#[derive(Serialize, Deserialize)]
struct SessionTab {
    name: String,
    color: Option<[u8; 3]>,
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
    Match { pct: (ratio - 1.0) * 100.0, mult, tonic, cents, compatible }
}

fn tier_rank(tier: &str) -> f32 {
    match tier {
        "Lossy" => 0.0,
        "Lossless" => 1.0,
        "Hi-Res" => 2.0,
        "DSD" => 2.5,
        "ADM" | "Atmos" => 3.0,
        _ => 4.0,
    }
}

fn tier_color(tier: &str, weak: Color32) -> Color32 {
    match tier {
        "Atmos" | "Atmos master" | "ADM" => ACCENT,
        "Hi-Res" => Color32::from_rgb(235, 190, 70),
        "DSD" => Color32::from_rgb(200, 140, 255),
        "Lossless" => Color32::from_rgb(110, 200, 120),
        _ => weak,
    }
}

enum SortVal {
    Num(f32),
    Text(String),
}

/// One visible row: index into the tab's rows plus its derived values.
struct Item {
    idx: usize,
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
        Col::Quality => Num(tier_rank(&a.tier)),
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
    Clear,
    Reanalyze(u64),
    ToggleStar(PathBuf),
    SetRating(PathBuf, u8),
    EditTags(PathBuf),
}

struct TagEdit {
    path: PathBuf,
    title: String,
    file_tags: Vec<String>,
    text: String,
}

// ---------------------------------------------------------------- app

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

/// A gear drawn as an outline, so it looks the same on every platform's fonts.
fn gear_button(ui: &mut egui::Ui) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(26.0, 26.0), egui::Sense::click());
    let color = if resp.hovered() { ui.visuals().strong_text_color() } else { ui.visuals().text_color() };
    if resp.hovered() {
        ui.painter().rect_filled(rect, 6.0, ui.visuals().widgets.hovered.weak_bg_fill);
    }
    let c = rect.center();
    let (teeth, r_out, r_in) = (8usize, 8.6f32, 6.4f32);
    let n = teeth * 4;
    let pts: Vec<egui::Pos2> = (0..n)
        .map(|i| {
            // Each tooth: two points on the outer radius, then two on the inner one.
            let a = (i as f32 + 0.5) / n as f32 * std::f32::consts::TAU;
            let r = if i % 4 < 2 { r_out } else { r_in };
            c + egui::vec2(a.cos(), a.sin()) * r
        })
        .collect();
    let stroke = egui::Stroke::new(1.5, color);
    ui.painter().add(egui::Shape::closed_line(pts, stroke));
    ui.painter().circle_stroke(c, 2.6, stroke);
    resp
}

enum JobKind {
    Full,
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
    ctx: egui::Context,
}

impl App {
    fn new(ctx: egui::Context) -> Self {
        let settings = Settings::load();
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
                    JobKind::Full => {
                        let big = std::fs::metadata(&path).is_ok_and(|m| m.len() > BIG_FILE);
                        let _gate = big.then(|| BIG_GATE.lock().unwrap_or_else(|e| e.into_inner()));
                        analyze::analyze(&path)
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
                ctx.request_repaint();
            });
        }
        let mut app = Self {
            tabs: vec![Tab::new("Tracks".into())],
            active: 0,
            settings,
            applied: None,
            show_settings: false,
            drag_col: None,
            tag_edit: None,
            jobs: tx,
            results: res_rx,
            next_id: 0,
            cache: Cache::load("cache.json"),
            library: Library::load("library.json"),
            last_session: String::new(),
            last_session_check: Instant::now(),
            zoom_edit: None,
            update: Arc::new(Mutex::new(UpdState::Idle)),
            update_progress: Arc::default(),
            icon: None,
            ctx: ctx.clone(),
        };
        if let Ok(icon) = eframe::icon_data::from_png_bytes(ICON_PNG) {
            let img = egui::ColorImage::from_rgba_unmultiplied([icon.width as usize, icon.height as usize], &icon.rgba);
            app.icon = Some(ctx.load_texture("otodori-icon", img, egui::TextureOptions::LINEAR));
        }
        if app.settings.restore_session {
            app.restore_session();
        }
        if app.settings.auto_check_updates && now_secs().saturating_sub(app.settings.last_update_check) > 6 * 3600 {
            app.settings.last_update_check = now_secs();
            app.check_updates();
        }
        app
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

    fn add_to(&mut self, tab: usize, paths: &[PathBuf]) {
        for path in collect(paths) {
            if self.tabs[tab].rows.iter().any(|r| r.path == path) {
                continue;
            }
            let name = analyze::clean_text(
                &path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned()),
            );
            let (uid, job) = (self.id(), self.id());
            let (state, bpm_mult, kind) = match self.cache.get(&path) {
                Some(e) if e.analysis.meta_version < analyze::META_VERSION => {
                    (State::Done(e.analysis.clone()), e.bpm_mult, Some(JobKind::Tags(Box::new(e.analysis.clone()))))
                }
                Some(e) => (State::Done(e.analysis.clone()), e.bpm_mult, None),
                None => (State::Pending, 1.0, Some(JobKind::Full)),
            };
            let (size, mtime) = file_sig(&path).map_or((0, 0), |(s, m)| (s, m / 1_000_000_000));
            self.tabs[tab].rows.push(Row { uid, job, path: path.clone(), name, state, bpm_mult, size, mtime });
            if let Some(kind) = kind {
                let _ = self.jobs.send((job, path, kind));
            }
        }
    }

    /// Loose files go into the active tab; each folder gets a tab named after it
    /// (reusing the active tab when it is still empty).
    fn handle_drop(&mut self, paths: Vec<PathBuf>) {
        let (dirs, files): (Vec<PathBuf>, Vec<PathBuf>) = paths.into_iter().partition(|p| p.is_dir());
        if !files.is_empty() {
            self.add_to(self.active, &files);
        }
        for dir in dirs {
            let name = analyze::clean_text(
                &dir.file_name().map_or_else(|| dir.display().to_string(), |n| n.to_string_lossy().into_owned()),
            );
            let tab = if self.tabs[self.active].rows.is_empty() {
                let t = &mut self.tabs[self.active];
                if t.is_default_name() {
                    t.name = name;
                }
                self.active
            } else if let Some(i) = self.tabs.iter().position(|t| t.name == name) {
                i
            } else {
                self.new_tab(name)
            };
            self.add_to(tab, &[dir]);
            self.active = tab;
        }
    }

    fn new_tab(&mut self, name: String) -> usize {
        self.tabs.push(Tab::new(name));
        self.tabs.len() - 1
    }

    fn next_tab_name(&self) -> String {
        (self.tabs.len() + 1..).map(|n| format!("Tab {n}")).find(|n| !self.tabs.iter().any(|t| &t.name == n)).unwrap()
    }

    fn close_tab(&mut self, i: usize) {
        self.tabs.remove(i);
        if self.tabs.is_empty() {
            self.tabs.push(Tab::new("Tracks".into()));
        }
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
                    paths: t.rows.iter().map(|r| path_key(&r.path)).collect(),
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
            let t = &mut self.tabs[i];
            (t.color, t.speed, t.key_lock) = (st.color, st.speed, st.key_lock);
            let paths: Vec<PathBuf> = st.paths.iter().map(PathBuf::from).filter(|p| p.exists()).collect();
            self.add_to(i, &paths);
        }
        self.active = s.active.min(self.tabs.len() - 1);
    }

    fn save_session(&mut self, force: bool) {
        if !force && self.last_session_check.elapsed() < Duration::from_secs(3) {
            return;
        }
        self.last_session_check = Instant::now();
        let session = if self.settings.restore_session { self.session() } else { Session { tabs: vec![], active: 0 } };
        let json = serde_json::to_string(&session).unwrap_or_default();
        if json != self.last_session && write_config("session.json", &session) {
            self.last_session = json;
        }
    }

    fn apply(&mut self, action: Action) {
        let active = self.active;
        match action {
            Action::Remove(uid) => self.tabs[active].rows.retain(|r| r.uid != uid),
            Action::RemoveErrors => self.tabs[active].rows.retain(|r| !matches!(r.state, State::Failed(_))),
            Action::Clear => {
                self.tabs[active].rows.clear();
                self.tabs[active].reference = None;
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
                let _ = self.jobs.send((job, path, JobKind::Full));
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
                if !self.tabs[dest].rows.iter().any(|r| r.path == row.path) {
                    self.tabs[dest].rows.push(row);
                }
                if remove {
                    self.tabs[active].rows.retain(|r| r.uid != uid);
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

    fn tab_bar(&mut self, ui: &mut egui::Ui) {
        let mut restart_now = false;
        let mut close = None;
        let mut select = None;
        let mut new_tab = false;
        let visuals = ui.visuals().clone();
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            for i in 0..self.tabs.len() {
                // ---- rename in place: Enter keeps the new name, Esc goes back to the old one
                if let Some((buf, focused)) = &mut self.tabs[i].rename {
                    let id = ui.scope_id().with(("tab-rename", i));
                    let r = ui.add(egui::TextEdit::singleline(buf).id(id).desired_width(150.0).font(egui::TextStyle::Body));
                    if !*focused {
                        r.request_focus();
                        let mut state = egui::text_edit::TextEditState::load(ui.ctx(), id).unwrap_or_default();
                        let all = egui::text::CCursorRange::two(
                            egui::text::CCursor::new(0),
                            egui::text::CCursor::new(buf.chars().count()),
                        );
                        state.cursor.set_char_range(Some(all));
                        state.store(ui.ctx(), id);
                        *focused = true;
                    }
                    let (enter, esc) = ui.input(|inp| (inp.key_pressed(egui::Key::Enter), inp.key_pressed(egui::Key::Escape)));
                    if esc {
                        self.tabs[i].rename = None;
                    } else if enter || r.lost_focus() {
                        let new = buf.trim().to_string();
                        if !new.is_empty() {
                            self.tabs[i].name = new;
                        }
                        self.tabs[i].rename = None;
                    }
                    continue;
                }

                // ---- the tab itself
                let tab = &self.tabs[i];
                let is_active = self.active == i;
                let base = tab.color.map(|[r, g, b]| Color32::from_rgb(r, g, b));
                let fill = match (base, is_active) {
                    (Some(c), true) => c,
                    (Some(c), false) => c.gamma_multiply(0.35),
                    (None, true) => visuals.selection.bg_fill,
                    (None, false) => visuals.faint_bg_color,
                };
                let text_color = match (base, is_active) {
                    (Some(c), true) => {
                        let luma = 0.299 * c.r() as f32 + 0.587 * c.g() as f32 + 0.114 * c.b() as f32;
                        if luma > 150.0 { Color32::BLACK } else { Color32::WHITE }
                    }
                    (None, true) => visuals.strong_text_color(),
                    _ => visuals.text_color(),
                };
                let font = egui::FontId::proportional(13.5);
                let name_g = ui.painter().layout_no_wrap(tab.name.clone(), font.clone(), text_color);
                let count_g = ui.painter().layout_no_wrap(
                    tab.rows.len().to_string(),
                    egui::FontId::proportional(11.5),
                    text_color.gamma_multiply(0.65),
                );
                let (pad, close_w, h) = (10.0, 16.0, 26.0);
                let width = pad + name_g.size().x + 6.0 + count_g.size().x + 4.0 + close_w + 6.0;
                let (rect, resp) = ui.allocate_exact_size(egui::vec2(width, h), egui::Sense::click());
                let painter = ui.painter_at(rect.expand(1.0));
                let hovered = resp.hovered() || resp.context_menu_opened();
                let fill = if hovered && !is_active { fill.gamma_multiply(1.6) } else { fill };
                painter.rect_filled(rect, 6.0, fill);
                let cy = rect.center().y;
                painter.galley(egui::pos2(rect.left() + pad, cy - name_g.size().y / 2.0), name_g.clone(), text_color);
                painter.galley(
                    egui::pos2(rect.left() + pad + name_g.size().x + 6.0, cy - count_g.size().y / 2.0),
                    count_g,
                    text_color,
                );
                let close_rect = egui::Rect::from_center_size(egui::pos2(rect.right() - 6.0 - close_w / 2.0, cy), egui::vec2(close_w, close_w));
                let pointer = ui.input(|inp| inp.pointer.hover_pos());
                let over_close = hovered && pointer.is_some_and(|p| close_rect.contains(p));
                if hovered {
                    if over_close {
                        painter.rect_filled(close_rect, 4.0, text_color.gamma_multiply(0.18));
                    }
                    painter.text(close_rect.center(), egui::Align2::CENTER_CENTER, "×", egui::FontId::proportional(15.0), text_color);
                }
                if resp.clicked() {
                    if over_close { close = Some(i) } else { select = Some(i) }
                }
                if resp.middle_clicked() {
                    close = Some(i);
                }
                if resp.double_clicked() && !over_close {
                    let name = self.tabs[i].name.clone();
                    self.tabs[i].rename = Some((name, false));
                }
                let resp = resp.on_hover_text("double-click to rename · right-click for colour");
                resp.context_menu(|ui| {
                    if ui.button("Rename").clicked() {
                        let name = self.tabs[i].name.clone();
                        self.tabs[i].rename = Some((name, false));
                        ui.close();
                    }
                    ui.menu_button("Colour", |ui| {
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
                        ui.label("Custom");
                        let [r, g, b] = self.tabs[i].color.unwrap_or([90, 170, 255]);
                        let mut c = Color32::from_rgb(r, g, b);
                        if egui::widgets::color_picker::color_picker_color32(ui, &mut c, egui::widgets::color_picker::Alpha::Opaque) {
                            self.tabs[i].color = Some([c.r(), c.g(), c.b()]);
                        }
                        ui.separator();
                        if ui.button("No colour").clicked() {
                            self.tabs[i].color = None;
                            ui.close();
                        }
                    });
                    ui.separator();
                    if ui.button("Close tab").clicked() {
                        close = Some(i);
                        ui.close();
                    }
                });
            }
            let plus = egui::Button::new(RichText::new("+").size(18.0)).frame(false);
            if ui.add(plus).on_hover_text("New tab").clicked() {
                new_tab = true;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if gear_button(ui).on_hover_text("Settings").clicked() {
                    self.show_settings = true;
                }
                match self.update_state() {
                    UpdState::Available(r) => {
                        let b = egui::Button::new(RichText::new(format!("⬆ Update to {}", r.version)).color(Color32::WHITE)).fill(ACCENT);
                        let notes = if r.notes.trim().is_empty() { "What's new is on the release page".to_string() } else { r.notes.clone() };
                        if ui.add(b).on_hover_text(notes).clicked() {
                            if r.asset.is_some() { self.install_update(r) } else { ui.ctx().open_url(egui::OpenUrl::new_tab(r.page)) }
                        }
                    }
                    UpdState::Downloading(total) => {
                        let done = self.update_progress.load(std::sync::atomic::Ordering::Relaxed);
                        let pct = if total > 0 { done as f32 / total as f32 * 100.0 } else { 0.0 };
                        ui.label(RichText::new(format!("Updating… {pct:.0} %")).weak());
                        ui.spinner();
                    }
                    UpdState::Installed(v) => {
                        let b = egui::Button::new(RichText::new(format!("Restart to use {v}")).color(Color32::WHITE)).fill(ACCENT);
                        if ui.add(b).on_hover_text("the update is installed; it starts with the next launch").clicked() {
                            restart_now = true;
                        }
                    }
                    _ => {}
                }
            });
        });
        if let Some(i) = select {
            self.active = i;
        }
        if new_tab {
            let n = self.next_tab_name();
            self.active = self.new_tab(n);
        }
        if let Some(i) = close {
            self.close_tab(i);
        }
        if restart_now {
            let ctx = ui.ctx().clone();
            self.restart(&ctx);
        }
    }

    fn settings_window(&mut self, ctx: &egui::Context) {
        if !self.show_settings {
            return;
        }
        let mut open = true;
        let mut check_now = false;
        let mut install_now: Option<update::Release> = None;
        let mut restart_now = false;
        let mut clear_cache = false;
        let mut reset_columns = false;
        egui::Window::new(RichText::new("Settings").strong())
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .scroll([false, true])
            .max_height((ctx.content_rect().height() - 80.0).max(200.0))
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .show(ctx, |ui| {
                // ---- header: logo, name, version
                ui.horizontal(|ui| {
                    if let Some(icon) = &self.icon {
                        ui.add(egui::Image::new((icon.id(), egui::vec2(44.0, 44.0))).corner_radius(10.0));
                    }
                    ui.vertical(|ui| {
                        ui.label(RichText::new(APP_NAME).size(22.0).strong());
                        ui.horizontal(|ui| {
                            ui.weak(format!("Version {}", update::VERSION));
                            ui.weak("·");
                            ui.weak("AGPL-3.0");
                            ui.weak("·");
                            ui.hyperlink_to("GitHub", format!("https://github.com/{}", update::REPO));
                        });
                    });
                });
                ui.separator();
                let update_state = self.update.lock().map(|s| s.clone()).unwrap_or(UpdState::Idle);
                let zoom_edit = &mut self.zoom_edit;
                let s = &mut self.settings;
                egui::Grid::new("settings").num_columns(2).spacing([24.0, 10.0]).show(ui, |ui| {
                    ui.strong("Appearance");
                    ui.end_row();
                    ui.label("Theme");
                    ui.horizontal(|ui| {
                        ui.selectable_value(&mut s.theme, ThemeChoice::System, "System");
                        ui.selectable_value(&mut s.theme, ThemeChoice::Dark, "Dark");
                        ui.selectable_value(&mut s.theme, ThemeChoice::Light, "Light");
                    });
                    ui.end_row();
                    ui.label("Interface size");
                    ui.horizontal(|ui| {
                        // The new size is applied when you let go (or press Enter), so the window
                        // doesn't rescale under the mouse while dragging.
                        let edit = zoom_edit.get_or_insert(s.zoom);
                        let r = ui.add(
                            egui::Slider::new(edit, 0.7..=1.8)
                                .step_by(0.05)
                                .custom_formatter(|v, _| format!("{:.0} %", v * 100.0))
                                .custom_parser(|t| t.trim().trim_end_matches('%').trim().parse::<f64>().ok().map(|v| v / 100.0)),
                        );
                        let busy = r.dragged() || r.has_focus() || (r.hovered() && ui.input(|i| i.pointer.primary_down()));
                        if !busy && (*edit - s.zoom).abs() > 1e-4 {
                            s.zoom = *edit;
                        }
                        if (s.zoom - 1.0).abs() > 1e-4 && ui.small_button("100 %").clicked() {
                            s.zoom = 1.0;
                            *edit = 1.0;
                        }
                    });
                    ui.end_row();

                    ui.strong("Keys");
                    ui.end_row();
                    ui.label("Key names");
                    ui.horizontal(|ui| {
                        ui.selectable_value(&mut s.spelling, Spelling::Mixed, "Mixed (Db, F#m)");
                        ui.selectable_value(&mut s.spelling, Spelling::Sharps, "Sharps (C#)");
                        ui.selectable_value(&mut s.spelling, Spelling::Flats, "Flats (Db)");
                    });
                    ui.end_row();
                    ui.label("Key wheel");
                    ui.horizontal(|ui| {
                        ui.selectable_value(&mut s.wheel, WheelNotation::Camelot, "Camelot (8A)");
                        ui.selectable_value(&mut s.wheel, WheelNotation::OpenKey, "Open Key (1m)");
                    });
                    ui.end_row();

                    ui.strong("Tempo");
                    ui.end_row();
                    ui.label("Show BPM in range").on_hover_text(
                        "Detected tempos are doubled or halved into this range,\nso a 87.5 BPM read of a 175 BPM track shows as 175.",
                    );
                    let current = TEMPO_FLOORS.iter().find(|f| f.0 == s.tempo_floor).map_or("Custom", |f| f.1);
                    egui::ComboBox::from_id_salt("tempo-range").selected_text(current).show_ui(ui, |ui| {
                        for (v, label) in TEMPO_FLOORS {
                            ui.selectable_value(&mut s.tempo_floor, v, label);
                        }
                    });
                    ui.end_row();

                    ui.strong("Library");
                    ui.end_row();
                    ui.label("Reopen tabs on launch");
                    ui.checkbox(&mut s.restore_session, "");
                    ui.end_row();
                    ui.label("Analysis threads");
                    ui.horizontal(|ui| {
                        let auto = s.threads == 0;
                        ui.add(egui::DragValue::new(&mut s.threads).range(0..=32).custom_formatter(|v, _| {
                            if v == 0.0 { "auto".into() } else { format!("{v:.0}") }
                        }));
                        ui.weak(if auto { "applies on next launch" } else { "applies on next launch" });
                    });
                    ui.end_row();
                    ui.label("Analysis cache");
                    ui.horizontal(|ui| {
                        ui.label(format!("{} files", self.cache.map.len()));
                        if ui.button("Clear").on_hover_text("forget all saved BPM / key results").clicked() {
                            clear_cache = true;
                        }
                    });
                    ui.end_row();
                    ui.label("Your stars, ratings and tags");
                    ui.label(format!("{} files", self.library.map.len()));
                    ui.end_row();
                    ui.label("Columns");
                    if ui.button("Reset layout").clicked() {
                        reset_columns = true;
                    }
                    ui.end_row();

                    ui.strong("Updates");
                    ui.end_row();
                    ui.label("Check automatically");
                    ui.checkbox(&mut s.auto_check_updates, "").on_hover_text("look for a new version on launch (at most every 6 hours)");
                    ui.end_row();
                    ui.label("Install automatically");
                    ui.checkbox(&mut s.auto_install_updates, "").on_hover_text("download new versions in the background; they start on the next launch");
                    ui.end_row();
                    ui.label("");
                    ui.horizontal(|ui| {
                        let busy = matches!(update_state, UpdState::Checking | UpdState::Downloading(_));
                        if ui.add_enabled(!busy, egui::Button::new("Check for updates")).clicked() {
                            check_now = true;
                        }
                        match &update_state {
                            UpdState::Idle => {}
                            UpdState::Checking => {
                                ui.spinner();
                                ui.weak("checking…");
                            }
                            UpdState::UpToDate => {
                                ui.label(RichText::new("✔ You're up to date").color(Color32::from_rgb(110, 200, 120)));
                            }
                            UpdState::Available(r) => {
                                ui.label(format!("{} is available", r.version));
                                if r.asset.is_some() {
                                    if ui.button("Install").clicked() {
                                        install_now = Some(r.clone());
                                    }
                                } else {
                                    ui.hyperlink_to("Download", &r.page);
                                }
                            }
                            UpdState::Downloading(_) => {
                                ui.spinner();
                                ui.weak("downloading…");
                            }
                            UpdState::Installed(v) => {
                                ui.label(format!("{v} installed"));
                                if ui.button("Restart now").clicked() {
                                    restart_now = true;
                                }
                            }
                            UpdState::Failed(e) => {
                                ui.label(RichText::new(e).color(ui.visuals().warn_fg_color));
                            }
                        }
                    });
                    ui.end_row();
                });
                ui.add_space(6.0);
                if let Some(dir) = config_dir() {
                    ui.horizontal(|ui| {
                        ui.weak("Data folder:");
                        if ui.link(dir.display().to_string()).clicked() {
                            open_path(&dir);
                        }
                    });
                }
            });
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
            self.restart(ctx);
        }
        if !open || ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.show_settings = false;
            self.zoom_edit = None;
        }
    }

    fn tag_editor(&mut self, ctx: &egui::Context) {
        let Some(te) = &mut self.tag_edit else { return };
        let suggestions = self.library.all_tags();
        let mut save = false;
        let resp = egui::Modal::new(egui::Id::unique("tag-editor")).show(ctx, |ui| {
            ui.set_width(420.0);
            ui.heading("Tags");
            ui.weak(&te.title);
            ui.add_space(6.0);
            if !te.file_tags.is_empty() {
                ui.horizontal_wrapped(|ui| {
                    ui.weak("From the file:");
                    for t in &te.file_tags {
                        chip(ui, t, false);
                    }
                });
            }
            ui.label("Your tags (comma separated)");
            let r = ui.add(egui::TextEdit::singleline(&mut te.text).desired_width(f32::INFINITY).hint_text("warm-up, vocal, peak time…"));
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
                    ui.weak("Add:");
                    for t in others {
                        if chip(ui, t, true).clicked() {
                            let mut c = current.clone();
                            c.push(t.clone());
                            te.text = c.join(", ");
                        }
                    }
                });
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("Save").clicked() {
                    save = true;
                }
                if ui.button("Cancel").clicked() {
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
        let prev = self.applied.clone();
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
        write_config("settings.json", &self.settings);
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.apply_settings(&ctx);

        // Results from the workers; a job can have rows in several tabs.
        while let Ok((job, result)) = self.results.try_recv() {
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

        let mut action: Option<Action> = None;
        egui::CentralPanel::default().show(ui, |ui| {
            self.tab_bar(ui);
            ui.separator();
            let active = self.active;
            let tab_names: Vec<(usize, String)> = self
                .tabs
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != active)
                .map(|(i, t)| (i, t.name.clone()))
                .collect();
            let settings = &mut self.settings;
            let library = &self.library;
            let drag_col = &mut self.drag_col;
            let tab = &mut self.tabs[active];

            if tab.rows.is_empty() {
                ui.centered_and_justified(|ui| {
                    ui.label(
                        RichText::new("Drop audio files or folders here\n.mp4  .m4a (AAC / ALAC / Atmos)  .flac  .wav  .dsf / .dff (DSD)")
                            .size(20.0)
                            .weak(),
                    );
                });
                return;
            }

            // ---- filter bar
            let pending = tab.rows.iter().filter(|r| matches!(r.state, State::Pending)).count();
            let tab_tags: Vec<String> = {
                let mut v: Vec<String> = Vec::new();
                for row in &tab.rows {
                    let user = library.get(&row.path);
                    let file_tags = match &row.state {
                        State::Done(a) => a.tags.clone(),
                        _ => Vec::new(),
                    };
                    for t in user.tags.into_iter().chain(file_tags) {
                        if !v.contains(&t) {
                            v.push(t);
                        }
                    }
                }
                v.sort_by_key(|t| fold(t));
                v
            };
            tab.tag_filter.retain(|t| tab_tags.contains(t));
            ui.horizontal_wrapped(|ui| {
                ui.add(egui::TextEdit::singleline(&mut tab.search).hint_text("Search title, artist, tag, key…").desired_width(200.0));
                if !tab.search.is_empty() && ui.small_button("×").clicked() {
                    tab.search.clear();
                }
                ui.separator();
                ui.label("BPM");
                let any = |v: f64, _: std::ops::RangeInclusive<usize>| if v <= 0.0 { "any".to_string() } else { format!("{v:.0}") };
                ui.add(egui::DragValue::new(&mut tab.bpm_lo).range(0.0..=300.0).speed(0.5).custom_formatter(any))
                    .on_hover_text("minimum BPM (drag or type; 0 = any)");
                ui.label("–");
                ui.add(egui::DragValue::new(&mut tab.bpm_hi).range(0.0..=300.0).speed(0.5).custom_formatter(any))
                    .on_hover_text("maximum BPM (drag or type; 0 = any)");
                ui.separator();
                let star_text = RichText::new(if tab.star_only { "★" } else { "☆" }).color(if tab.star_only { GOLD } else { ui.visuals().text_color() });
                ui.toggle_value(&mut tab.star_only, star_text).on_hover_text("starred only");
                let rating_label = if tab.min_rating == 0 { "Rating: any".to_string() } else { format!("Rating ≥ {}", "★".repeat(tab.min_rating as usize)) };
                egui::ComboBox::from_id_salt(("min-rating", active)).selected_text(rating_label).width(110.0).show_ui(ui, |ui| {
                    ui.selectable_value(&mut tab.min_rating, 0, "any");
                    for r in 1..=5u8 {
                        ui.selectable_value(&mut tab.min_rating, r, "★".repeat(r as usize));
                    }
                });
                let tag_label = match tab.tag_filter.len() {
                    0 => "Tags".to_string(),
                    1 => format!("Tag: {}", tab.tag_filter[0]),
                    n => format!("Tags: {n}"),
                };
                ui.menu_button(tag_label, |ui| {
                    if tab_tags.is_empty() {
                        ui.weak("No tags yet — right-click a track → Edit tags");
                    }
                    for t in &tab_tags {
                        let mut on = tab.tag_filter.contains(t);
                        if ui.checkbox(&mut on, t).changed() {
                            if on { tab.tag_filter.push(t.clone()) } else { tab.tag_filter.retain(|x| x != t) }
                        }
                    }
                    if !tab.tag_filter.is_empty() && ui.button("Clear tag filter").clicked() {
                        tab.tag_filter.clear();
                        ui.close();
                    }
                });
                ui.separator();
                ui.label("Speed");
                ui.add(egui::DragValue::new(&mut tab.speed).range(-50.0..=100.0).speed(0.1).fixed_decimals(1).suffix(" %"))
                    .on_hover_text("play every track this much faster or slower: BPM and key are shown as they would sound");
                if tab.speed != 0.0 {
                    let st = 12.0 * (1.0 + tab.speed / 100.0).log2();
                    ui.weak(if tab.key_lock { "key locked".to_string() } else { format!("{st:+.2} st") });
                    if ui.small_button("reset").clicked() {
                        tab.speed = 0.0;
                    }
                }
                ui.checkbox(&mut tab.key_lock, "Key lock")
                    .on_hover_text("on: changing speed keeps the key (like key lock on a deck)\noff: speeding up raises the key");
                ui.separator();
                ui.menu_button("Columns", |ui| {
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
                if ui.button("Clear").clicked() {
                    action = Some(Action::Clear);
                }
                if pending > 0 {
                    ui.spinner();
                    ui.label(format!("analysing {pending}…"));
                }
            });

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

            // ---- filter + sort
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
                if tab.bpm_lo > 0.0 || tab.bpm_hi > 0.0 {
                    let Some(e) = &e else { continue };
                    if (tab.bpm_lo > 0.0 && e.bpm < tab.bpm_lo - 0.05) || (tab.bpm_hi > 0.0 && e.bpm > tab.bpm_hi + 0.05) {
                        continue;
                    }
                }
                if ref_eff.is_some() && !is_ref {
                    let Some(m) = &m else { continue };
                    if m.pct.abs() > tab.tolerance + 0.005 || (tab.key_match && !m.compatible) {
                        continue;
                    }
                }
                items.push(Item { idx, eff: e, m, user, rating, file_rating: from_file });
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
                                _ => Ordering::Equal,
                            };
                            if asc { o } else { o.reverse() }
                        }
                    });
                    items = keyed.into_iter().map(|(_, it)| it).collect();
                }
                // While matching: the reference first, then the closest tempos.
                None if ref_eff.is_some() => items.sort_by(|a, b| {
                    let k = |it: &Item| {
                        if tab.reference == Some(tab.rows[it.idx].uid) { -1.0 } else { it.m.map_or(f32::MAX, |m| m.pct.abs()) }
                    };
                    k(a).partial_cmp(&k(b)).unwrap_or(Ordering::Equal)
                }),
                None => {}
            }

            if let Some((r, title, artist)) = &ref_eff {
                ui.horizontal_wrapped(|ui| {
                    let who = if artist.is_empty() { title.clone() } else { format!("{artist} – {title}") };
                    ui.label(RichText::new("Matching").strong().color(ACCENT));
                    ui.label(RichText::new(format!(
                        "{who}   {:.1} BPM · {} · {}",
                        r.bpm,
                        settings.key_name(r.tonic, r.minor),
                        settings.wheel(r.tonic, r.minor)
                    )).strong());
                    ui.separator();
                    ui.label("tempo within ±");
                    ui.add(egui::DragValue::new(&mut tab.tolerance).range(0.0..=50.0).speed(0.1).fixed_decimals(1).suffix(" %"));
                    ui.checkbox(&mut tab.half_double, "½ / 2× tempo").on_hover_text("also match tracks at half or double the tempo");
                    ui.checkbox(&mut tab.key_match, "compatible key only")
                        .on_hover_text("same Camelot number, or one step away with the same letter");
                    if ui.button("Open in new tab").clicked() {
                        action = Some(Action::MatchesToTab(items.iter().map(|it| tab.rows[it.idx].uid).collect()));
                    }
                    if ui.button("Stop matching").clicked() {
                        action = Some(Action::SetReference(None));
                    }
                });
            }
            ui.horizontal(|ui| {
                let shown_bytes: u64 = items.iter().map(|it| tab.rows[it.idx].size).sum();
                ui.weak(format!(
                    "{} of {} shown · {} · click a header to sort · drag a header to reorder · right-click a row for more",
                    items.len(),
                    tab.rows.len(),
                    fmt_size(shown_bytes)
                ));
            });
            ui.separator();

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
            let rows = &tab.rows;
            let reference = tab.reference;
            let settings_ro: &Settings = settings;
            let visible_cols = settings_ro.visible();

            egui::ScrollArea::horizontal().id_salt("table-h").auto_shrink(false).show(ui, |ui| {
            let mut table = TableBuilder::new(ui)
                .id_salt(("tracks", salt))
                .striped(true)
                .resizable(true)
                .sense(egui::Sense::click())
                .cell_layout(egui::Layout::left_to_right(egui::Align::Center));
            for (i, c) in cols.iter().enumerate() {
                table = table.column(if i + 1 == cols.len() {
                    Column::remainder().at_least(80.0).clip(true)
                } else if c.0 == Col::Star {
                    Column::exact(c.1)
                } else {
                    Column::initial(c.1).at_least(36.0).clip(true)
                });
            }
            table
                .header(22.0, |mut header| {
                    for (col, _) in &cols {
                        let (rect, _) = header.col(|ui| {
                            let arrow = match sort {
                                Some((c, true)) if c == *col => " ⏶",
                                Some((c, false)) if c == *col => " ⏷",
                                _ => "",
                            };
                            let text = RichText::new(format!("{}{arrow}", header_name(*col, settings_ro))).strong();
                            let r = ui.add(egui::Label::new(text).selectable(false).sense(egui::Sense::click_and_drag()));
                            if r.clicked() {
                                sort = match sort {
                                    Some((c, true)) if c == *col => Some((*col, false)),
                                    Some((c, false)) if c == *col => None,
                                    _ => Some((*col, true)),
                                };
                            }
                            if r.drag_started() && visible_cols.contains(col) {
                                *drag_col = Some(*col);
                            }
                        });
                        header_rects.push((*col, rect));
                    }
                })
                .body(|body| {
                    body.rows(24.0, items.len(), |mut trow| {
                        let item = &items[trow.index()];
                        let row = &rows[item.idx];
                        trow.set_selected(reference == Some(row.uid));
                        let mut clickable: Vec<egui::Response> = Vec::new();
                        for (col, _) in &cols {
                            trow.col(|ui| cell(ui, *col, row, item, shifted, settings_ro, &mut clickable, &mut action));
                        }
                        trow.response().context_menu(|ui| row_menu(ui, row, item, reference, any_errors, &tab_names, settings_ro, &mut action));
                        for c in &clickable {
                            c.context_menu(|ui| row_menu(ui, row, item, reference, any_errors, &tab_names, settings_ro, &mut action));
                        }
                    });
                });
            });
            tab.sort = sort;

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
                        let x = if to > from { rect.right() } else { rect.left() };
                        painter.vline(x, rect.y_range(), egui::Stroke::new(3.0, ACCENT));
                    }
                    painter.text(p + egui::vec2(12.0, 14.0), egui::Align2::LEFT_TOP, header_name(dragged, settings), egui::FontId::proportional(13.0), Color32::WHITE);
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

        if let Some(a) = action {
            self.apply(a);
        }
        self.settings_window(&ctx);
        self.tag_editor(&ctx);

        if hovering_any {
            let rect = ctx.content_rect();
            let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("drop")));
            painter.rect_filled(rect, 0.0, Color32::from_black_alpha(170));
            let folders: Vec<String> = hovering.iter().filter(|p| p.is_dir()).filter_map(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).collect();
            let msg = match folders.len() {
                0 => format!("Drop to analyse into “{}”", self.tabs[self.active].name),
                1 => format!("Drop to open “{}” as a tab", analyze::clean_text(&folders[0])),
                n => format!("Drop to open {n} folders as tabs"),
            };
            painter.text(rect.center(), egui::Align2::CENTER_CENTER, msg, egui::FontId::proportional(26.0), Color32::WHITE);
        }
    }
}

fn plain(ui: &mut egui::Ui, text: impl Into<egui::WidgetText>) {
    ui.add(egui::Label::new(text).selectable(false).truncate());
}

fn chip(ui: &mut egui::Ui, text: &str, user: bool) -> egui::Response {
    let (bg, fg) = if user {
        (ACCENT.gamma_multiply(0.25), ui.visuals().strong_text_color())
    } else {
        (ui.visuals().widgets.inactive.bg_fill, ui.visuals().weak_text_color())
    };
    let label = egui::Label::new(RichText::new(format!(" {text} ")).size(12.0).background_color(bg).color(fg))
        .selectable(false)
        .sense(egui::Sense::click());
    ui.add(label)
}

/// A value that copies itself when clicked.
fn copyable(ui: &mut egui::Ui, text: String, shifted: bool, out: &mut Vec<egui::Response>) {
    let mut rich = RichText::new(&text).monospace().strong();
    if shifted {
        rich = rich.color(Color32::from_rgb(240, 160, 90));
    }
    let r = ui.add(egui::Label::new(rich).selectable(false).sense(egui::Sense::click())).on_hover_text("click to copy");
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
    out: &mut Vec<egui::Response>,
    action: &mut Option<Action>,
) {
    // Star, rating and tags work for every row, analysed or not.
    match col {
        Col::Star => {
            let (t, c) = if item.user.star { ("★", GOLD) } else { ("☆", ui.visuals().weak_text_color()) };
            let r = ui.add(egui::Label::new(RichText::new(t).size(15.0).color(c)).selectable(false).sense(egui::Sense::click()));
            if r.clicked() {
                *action = Some(Action::ToggleStar(row.path.clone()));
            }
            out.push(r.on_hover_text(if item.user.star { "unstar" } else { "star" }));
            return;
        }
        Col::Rating => {
            ui.spacing_mut().item_spacing.x = 0.0;
            let color = if item.file_rating { GOLD.gamma_multiply(0.55) } else { GOLD };
            for s in 1..=5u8 {
                let filled = s <= item.rating;
                let c = if filled { color } else { ui.visuals().weak_text_color().gamma_multiply(0.6) };
                let r = ui.add(egui::Label::new(RichText::new(if filled { "★" } else { "☆" }).size(13.0).color(c)).selectable(false).sense(egui::Sense::click()));
                if r.clicked() {
                    // Clicking the current rating again clears it.
                    let new = if !item.file_rating && item.rating == s { 0 } else { s };
                    *action = Some(Action::SetRating(row.path.clone(), new));
                }
                let r = if item.file_rating { r.on_hover_text("rating from the file's tags · click to set your own") } else { r };
                out.push(r);
            }
            return;
        }
        Col::Size => {
            plain(ui, RichText::new(fmt_size(row.size)).monospace());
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
                out.push(chip(ui, t, true));
                any = true;
            }
            for t in file_tags.iter().filter(|t| !item.user.tags.contains(t)) {
                out.push(chip(ui, t, false));
                any = true;
            }
            if !any {
                let r = ui.add(egui::Label::new(RichText::new("+ tag").weak().size(12.0)).selectable(false).sense(egui::Sense::click()));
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
                        let text = RichText::new("error").color(ui.visuals().error_fg_color);
                        ui.add(egui::Label::new(text).selectable(false)).on_hover_text(err);
                    }
                    _ => {
                        ui.spinner();
                    }
                },
                Col::Title | Col::File => plain(ui, row.name.as_str()),
                _ => {}
            }
            return;
        }
    };
    match col {
        Col::Bpm => copyable(ui, format!("{:.1}", e.bpm), shifted || row.bpm_mult != 1.0, out),
        Col::Key => copyable(ui, settings.key_name(e.tonic, e.minor).to_string(), shifted, out),
        Col::Camelot => copyable(ui, settings.wheel(e.tonic, e.minor), shifted, out),
        Col::Shift => {
            if let Some(m) = &item.m {
                let tag = if m.mult > 1.5 { "  2×" } else if m.mult < 0.75 { "  ½" } else { "" };
                plain(ui, RichText::new(format!("{:+.1} %{tag}", m.pct)).monospace());
            }
        }
        Col::KeyAt => {
            if let Some(m) = &item.m {
                let cents = if m.cents.abs() >= 25.0 { format!("  {:+.0}c", m.cents) } else { String::new() };
                let text = format!("{} · {}{cents}", settings.key_name(m.tonic, e.minor), settings.wheel(m.tonic, e.minor));
                let color = if m.compatible { Color32::from_rgb(110, 200, 120) } else { ui.visuals().weak_text_color() };
                plain(ui, RichText::new(text).color(color));
            }
        }
        Col::Length => plain(ui, fmt_duration(a.duration)),
        Col::Quality => {
            let color = tier_color(&a.tier, ui.visuals().weak_text_color());
            plain(ui, RichText::new(a.tier.as_str()).color(color).strong());
        }
        Col::Format => plain(ui, a.quality.as_str()),
        Col::Title => plain(ui, a.title.as_str()),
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
        Col::Star | Col::Rating | Col::Tags | Col::Size | Col::Modified | Col::Folder | Col::Path => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn row_menu(
    ui: &mut egui::Ui,
    row: &Row,
    item: &Item,
    reference: Option<u64>,
    any_errors: bool,
    tabs: &[(usize, String)],
    settings: &Settings,
    action: &mut Option<Action>,
) {
    if let (State::Done(a), Some(e)) = (&row.state, &item.eff) {
        if reference == Some(row.uid) {
            if ui.button("Stop matching").clicked() {
                *action = Some(Action::SetReference(None));
                ui.close();
            }
        } else if ui.button("Find songs that mix with this").clicked() {
            *action = Some(Action::SetReference(Some(row.uid)));
            ui.close();
        }
        ui.separator();
        let key = settings.key_name(e.tonic, e.minor);
        let wheel = settings.wheel(e.tonic, e.minor);
        if ui.button("Copy BPM, key and wheel").clicked() {
            ui.ctx().copy_text(format!("{:.1} BPM  {key}  {wheel}", e.bpm));
            ui.close();
        }
        if ui.button("Copy full row").clicked() {
            ui.ctx().copy_text(format!(
                "{:.1}\t{key}\t{wheel}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                e.bpm, fmt_duration(a.duration), a.tier, a.quality, a.title, a.artist, a.album, row.name
            ));
            ui.close();
        }
    }
    if let State::Failed(e) = &row.state {
        if ui.button("Copy error message").clicked() {
            ui.ctx().copy_text(e.clone());
            ui.close();
        }
    }
    ui.separator();
    let star = if item.user.star { "Unstar" } else { "Star" };
    if ui.button(star).clicked() {
        *action = Some(Action::ToggleStar(row.path.clone()));
        ui.close();
    }
    ui.menu_button("Rate", |ui| {
        for r in (1..=5u8).rev() {
            if ui.button("★".repeat(r as usize)).clicked() {
                *action = Some(Action::SetRating(row.path.clone(), r));
                ui.close();
            }
        }
        if ui.button("Clear my rating").clicked() {
            *action = Some(Action::SetRating(row.path.clone(), 0));
            ui.close();
        }
    });
    if ui.button("Edit tags…").clicked() {
        *action = Some(Action::EditTags(row.path.clone()));
        ui.close();
    }
    ui.separator();
    if !matches!(row.state, State::Pending) && ui.button("Re-analyse").on_hover_text("ignore the cached result").clicked() {
        *action = Some(Action::Reanalyze(row.uid));
        ui.close();
    }
    if ui.button("Copy file path").clicked() {
        ui.ctx().copy_text(row.path.display().to_string());
        ui.close();
    }
    if ui.button(REVEAL_LABEL).clicked() {
        reveal(&row.path);
        ui.close();
    }
    if let Some(e) = &item.eff {
        ui.separator();
        if ui.button(format!("Double BPM ({:.1})", e.bpm * 2.0)).clicked() {
            *action = Some(Action::ScaleBpm(row.uid, 2.0));
            ui.close();
        }
        if ui.button(format!("Halve BPM ({:.1})", e.bpm / 2.0)).clicked() {
            *action = Some(Action::ScaleBpm(row.uid, 0.5));
            ui.close();
        }
    }
    ui.separator();
    for (label, remove) in [("Copy to tab", false), ("Move to tab", true)] {
        ui.menu_button(label, |ui| {
            for (i, name) in tabs {
                if ui.button(name).clicked() {
                    *action = Some(Action::Send { uid: row.uid, to: Target::Tab(*i), remove });
                    ui.close();
                }
            }
            if ui.button("New tab").clicked() {
                *action = Some(Action::Send { uid: row.uid, to: Target::New, remove });
                ui.close();
            }
        });
    }
    ui.separator();
    if ui.button("Remove from list").clicked() {
        *action = Some(Action::Remove(row.uid));
        ui.close();
    }
    if any_errors && ui.button("Remove all errors").clicked() {
        *action = Some(Action::RemoveErrors);
        ui.close();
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
    fn default_tab_names() {
        assert!(Tab::new("Tracks".into()).is_default_name());
        assert!(Tab::new("Tab 3".into()).is_default_name());
        assert!(!Tab::new("Techno".into()).is_default_name());
    }
}
