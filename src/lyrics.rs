//! Synced lyrics: finding them next to (or inside) an audio file, parsing LRC, and drawing an
//! animated, Apple-Music-style lyrics view.
//!
//! The view follows the look of AMLL (Apple Music-like Lyrics): large bold left-aligned lines, the
//! line being sung bright and full size while the others are dimmed, slightly smaller and fade out
//! with distance, a springy scroll that keeps the current line about a third from the top with a
//! small per-line stagger, a word-by-word sweep when the lyrics carry word timings, and three
//! breathing dots during long instrumental gaps.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use eframe::egui::{self, Color32, Pos2, Rect, Sense, Vec2};

/// Time-synced (or plain) lyrics for one song.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Lyrics {
    /// Lines in playback order. For plain (unsynced) lyrics every `start` is `f64::NAN`.
    pub lines: Vec<Line>,
}

/// One lyric line.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Line {
    /// When the line starts, in seconds (`NAN` for unsynced lyrics).
    pub start: f64,
    /// When the line ends: the next line's start, or `start + 5 s` for the last line.
    pub end: f64,
    /// The line's text, without timestamps.
    pub text: String,
    /// Word timings from enhanced LRC; empty when the line is only line-synced.
    /// When present, the words' texts concatenate to exactly `text`.
    pub words: Vec<Word>,
    /// A second line stamped with the same time (usually a translation or romanisation); drawn
    /// smaller under the main text.
    pub translation: Option<String>,
}

/// One timed word (or syllable) of an enhanced LRC line.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Word {
    /// Start in seconds.
    pub start: f64,
    /// End in seconds.
    pub end: f64,
    /// The word's text, including any whitespace that follows it.
    pub text: String,
}

/// How long the last line lasts when nothing follows it.
const LAST_LINE: f64 = 5.0;
/// Instrumental gaps at least this long show the interlude dots.
const INTERLUDE_MIN: f64 = 4.0;

impl Lyrics {
    /// Parses LRC: line timestamps `[mm:ss.xx]` (also `[mm:ss]`, `[mm:ss:xx]`, `[hh:mm:ss.xx]`),
    /// several stamps on one line, the `[offset:±ms]` tag, and enhanced-LRC word stamps
    /// `<mm:ss.xx>`. A line's end is the next line's start (or start + 5 s for the last one); an
    /// empty timed line only ends the line before it. A second line with exactly the same stamp
    /// becomes the first one's [`Line::translation`]. Returns `None` when no timed line is found.
    pub fn parse_lrc(text: &str) -> Option<Lyrics> {
        let mut offset_ms = 0.0;
        // (start, text, words relative to the line's first stamp); empty text marks a gap.
        let mut entries: Vec<(f64, String, Vec<Word>)> = Vec::new();

        for raw in text.trim_start_matches('\u{feff}').lines() {
            let mut rest = raw.trim();
            let mut stamps = Vec::new();
            while let Some(inner) = rest.strip_prefix('[').and_then(|r| r.split_once(']')) {
                let (inner, after) = inner;
                match parse_time(inner) {
                    Some(t) => {
                        stamps.push(t);
                        rest = after.trim_start();
                    }
                    None => {
                        if stamps.is_empty() {
                            if let Some((key, value)) = inner.split_once(':') {
                                if key.trim().eq_ignore_ascii_case("offset") {
                                    offset_ms = value.trim().trim_start_matches('+').parse().unwrap_or(0.0);
                                }
                            }
                        }
                        break;
                    }
                }
            }
            if stamps.is_empty() {
                continue;
            }
            let (line_text, words) = parse_words(rest, stamps[0]);
            for &s in &stamps {
                let shift = s - stamps[0];
                let words = words
                    .iter()
                    .map(|w| Word { start: w.start + shift, end: w.end + shift, text: w.text.clone() })
                    .collect();
                entries.push((s, line_text.clone(), words));
            }
        }
        if entries.iter().all(|e| e.1.is_empty()) {
            return None;
        }

        // A positive offset makes the lyrics appear sooner.
        let shift = -offset_ms / 1000.0;
        entries.sort_by(|a, b| a.0.total_cmp(&b.0));
        let starts: Vec<f64> = entries.iter().map(|e| (e.0 + shift).max(0.0)).collect();
        let mut lines: Vec<Line> = Vec::new();
        for (i, (_, text, words)) in entries.into_iter().enumerate() {
            if text.is_empty() {
                continue;
            }
            let start = starts[i];
            if let Some(prev) = lines.last_mut().filter(|l| l.start == start && l.translation.is_none()) {
                prev.translation = Some(text);
                continue;
            }
            let next = starts[i + 1..].iter().copied().find(|&s| s > start);
            let mut words: Vec<Word> = words
                .into_iter()
                .map(|w| Word { start: (w.start + shift).max(0.0), end: w.end + shift, text: w.text })
                .collect();
            let last_word_end = words.last().map_or(start, |w| w.end);
            let end = next.unwrap_or_else(|| (start + LAST_LINE).max(last_word_end));
            for w in &mut words {
                if w.end.is_nan() {
                    // The last word had no closing stamp: give it a short tail.
                    w.end = (w.start + 1.5).min(end);
                }
                w.end = w.end.max(w.start);
            }
            lines.push(Line { start, end, text, words, translation: None });
        }
        Some(Lyrics { lines })
    }

    /// Plain (unsynced) lyrics: one line per non-empty text line, every `start` and `end` is `NAN`.
    /// Returns `None` for empty text.
    pub fn plain(text: &str) -> Option<Lyrics> {
        let lines: Vec<Line> = text
            .trim_start_matches('\u{feff}')
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !is_tag_line(l))
            .map(|l| Line { start: f64::NAN, end: f64::NAN, text: l.to_string(), ..Default::default() })
            .collect();
        (!lines.is_empty()).then_some(Lyrics { lines })
    }

    /// LRC when the text has timestamps, otherwise plain lyrics.
    pub fn parse(text: &str) -> Option<Lyrics> {
        Self::parse_lrc(text).or_else(|| Self::plain(text))
    }

    /// Lyrics for an audio file: a sidecar `.lrc` in the same folder (see [`sidecar_for`]), else
    /// lyrics embedded in the file's tags (parsed as LRC when they carry timestamps, else plain).
    pub fn find_for(audio: &Path) -> Option<Lyrics> {
        sidecar_for(audio)
            .and_then(|lrc| std::fs::read(lrc).ok())
            .and_then(|bytes| Self::parse(&decode_text(&bytes)))
            .or_else(|| embedded(audio))
    }

    /// Whether the lines carry timestamps.
    pub fn is_synced(&self) -> bool {
        self.lines.first().is_some_and(|l| l.start.is_finite())
    }

    /// Index of the line being sung at `t` seconds: the line whose `start <= t < end` (the first one
    /// when several lines share a start). `None` before the first line, after the last one, and
    /// for unsynced lyrics.
    pub fn current(&self, t: f64) -> Option<usize> {
        if !self.is_synced() {
            return None;
        }
        let after = self.lines.partition_point(|l| l.start <= t);
        let last = after.checked_sub(1)?;
        let start = self.lines[last].start;
        let first = self.lines[..=last].iter().rposition(|l| l.start != start).map_or(0, |i| i + 1);
        (t < self.lines[first].end).then_some(first)
    }
}

/// Parses the inside of a timestamp: `mm:ss`, `mm:ss.xx`, `mm:ss:xx` or `hh:mm:ss.xx`.
fn parse_time(s: &str) -> Option<f64> {
    let s = s.trim();
    let parts: Vec<&str> = s.split(':').collect();
    let num = |p: &str| -> Option<f64> {
        (!p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())).then(|| p.parse().ok())?
    };
    let secs_frac = |p: &str| -> Option<f64> {
        match p.split_once('.') {
            Some((s, f)) => Some(num(s)? + frac(f)?),
            None => num(p),
        }
    };
    match parts.as_slice() {
        [m, s] => Some(num(m)? * 60.0 + secs_frac(s)?),
        // Legacy `mm:ss:xx` (hundredths) unless the last part has a decimal point.
        [a, b, c] if !c.contains('.') && c.len() <= 3 && !b.contains('.') => {
            Some(num(a)? * 60.0 + num(b)? + frac(c)?)
        }
        [h, m, s] => Some(num(h)? * 3600.0 + num(m)? * 60.0 + secs_frac(s)?),
        _ => None,
    }
}

/// `"25"` -> 0.25, `"5"` -> 0.5, `"250"` -> 0.25.
fn frac(digits: &str) -> Option<f64> {
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let v: f64 = digits.parse().ok()?;
    Some(v / 10f64.powi(digits.len() as i32))
}

fn is_tag_line(l: &str) -> bool {
    l.starts_with('[') && l.ends_with(']') && l.contains(':') && !l[1..].contains('[')
}

/// Splits a line body into its plain text and enhanced-LRC words. Word stamps are `<mm:ss.xx>`
/// (or `[mm:ss.xx]` after the first text); a word runs until the next stamp. Times are absolute
/// for the line instance stamped `line_start`.
fn parse_words(body: &str, line_start: f64) -> (String, Vec<Word>) {
    // Pieces of (stamp, text after it).
    let mut pieces: Vec<(Option<f64>, String)> = vec![(None, String::new())];
    let mut rest = body;
    while !rest.is_empty() {
        let next = rest.find(['<', '[']);
        let Some(pos) = next else {
            pieces.last_mut().unwrap().1.push_str(rest);
            break;
        };
        let close = if rest[pos..].starts_with('<') { '>' } else { ']' };
        let stamp = rest[pos + 1..]
            .find(close)
            .and_then(|end| parse_time(&rest[pos + 1..pos + 1 + end]).map(|t| (t, pos + 1 + end + 1)));
        match stamp {
            Some((t, after)) => {
                pieces.last_mut().unwrap().1.push_str(&rest[..pos]);
                pieces.push((Some(t), String::new()));
                rest = &rest[after..];
            }
            None => {
                let ch = rest[pos..].chars().next().map_or(1, char::len_utf8);
                pieces.last_mut().unwrap().1.push_str(&rest[..pos + ch]);
                rest = &rest[pos + ch..];
            }
        }
    }

    let text: String = pieces.iter().map(|p| p.1.as_str()).collect::<String>();
    let text = text.trim().to_string();
    if pieces.len() == 1 {
        return (text, Vec::new());
    }

    let mut words: Vec<Word> = Vec::new();
    for (i, (stamp, piece)) in pieces.iter().enumerate() {
        if piece.is_empty() {
            continue;
        }
        let start = stamp.unwrap_or(line_start);
        let end = pieces[i + 1..].iter().find_map(|p| p.0).unwrap_or(f64::NAN);
        words.push(Word { start, end, text: piece.clone() });
    }
    // Trim the outer whitespace so the words concatenate to exactly `text`.
    if let Some(w) = words.first_mut() {
        w.text = w.text.trim_start().to_string();
    }
    if let Some(w) = words.last_mut() {
        w.text = w.text.trim_end().to_string();
    }
    words.retain(|w| !w.text.is_empty());
    if text.is_empty() {
        words.clear();
    }
    (text, words)
}

/// Decodes a text file: UTF-8 / UTF-16 with BOM, UTF-8, else the detected legacy encoding.
fn decode_text(bytes: &[u8]) -> String {
    if let Some((enc, bom)) = encoding_rs::Encoding::for_bom(bytes) {
        return enc.decode_without_bom_handling(&bytes[bom..]).0.into_owned();
    }
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    let mut det = chardetng::EncodingDetector::new(chardetng::Iso2022JpDetection::Deny);
    det.feed(bytes, true);
    det.guess(None, chardetng::Utf8Detection::Allow).decode_without_bom_handling(bytes).0.into_owned()
}

/// Lyrics stored in the file's own tags.
fn embedded(audio: &Path) -> Option<Lyrics> {
    use lofty::config::ParseOptions;
    use lofty::file::TaggedFileExt;
    use lofty::prelude::ItemKey;
    let file = lofty::probe::Probe::open(audio)
        .ok()?
        .options(ParseOptions::new().read_cover_art(false))
        .read()
        .ok()?;
    let text = file.tags().iter().find_map(|tag| {
        [ItemKey::Lyrics, ItemKey::UnsyncLyrics]
            .into_iter()
            .find_map(|k| tag.get_string(k).filter(|s| !s.trim().is_empty()))
            .map(str::to_string)
    })?;
    Lyrics::parse(&text)
}

/// Words that name an audio version rather than the song ("Song-ADM", "Song (Dolby Atmos)",
/// "Song-ec-3"); compared case-insensitively.
const VERSION_WORDS: &[&str] = &[
    "adm", "atmos", "dolby", "doby", "lossless", "hi", "res", "hires", "hi-res", "ec", "3", "ec3", "eac3",
    "ac3", "ac", "alac", "flac", "aac", "wav", "spatial", "audio", "binaural", "stereo", "master", "mqa",
];

fn is_version_word(w: &str) -> bool {
    VERSION_WORDS.iter().any(|v| v.eq_ignore_ascii_case(w))
}

/// The stem with one trailing version marker removed, if it ends with one.
fn strip_version(stem: &str) -> Option<&str> {
    let trimmed = stem.trim_end();
    // A bracketed group made only of version words: " (Atmos)", " [Dolby Atmos]".
    if let Some(close) = trimmed.chars().last().filter(|c| matches!(c, ')' | ']')) {
        let open = if close == ')' { '(' } else { '[' };
        if let Some(at) = trimmed.rfind(open) {
            let inner = &trimmed[at + 1..trimmed.len() - 1];
            let mut words = inner.split(|c: char| c.is_whitespace() || c == '-' || c == '_').filter(|w| !w.is_empty());
            if !inner.trim().is_empty() && words.all(is_version_word) {
                return Some(trimmed[..at].trim_end_matches(|c: char| c.is_whitespace() || c == '-' || c == '_'));
            }
        }
        // A copy counter after a group: "Title (feat. X)1".
        return None;
    }
    // A trailing separated word: "-ADM", " - lossless", "_3".
    let cut = trimmed.rfind(|c: char| c.is_whitespace() || c == '-' || c == '_' || c == '.')?;
    let word = &trimmed[cut + 1..];
    if is_version_word(word) || (word.bytes().all(|b| b.is_ascii_digit()) && word.len() <= 2 && cut > 0 && trimmed[..cut].ends_with(['-', '_'])) {
        let head = trimmed[..cut].trim_end_matches(|c: char| c.is_whitespace() || c == '-' || c == '_' || c == '.');
        return (!head.is_empty()).then_some(head);
    }
    // "Title (feat. X)1": a copy counter glued to a closing bracket.
    let digits = trimmed.trim_end_matches(|c: char| c.is_ascii_digit());
    (digits.len() < trimmed.len() && digits.ends_with([')', ']'])).then_some(digits)
}

/// Every name the audio file's lyrics could be saved under, most specific first.
fn stem_candidates(stem: &str) -> Vec<String> {
    let mut out = vec![stem.to_string()];
    let mut cur = stem;
    while let Some(next) = strip_version(cur) {
        if next.is_empty() || out.iter().any(|c| c == next) {
            break;
        }
        out.push(next.to_string());
        cur = next;
    }
    out
}

/// A loose comparison key: Unicode-normalised (NFC), lower-case, letters and digits only.
fn loose_key(s: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    s.nfc().flat_map(char::to_lowercase).filter(|c| c.is_alphanumeric()).collect()
}

/// Drops a leading track number: "1-01 ", "01 ", "01. ", "3 - ".
fn strip_track_number(s: &str) -> &str {
    let rest = s.trim_start_matches(|c: char| c.is_ascii_digit());
    if rest.len() == s.len() || s.len() - rest.len() > 3 {
        return s;
    }
    let rest = match rest.strip_prefix('-') {
        Some(r) if r.starts_with(|c: char| c.is_ascii_digit()) => r.trim_start_matches(|c: char| c.is_ascii_digit()),
        _ => rest,
    };
    let after = rest.trim_start_matches(['.', ' ', '-', '_']);
    if after.len() == rest.len() || after.is_empty() {
        return s;
    }
    after
}

/// The `.lrc` file holding lyrics for `audio`: the exact stem, else the stem without version
/// suffixes such as "-ADM", "-lossless", " (Atmos)" or "-ec-3", else a file whose name matches
/// after Unicode/case normalisation (ignoring punctuation and leading track numbers).
pub fn sidecar_for(audio: &Path) -> Option<PathBuf> {
    let dir = audio.parent()?;
    let stem = audio.file_stem()?.to_str()?;
    let candidates = stem_candidates(stem);
    for c in &candidates {
        for ext in ["lrc", "LRC"] {
            let p = dir.join(format!("{c}.{ext}"));
            if p.is_file() {
                return Some(p);
            }
        }
    }

    let mut lrcs: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("lrc")))
        .filter(|p| !p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("._")))
        .collect();
    lrcs.sort();
    let keyed: Vec<(String, String, &PathBuf)> = lrcs
        .iter()
        .filter_map(|p| {
            let s = p.file_stem()?.to_str()?;
            Some((loose_key(s), loose_key(strip_track_number(s)), p))
        })
        .collect();
    for c in &candidates {
        let key = loose_key(c);
        if let Some((.., p)) = keyed.iter().find(|(k, ..)| !key.is_empty() && *k == key) {
            return Some((*p).clone());
        }
    }
    for c in &candidates {
        let key = loose_key(strip_track_number(c));
        if let Some((.., p)) = keyed.iter().find(|(_, k, _)| !key.is_empty() && *k == key) {
            return Some((*p).clone());
        }
    }
    None
}

// ---------------------------------------------------------------------------------------------
// View
// ---------------------------------------------------------------------------------------------

/// Colours and the type size of the lyrics view.
#[derive(Clone, Debug)]
pub struct LyricsStyle {
    /// The line being sung (and sung words).
    pub text: Color32,
    /// Lines that are not being sung, before distance fading.
    pub dim: Color32,
    /// The big line font; spacing, dot size and hover padding are derived from its size.
    pub font: egui::FontId,
}

/// A damped spring, integrated in fixed sub-steps so it behaves the same at any frame rate.
#[derive(Clone, Copy, Debug, Default)]
struct Spring {
    x: f32,
    v: f32,
    target: f32,
}

impl Spring {
    fn at(x: f32) -> Self {
        Spring { x, v: 0.0, target: x }
    }

    /// `stiffness` and `damping` are per unit mass.
    fn step(&mut self, dt: f32, stiffness: f32, damping: f32) {
        const H: f32 = 1.0 / 240.0;
        let mut left = dt;
        while left > 0.0 {
            let h = left.min(H);
            let a = stiffness * (self.target - self.x) - damping * self.v;
            self.v += a * h;
            self.x += self.v * h;
            left -= h;
        }
    }

    fn settled(&self, eps: f32) -> bool {
        (self.x - self.target).abs() < eps && self.v.abs() < eps * 4.0
    }

    fn snap(&mut self) {
        self.x = self.target;
        self.v = 0.0;
    }
}

const POS_SPRING: (f32, f32) = (100.0, 17.0);
const SCALE_SPRING: (f32, f32) = (60.0, 13.5);
/// Inactive lines are drawn at this fraction of the active line's size.
const INACTIVE_SCALE: f32 = 0.95;
/// Seconds between successive lines starting to move.
const STAGGER: f32 = 0.045;
/// Seconds after a manual scroll before the view follows playback again.
const MANUAL_HOLD: f64 = 2.5;

#[derive(Clone, Copy, Debug, Default)]
struct LineAnim {
    y: Spring,
    scale: Spring,
    /// 0 = dimmed, 1 = being sung.
    active: f32,
    /// Distance fade of the dim colour.
    alpha: f32,
    /// Seconds left before this line follows its new target (the stagger).
    wait: f32,
}

#[derive(Clone, Debug, Default)]
struct ViewState {
    key: (usize, usize),
    width: f32,
    height: f32,
    lines: Vec<LineAnim>,
    focus: Option<usize>,
    /// The line the interlude dots sit above, and the dots' openness (0..1).
    slot: Option<usize>,
    slot_open: Spring,
    manual: f32,
    manual_at: f64,
    atlas: [usize; 2],
}

/// An instrumental gap long enough for the breathing dots, sitting before line `before`.
#[derive(Clone, Copy)]
struct Gap {
    start: f64,
    end: f64,
    before: usize,
}

/// When the singing of a line is over. Without word timings, very long lines (an LRC line that is
/// followed by a long instrumental) are assumed to be sung within their first 8 seconds.
fn sung_end(line: &Line) -> f64 {
    if let Some(w) = line.words.last() {
        return w.end.min(line.end);
    }
    if line.end - line.start >= 12.0 {
        line.start + 8.0
    } else {
        line.end
    }
}

fn gap_at(lines: &[Line], t: f64) -> Option<Gap> {
    let first = lines.first()?;
    if t < first.start {
        return (first.start >= INTERLUDE_MIN).then_some(Gap { start: 0.0, end: first.start, before: 0 });
    }
    let i = lines.partition_point(|l| l.start <= t).checked_sub(1)?;
    let next = lines[i + 1..].iter().position(|l| l.start > lines[i].start).map(|k| i + 1 + k)?;
    // The latest end among lines sharing this start.
    let start = lines[..=i]
        .iter()
        .rev()
        .take_while(|l| l.start == lines[i].start)
        .map(sung_end)
        .fold(f64::MIN, f64::max);
    let end = lines[next].start;
    (end - start >= INTERLUDE_MIN && t >= start).then_some(Gap { start, end, before: next })
}

fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let mix = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgba_premultiplied(mix(a.r(), b.r()), mix(a.g(), b.g()), mix(a.b(), b.b()), mix(a.a(), b.a()))
}

fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn ease_out(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

/// Draws the lyrics filling `ui`'s available rect, animated against `position` (seconds).
///
/// Hovering a line highlights it and clicking returns `Some(line.start)` so the caller can seek
/// there. The mouse wheel scrolls freely; while playing, the view drifts back to the current line
/// a few seconds later. Repaints are requested only while something moves or `playing` is set.
pub fn show(ui: &mut egui::Ui, lyrics: &Lyrics, position: f64, playing: bool, style: &LyricsStyle) -> Option<f64> {
    let rect = ui.available_rect_before_wrap();
    let id = ui.scope_id().with("otodori_lyrics");
    let response = ui.interact(rect, id, Sense::hover());
    ui.advance_cursor_after_rect(rect);
    if lyrics.lines.is_empty() || rect.width() < 8.0 || rect.height() < 8.0 {
        return None;
    }

    let ctx = ui.ctx().clone();
    let dt = ui.input(|i| i.stable_dt).clamp(0.0, 0.1);
    let now = ui.input(|i| i.time);
    let fs = style.font.size;
    let pad_x = (fs * 0.8).min(rect.width() * 0.08);
    let gap = (fs * 0.62).round();
    let wrap = (rect.width() - pad_x * 2.0).max(fs * 4.0);
    let dots_h = fs * 1.6;
    let synced = lyrics.is_synced();

    let painter = ui.painter_at(rect);
    let small = egui::FontId::new((fs * 0.62).round(), style.font.family.clone());
    let layout = |text: &str, font: &egui::FontId| {
        let mut job = egui::text::LayoutJob::simple(text.to_string(), font.clone(), Color32::WHITE, wrap);
        job.halign = egui::Align::LEFT;
        painter.layout_job(job)
    };
    let blocks: Vec<Block> = lyrics
        .lines
        .iter()
        .map(|l| {
            let main = layout(&l.text, &style.font);
            let sub = l.translation.as_deref().map(|t| layout(t, &small));
            let mut size = main.size();
            if let Some(s) = &sub {
                size.x = size.x.max(s.size().x);
                size.y += fs * 0.16 + s.size().y;
            }
            Block { main, sub, size }
        })
        .collect();

    let mut st: ViewState = ui.data(|d| d.get_temp(id)).unwrap_or_default();
    let key = (lyrics.lines.as_ptr() as usize, lyrics.lines.len());
    let fresh = st.key != key || st.lines.len() != lyrics.lines.len();
    if fresh {
        st = ViewState { key, lines: vec![LineAnim::default(); lyrics.lines.len()], ..Default::default() };
    }
    let resized = (st.width - rect.width()).abs() > 0.5 || (st.height - rect.height()).abs() > 0.5;
    st.width = rect.width();
    st.height = rect.height();

    // What is being sung.
    let t = position;
    let gap_now = if synced { gap_at(&lyrics.lines, t) } else { None };
    // A line stays lit until the next one starts, unless an interlude has begun after it.
    let active: Vec<bool> = lyrics
        .lines
        .iter()
        .enumerate()
        .map(|(i, l)| synced && l.start <= t && t < l.end && gap_now.is_none_or(|g| i >= g.before))
        .collect();
    let focus = if !synced {
        None
    } else if let Some(g) = gap_now {
        Some(g.before)
    } else {
        active
            .iter()
            .position(|&a| a)
            .or_else(|| lyrics.lines.partition_point(|l| l.start <= t).checked_sub(1))
            .or(Some(0))
    };

    // The interlude slot opens above the line after the gap, and closes before it moves.
    match (gap_now, st.slot) {
        (Some(g), Some(s)) if s != g.before && st.slot_open.x > 0.05 => st.slot_open.target = 0.0,
        (Some(g), _) => {
            st.slot = Some(g.before);
            st.slot_open.target = 1.0;
        }
        (None, _) => st.slot_open.target = 0.0,
    }
    if st.slot_open.target == 0.0 && st.slot_open.x < 0.01 && st.slot_open.v.abs() < 0.01 && gap_now.is_none() {
        st.slot = None;
    }

    // Content layout (target positions), relative to the content top.
    let mut ys = Vec::with_capacity(blocks.len());
    let mut y = 0.0;
    let mut focus_y = 0.0;
    for (i, b) in blocks.iter().enumerate() {
        if st.slot == Some(i) && st.slot_open.target > 0.0 {
            if focus == Some(i) {
                focus_y = y;
            }
            y += dots_h + gap;
        } else if focus == Some(i) {
            focus_y = y;
        }
        ys.push(y);
        y += b.size.y + gap;
    }
    let total_h = y - gap;

    let anchor = rect.height() * 0.3;
    let base = if synced { anchor - focus_y } else { fs };

    // Manual scrolling.
    let mut manual_moved = false;
    if response.hovered() {
        let dy = ui.input(|i| i.smooth_scroll_delta.y);
        if dy != 0.0 {
            st.manual += dy;
            st.manual_at = now;
            manual_moved = true;
            ui.input_mut(|i| i.smooth_scroll_delta.y = 0.0);
        }
    }
    if synced && playing && now - st.manual_at > MANUAL_HOLD && st.manual != 0.0 {
        st.manual *= (-dt * 6.0).exp();
        if st.manual.abs() < 0.5 {
            st.manual = 0.0;
        }
        manual_moved = true;
    }
    let mid = rect.height() * 0.5;
    st.manual = st.manual.clamp(mid - base - total_h, (mid - base).max(0.0));
    let offset = rect.top() + base + st.manual;

    // Stagger when the focus steps forward by a line or two; jumps move together.
    let stepped = match (st.focus, focus) {
        (Some(a), Some(b)) => b != a,
        _ => false,
    };
    let near = matches!((st.focus, focus), (Some(a), Some(b)) if b > a && b - a <= 2);
    for (i, a) in st.lines.iter_mut().enumerate() {
        let target = offset + ys[i];
        if fresh || resized {
            a.y = Spring::at(target);
            a.wait = 0.0;
        } else if stepped {
            let f = focus.unwrap_or(0) as f32;
            a.wait = if near { (STAGGER * (i as f32 - f + 1.0)).clamp(0.0, STAGGER * 8.0) } else { 0.0 };
        }
        if manual_moved {
            a.wait = 0.0;
        }
        if a.wait > 0.0 {
            a.wait -= dt;
        } else {
            a.y.target = target;
        }
    }
    st.focus = focus;

    // Per-line animation targets.
    let rate = 1.0 - (-dt * 9.0).exp();
    let mut moving = false;
    for (i, a) in st.lines.iter_mut().enumerate() {
        let d = focus.map_or(0.0, |f| (i as f32 - f as f32).abs());
        let alpha = if synced { (1.0 - 0.14 * (d - 1.0).max(0.0)).max(0.28) } else { 1.0 };
        let act = if synced { active[i] as u8 as f32 } else { 1.0 };
        a.scale.target = if synced { INACTIVE_SCALE + (1.0 - INACTIVE_SCALE) * act } else { 1.0 };
        if fresh {
            a.scale.snap();
            a.scale.x = a.scale.target;
            a.active = act;
            a.alpha = alpha;
        }
        a.y.step(dt, POS_SPRING.0, POS_SPRING.1);
        a.scale.step(dt, SCALE_SPRING.0, SCALE_SPRING.1);
        a.active += (act - a.active) * rate;
        a.alpha += (alpha - a.alpha) * rate;
        if (a.active - act).abs() < 0.002 {
            a.active = act;
        }
        if (a.alpha - alpha).abs() < 0.002 {
            a.alpha = alpha;
        }
        moving |= !a.y.settled(0.2) || !a.scale.settled(0.0005) || a.active != act || a.alpha != alpha || a.wait > 0.0;
    }
    st.slot_open.step(dt, POS_SPRING.0, POS_SPRING.1 * 1.2);
    moving |= !st.slot_open.settled(0.002) || st.manual != 0.0 && playing;

    let atlas = ctx.fonts(|f| f.font_image_size());
    moving |= atlas != st.atlas;
    st.atlas = atlas;

    // Painting.
    let fade_h = (rect.height() * 0.14).min(fs * 3.0);
    let edge = |y: f32| smoothstep(rect.top(), rect.top() + fade_h, y) * smoothstep(rect.bottom(), rect.bottom() - fade_h, y);
    let pointer = ui.input(|i| i.pointer.hover_pos()).filter(|p| rect.contains(*p) && response.hovered());
    let mut clicked = None;
    for (i, (line, b)) in lyrics.lines.iter().zip(&blocks).enumerate() {
        let a = st.lines[i];
        let size = b.size * a.scale.x;
        let top_left = Pos2::new(rect.left() + pad_x, a.y.x + (b.size.y - size.y) * 0.5);
        let line_rect = Rect::from_min_size(top_left, size);
        if line_rect.bottom() < rect.top() - fs || line_rect.top() > rect.bottom() + fs {
            continue;
        }

        if synced && line.start.is_finite() {
            let hit = line_rect.expand2(Vec2::new(fs * 0.4, gap * 0.5));
            let r = ui.interact(hit, id.with(i), Sense::click());
            if pointer.is_some_and(|p| hit.contains(p)) || r.hovered() {
                painter.rect_filled(
                    line_rect.expand2(Vec2::new(fs * 0.35, gap * 0.35)),
                    fs * 0.35,
                    style.text.gamma_multiply(0.07),
                );
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            if r.clicked() {
                clicked = Some(line.start);
            }
        }

        let far = style.dim.gamma_multiply(a.alpha);
        let mut paint = LinePaint {
            galley: &b.main,
            origin: Pos2::new(rect.left() + pad_x, a.y.x),
            offset: Vec2::ZERO,
            pivot: Vec2::new(0.0, b.size.y * 0.5),
            scale: a.scale.x,
            atlas,
            far,
            unsung: lerp_color(style.dim, style.text, 0.3),
            bright: style.text,
            active: a.active,
            lift: fs * 0.05,
        };
        let words = word_progress(line, t);
        painter.add(paint.mesh(words.as_deref(), &edge));
        if let Some(sub) = &b.sub {
            paint.galley = sub;
            paint.offset = Vec2::new(0.0, b.main.size().y + fs * 0.16);
            paint.bright = lerp_color(style.dim, style.text, 0.7);
            painter.add(paint.mesh(None, &edge));
        }
    }

    // Interlude dots above the line after the gap.
    if let (Some(k), true) = (st.slot, st.slot_open.x > 0.01) {
        let (progress, remaining) = match gap_now {
            Some(g) => (((t - g.start) / (g.end - g.start)) as f32, (g.end - t) as f32),
            None => (1.0, 0.0),
        };
        let open = st.slot_open.x.clamp(0.0, 1.2) * ease_out(remaining / 0.45).max(0.0);
        let breathe = 1.0 + 0.09 * ((t as f32) * std::f32::consts::TAU / 1.8).sin();
        let r = fs * 0.2 * open * breathe;
        let cy = st.lines[k].y.x - gap - dots_h * 0.5;
        let cx = rect.left() + pad_x + fs * 0.2;
        for d in 0..3 {
            let fill = (progress * 3.0 - d as f32).clamp(0.0, 1.0);
            let c = lerp_color(style.dim, style.text, fill);
            let center = Pos2::new(cx + d as f32 * fs * 0.62 * open.min(1.0), cy);
            if r > 0.3 {
                painter.circle_filled(center, r, c.gamma_multiply(edge(cy)));
            }
        }
    }

    ui.data_mut(|d| d.insert_temp(id, st));
    if moving || playing {
        ctx.request_repaint();
    }
    clicked
}

/// Per-word sweep progress (0..1) at `t`, when the line has usable word timings.
fn word_progress(line: &Line, t: f64) -> Option<Vec<(usize, f32)>> {
    if line.words.is_empty() {
        return None;
    }
    let joined_len: usize = line.words.iter().map(|w| w.text.chars().count()).sum();
    if joined_len != line.text.chars().count() {
        return None;
    }
    Some(
        line.words
            .iter()
            .map(|w| {
                let p = if t >= w.end { 1.0 } else if t <= w.start { 0.0 } else { ((t - w.start) / (w.end - w.start)) as f32 };
                (w.text.chars().count(), p)
            })
            .collect(),
    )
}

/// A line's laid-out text: the main galley and an optional smaller translation under it.
struct Block {
    main: Arc<egui::Galley>,
    sub: Option<Arc<egui::Galley>>,
    size: Vec2,
}

/// Builds the mesh of one galley of a line: its glyphs scaled about the line's left-centre and
/// tinted per vertex, so a word's sweep can fade softly across its letters.
struct LinePaint<'a> {
    galley: &'a egui::Galley,
    /// Top-left of the line block on screen.
    origin: Pos2,
    /// Where this galley sits inside the block.
    offset: Vec2,
    /// The block's scaling centre, relative to `origin`.
    pivot: Vec2,
    scale: f32,
    atlas: [usize; 2],
    far: Color32,
    unsung: Color32,
    bright: Color32,
    active: f32,
    lift: f32,
}

impl LinePaint<'_> {
    fn mesh(&self, words: Option<&[(usize, f32)]>, edge: &dyn Fn(f32) -> f32) -> egui::Shape {
        // Soft edge of the sweep, in characters.
        const FEATHER: f32 = 1.4;
        let g = self.galley;
        let uv_norm = Vec2::new(1.0 / self.atlas[0].max(1) as f32, 1.0 / self.atlas[1].max(1) as f32);

        // Glyph index -> (word char offset, word char count, word progress).
        let glyphs: usize = g.rows.iter().map(|r| r.glyphs.len()).sum();
        let chars: usize = words.map_or(0, |w| w.iter().map(|x| x.0).sum());
        let mut per_char: Vec<(f32, f32, f32)> = Vec::with_capacity(chars);
        if let Some(words) = words {
            for &(n, p) in words {
                for k in 0..n {
                    per_char.push((k as f32, n as f32, p));
                }
            }
        }
        let base_line = lerp_color(self.far, self.bright, self.active);
        let base_word = lerp_color(self.far, self.unsung, self.active);

        let mut mesh = egui::Mesh::with_texture(egui::TextureId::default());
        let mut glyph_base = 0usize;
        for row in &g.rows {
            let rm = &row.visuals.mesh;
            if rm.is_empty() {
                glyph_base += row.glyphs.len();
                continue;
            }
            let first = mesh.vertices.len() as u32;
            mesh.indices.extend(rm.indices.iter().map(|i| i + first));
            for (vi, v) in rm.vertices.iter().enumerate() {
                let local = self.offset + row.pos.to_vec2() + v.pos.to_vec2();
                let mut color = base_line;
                let mut lift = 0.0;
                if !per_char.is_empty() && row.visuals.glyph_vertex_range.contains(&vi) {
                    let gi = row.glyphs.partition_point(|gl| gl.first_vertex as usize <= vi).saturating_sub(1);
                    let gl = &row.glyphs[gi];
                    let global = glyph_base + gi;
                    let ci = if glyphs == chars { global } else { global * chars / glyphs.max(1) };
                    if let Some(&(k, n, p)) = per_char.get(ci.min(chars.saturating_sub(1))) {
                        let xfrac = if gl.advance_width > 0.0 { ((v.pos.x - gl.pos.x) / gl.advance_width).clamp(0.0, 1.0) } else { 0.0 };
                        let u = -FEATHER * 0.5 + p * (n + FEATHER);
                        let lit = ((u - (k + xfrac)) / FEATHER + 0.5).clamp(0.0, 1.0);
                        color = lerp_color(base_word, self.bright, lit * self.active);
                        lift = self.lift * ease_out(p) * self.active;
                    }
                }
                let pos = self.origin + self.pivot + (local - self.pivot) * self.scale - Vec2::new(0.0, lift);
                let fade = edge(pos.y);
                if fade < 1.0 {
                    color = color.gamma_multiply(fade);
                }
                mesh.vertices.push(egui::epaint::Vertex {
                    pos,
                    uv: Pos2::new(v.uv.x * uv_norm.x, v.uv.y * uv_norm.y),
                    color,
                });
            }
            glyph_base += row.glyphs.len();
        }
        egui::Shape::mesh(mesh)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-6
    }

    #[test]
    fn timestamps() {
        assert!(close(parse_time("01:02.50").unwrap(), 62.5));
        assert!(close(parse_time("01:02.5").unwrap(), 62.5));
        assert!(close(parse_time("01:02.505").unwrap(), 62.505));
        assert!(close(parse_time("01:02").unwrap(), 62.0));
        assert!(close(parse_time("01:02:50").unwrap(), 62.5));
        assert!(close(parse_time("1:01:02.00").unwrap(), 3662.0));
        assert!(parse_time("ti:Song").is_none());
        assert!(parse_time("offset:+200").is_none());
    }

    #[test]
    fn lines_and_ends() {
        let l = Lyrics::parse_lrc("[ti:Song]\n[ar:Someone]\n\n[00:01.00]one\n[00:03.50]two\n").unwrap();
        assert_eq!(l.lines.len(), 2);
        assert_eq!(l.lines[0].text, "one");
        assert!(close(l.lines[0].end, 3.5));
        assert!(close(l.lines[1].end, 8.5));
        assert!(l.is_synced());
    }

    #[test]
    fn multiple_stamps_are_sorted() {
        let l = Lyrics::parse_lrc("[00:10.00][00:30.00]chorus\n[00:20.00]verse\n").unwrap();
        let got: Vec<(f64, &str)> = l.lines.iter().map(|l| (l.start, l.text.as_str())).collect();
        assert_eq!(got, vec![(10.0, "chorus"), (20.0, "verse"), (30.0, "chorus")]);
        assert!(close(l.lines[0].end, 20.0));
    }

    #[test]
    fn offset_shifts_earlier() {
        let l = Lyrics::parse_lrc("[offset:+500]\n[00:02.00]a\n[00:04.00]b\n").unwrap();
        assert!(close(l.lines[0].start, 1.5));
        assert!(close(l.lines[0].end, 3.5));
        let l = Lyrics::parse_lrc("[offset:-250]\n[00:02.00]a\n").unwrap();
        assert!(close(l.lines[0].start, 2.25));
    }

    #[test]
    fn blank_lines_end_the_previous_line() {
        let l = Lyrics::parse_lrc("[00:01.00]a\n[00:04.00]\n[00:20.00]b\n").unwrap();
        assert_eq!(l.lines.len(), 2);
        assert!(close(l.lines[0].end, 4.0));
        assert_eq!(l.current(10.0), None);
        assert!(gap_at(&l.lines, 10.0).is_some_and(|g| g.before == 1));
    }

    #[test]
    fn enhanced_words() {
        let l = Lyrics::parse_lrc("[00:01.00]<00:01.00>Hello <00:01.50>big <00:02.00>world<00:03.00>\n[00:05.00]next\n").unwrap();
        let line = &l.lines[0];
        assert_eq!(line.text, "Hello big world");
        let w: Vec<(&str, f64, f64)> = line.words.iter().map(|w| (w.text.as_str(), w.start, w.end)).collect();
        assert_eq!(w, vec![("Hello ", 1.0, 1.5), ("big ", 1.5, 2.0), ("world", 2.0, 3.0)]);
        assert_eq!(line.words.iter().map(|w| w.text.as_str()).collect::<String>(), line.text);
        assert!(close(sung_end(line), 3.0));
    }

    #[test]
    fn enhanced_words_repeat_with_each_stamp() {
        let l = Lyrics::parse_lrc("[00:10.00][00:40.00]<00:10.00>la <00:10.50>la<00:11.00>\n").unwrap();
        assert!(close(l.lines[1].words[1].start, 40.5));
        assert!(close(l.lines[1].words[1].end, 41.0));
    }

    #[test]
    fn last_word_without_closing_stamp() {
        let l = Lyrics::parse_lrc("[00:01.00]<00:01.00>a <00:01.40>b\n[00:09.00]c\n").unwrap();
        assert!(close(l.lines[0].words[1].end, 2.9));
    }

    #[test]
    fn current_line() {
        let l = Lyrics::parse_lrc("[00:01.00]a\n[00:02.00]b\n[00:03.00]c\n").unwrap();
        assert_eq!(l.current(0.5), None);
        assert_eq!(l.current(1.0), Some(0));
        assert_eq!(l.current(2.5), Some(1));
        assert_eq!(l.current(3.2), Some(2));
        assert_eq!(l.current(100.0), None);
    }

    #[test]
    fn same_stamp_becomes_translation() {
        let l = Lyrics::parse_lrc("[00:01.00]夢\n[00:01.00]Dream\n[00:03.00]光\n").unwrap();
        assert_eq!(l.lines.len(), 2);
        assert_eq!(l.lines[0].translation.as_deref(), Some("Dream"));
        assert!(close(l.lines[0].end, 3.0));
    }

    #[test]
    fn plain_lyrics() {
        assert!(Lyrics::parse_lrc("just words\nmore words").is_none());
        let l = Lyrics::parse("[ti:x]\njust words\n\nmore words").unwrap();
        assert_eq!(l.lines.len(), 2);
        assert!(l.lines[0].start.is_nan());
        assert!(!l.is_synced());
        assert_eq!(l.current(5.0), None);
    }

    #[test]
    fn bom_and_crlf() {
        let l = Lyrics::parse_lrc("\u{feff}[00:01.00]xương rồng\r\n[00:02.00]b\r\n").unwrap();
        assert_eq!(l.lines[0].text, "xương rồng");
    }

    #[test]
    fn version_suffixes() {
        let c = |s: &str| stem_candidates(s);
        assert!(c("1-01 xương rồng (intro)-ADM").contains(&"1-01 xương rồng (intro)".to_string()));
        assert!(c("Chase Atlantic - DIE FOR ME-lossless").contains(&"Chase Atlantic - DIE FOR ME".to_string()));
        assert!(c("Song (Atmos)").contains(&"Song".to_string()));
        assert!(c("Song [Dolby Atmos]").contains(&"Song".to_string()));
        assert!(c("Song - Dolby Atmos").contains(&"Song".to_string()));
        assert!(c("Chase Atlantic - DIE FOR ME-ec-3").contains(&"Chase Atlantic - DIE FOR ME".to_string()));
        assert!(c("Changg - tự sự (feat. Lotdaynee)1").contains(&"Changg - tự sự (feat. Lotdaynee)".to_string()));
        assert_eq!(c("Haruno - Oni-Gokko"), vec!["Haruno - Oni-Gokko".to_string()]);
        assert_eq!(c("1-02 my lil b_tch"), vec!["1-02 my lil b_tch".to_string()]);
    }

    #[test]
    fn loose_matching() {
        use unicode_normalization::UnicodeNormalization;
        let nfd: String = "xương rồng".nfd().collect();
        assert_eq!(loose_key(&nfd), loose_key("Xương Rồng"));
        assert_eq!(strip_track_number("1-01 xương rồng"), "xương rồng");
        assert_eq!(strip_track_number("01. Song"), "Song");
        assert_eq!(strip_track_number("2024 Song"), "2024 Song");
        assert_eq!(strip_track_number("7 Rings"), "Rings");
    }

    #[test]
    fn legacy_encoding() {
        let (bytes, _, _) = encoding_rs::SHIFT_JIS.encode("[00:01.00]こんにちは世界、今日もいい天気ですね");
        let l = Lyrics::parse_lrc(&decode_text(&bytes)).unwrap();
        assert_eq!(l.lines[0].text, "こんにちは世界、今日もいい天気ですね");
    }
}
