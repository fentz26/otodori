//! Decode -> mono ~11 kHz -> tempo (onset autocorrelation comb) + key (chroma vs. Krumhansl profiles).

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::process::{Command, Stdio};

use rustfft::{num_complex::Complex, FftPlanner};
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::errors::Error;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::{MetadataOptions, StandardTag};

/// Bump when detection changes so cached results are recomputed.
pub const ANALYZER_VERSION: u32 = 1;
/// Bump when tag reading changes: cached entries only get their tags re-read.
pub const META_VERSION: u32 = 3;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Analysis {
    pub bpm: f32,
    /// Pitch class of the tonic, 0 = C.
    pub tonic: u8,
    pub minor: bool,
    pub duration: f32,
    pub title: String,
    pub artist: String,
    pub album: String,
    /// Codec, sample rate, bit depth, channels, bitrate.
    pub quality: String,
    /// "Lossy" / "Lossless" / "Hi-Res" / "DSD" / "Atmos" / "Atmos master" / "ADM".
    pub tier: String,
    /// Star rating stored in the file (1..=5).
    #[serde(default)]
    pub rating: Option<u8>,
    /// Genre / grouping / mood tags stored in the file.
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub meta_version: u32,
    #[serde(default)]
    pub year: Option<u16>,
    #[serde(default)]
    pub genre: String,
    /// 0..1: how clearly one tempo stands out.
    #[serde(default)]
    pub bpm_conf: Option<f32>,
    /// Half or double time when it fits almost as well.
    #[serde(default)]
    pub bpm_alt: Option<f32>,
    /// 0..1: how clearly one key stands out.
    #[serde(default)]
    pub key_conf: Option<f32>,
    /// The runner-up key (tonic, minor) when it is close.
    #[serde(default)]
    pub key_alt: Option<(u8, bool)>,
    /// Advanced analysis was run (loudness / spectrum below).
    #[serde(default)]
    pub advanced: bool,
    /// Integrated loudness, LUFS.
    #[serde(default)]
    pub lufs: Option<f32>,
    /// True peak, dBTP.
    #[serde(default)]
    pub true_peak: Option<f32>,
    /// Highest frequency with real content, Hz.
    #[serde(default)]
    pub cutoff_hz: Option<f32>,
    /// The spectrum ends in a brick wall, as lossy encoders leave it.
    #[serde(default)]
    pub cutoff_sharp: bool,
}

/// Apple Music's line: Hi-Res Lossless is above 48 kHz; up to 48 kHz is Lossless (even at 24-bit).
pub fn lossless_tier(rate: u32) -> &'static str {
    if rate > 48_000 { "Hi-Res" } else { "Lossless" }
}

impl Analysis {
    /// Re-applies the tier rule to an analysis made under an older rule, from its stored format.
    pub fn retier(&mut self) {
        if !matches!(self.tier.as_str(), "Lossless" | "Hi-Res") {
            return;
        }
        let khz = self.quality.split(" · ").find(|p| p.ends_with("kHz")).and_then(|p| p.trim_end_matches("kHz").trim().parse::<f32>().ok());
        if let Some(k) = khz {
            self.tier = lossless_tier((k * 1000.0).round() as u32).to_string();
        }
    }

    /// Lossless or hi-res file whose spectrum stops like a lossy encode's.
    pub fn looks_upscaled(&self) -> bool {
        let lossless = matches!(self.tier.as_str(), "Lossless" | "Hi-Res");
        match (lossless, self.cutoff_hz) {
            (true, Some(c)) => self.cutoff_sharp && c < 20_000.0,
            _ => false,
        }
    }
}

struct Decoded {
    x: Vec<f32>,
    sr: f32,
    duration: f32,
    quality: String,
    tier: &'static str,
    lufs: Option<f32>,
    true_peak: Option<f32>,
    cutoff: Option<(f32, bool)>,
}

/// Average spectrum of short blocks taken every couple of seconds, at the file's own rate.
struct SpectrumProbe {
    block: Vec<f32>,
    acc: Vec<f64>,
    blocks: usize,
    every: u64,
    since: u64,
    fft: std::sync::Arc<dyn rustfft::Fft<f32>>,
}

impl SpectrumProbe {
    const N: usize = 4096;

    fn new(rate: u32) -> Self {
        Self {
            block: Vec::with_capacity(Self::N),
            acc: vec![0.0; Self::N / 2],
            blocks: 0,
            every: (rate as u64 * 2).max(Self::N as u64),
            since: 0,
            fft: FftPlanner::<f32>::new().plan_fft_forward(Self::N),
        }
    }

    fn push(&mut self, s: f32) {
        if self.block.len() < Self::N && self.since >= self.every {
            self.block.push(s);
            if self.block.len() == Self::N {
                let w = hann(Self::N);
                let mut buf: Vec<Complex<f32>> = self.block.iter().zip(&w).map(|(x, w)| Complex::new(x * w, 0.0)).collect();
                self.fft.process(&mut buf);
                for (a, c) in self.acc.iter_mut().zip(&buf) {
                    *a += c.norm_sqr() as f64;
                }
                self.blocks += 1;
                self.block.clear();
                self.since = 0;
            }
            return;
        }
        self.since += 1;
    }

    /// (cutoff Hz, sharp) — where the spectrum falls 60 dB under the 1–4 kHz level, and whether
    /// it drops off a cliff there.
    fn cutoff(&self, rate: u32) -> Option<(f32, bool)> {
        if self.blocks < 3 {
            return None;
        }
        let bin_hz = rate as f32 / Self::N as f32;
        let db: Vec<f32> = self.acc.iter().map(|p| (10.0 * ((p / self.blocks as f64) + 1e-20).log10()) as f32).collect();
        let smooth: Vec<f32> = (0..db.len())
            .map(|k| {
                let (a, b) = (k.saturating_sub(4), (k + 5).min(db.len()));
                db[a..b].iter().sum::<f32>() / (b - a) as f32
            })
            .collect();
        let band = |lo: f32, hi: f32| ((lo / bin_hz) as usize, ((hi / bin_hz) as usize).min(smooth.len() - 1));
        let (a, b) = band(1000.0, 4000.0);
        let reference = smooth[a..=b].iter().sum::<f32>() / (b - a + 1) as f32;
        let floor = reference - 60.0;
        let top = smooth.len() - 6;
        let k = (1..top).rev().find(|&k| smooth[k] > floor)?;
        // A lossy low-pass falls tens of dB within a few hundred Hz.
        let span = (600.0 / bin_hz).ceil() as usize;
        let after = smooth.get(k + span).copied().unwrap_or(smooth[top]);
        let sharp = k + span < top && smooth[k.saturating_sub(span)] - after > 30.0;
        Some((k as f32 * bin_hz, sharp))
    }
}

/// advanced adds loudness and the spectrum check.
pub fn analyze_with(path: &Path, advanced: bool) -> Result<Analysis, String> {
    let container = probe_container(path);
    let alac_bits = match &container {
        Some(Container::Mp4(m)) => m.alac_bits,
        _ => None,
    };
    let mut d = match decode_mono(path, alac_bits, advanced) {
        Ok(d) => d,
        // Codecs Symphonia can't decode (E-AC-3 / Atmos, AC-4, TrueHD, ...) go through ffmpeg.
        Err(e) => decode_ffmpeg(path, container.as_ref()).map_err(|fe| format!("{e}; {fe}"))?,
    };
    match &container {
        Some(Container::Mp4(m)) if m.joc.is_some() => d.tier = "Atmos",
        Some(Container::Wav { dolby: true, .. }) => d.tier = "Atmos master",
        Some(Container::Wav { adm: true, .. }) => d.tier = "ADM",
        Some(Container::Dsd { .. }) => d.tier = "DSD",
        _ => {}
    }
    if (d.x.len() as f32) < d.sr * 3.0 {
        return Err("audio too short (need at least 3 s)".into());
    }
    let (bpm, bpm_conf, bpm_alt) = detect_bpm(&d.x, d.sr);
    let (tonic, minor, key_conf, key_alt) = detect_key(&d.x, d.sr);
    let m = read_meta(path);
    Ok(Analysis {
        bpm_conf: Some(bpm_conf),
        bpm_alt,
        key_conf: Some(key_conf),
        key_alt,
        advanced,
        lufs: d.lufs,
        true_peak: d.true_peak,
        cutoff_hz: d.cutoff.map(|c| c.0),
        cutoff_sharp: d.cutoff.is_some_and(|c| c.1),
        bpm,
        tonic,
        minor,
        duration: d.duration,
        title: m.title,
        artist: m.artist,
        album: m.album,
        quality: d.quality,
        tier: d.tier.into(),
        rating: m.rating,
        tags: m.tags,
        meta_version: META_VERSION,
        year: m.year,
        genre: m.genre,
    })
}

pub fn key_name(tonic: u8, minor: bool) -> &'static str {
    if minor { MINOR_NAMES[tonic as usize % 12] } else { MAJOR_NAMES[tonic as usize % 12] }
}

/// Camelot wheel position: (1..=12, 'A' for minor / 'B' for major).
pub fn camelot(tonic: u8, minor: bool) -> (u8, char) {
    let t = tonic as u32 % 12;
    if minor { (((t * 7 + 4) % 12 + 1) as u8, 'A') } else { (((t * 7 + 7) % 12 + 1) as u8, 'B') }
}

/// NFC-normalises text and trims it. macOS file names and some taggers store accented letters
/// decomposed (e + combining mark), which renders badly and breaks search for Vietnamese etc.
pub fn clean_text(s: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    s.trim_matches(|c: char| c.is_whitespace() || c == '\0').nfc().collect()
}

/// Repairs tags written in a legacy code page (Shift-JIS, GBK, Big5, EUC-KR, Windows-1258, ...)
/// that the decoder read as Latin-1, or UTF-8 that was double-encoded.
fn fix_mojibake(s: &str) -> String {
    let latin1 = s.chars().all(|c| (c as u32) <= 0xFF) && s.chars().any(|c| (c as u32) >= 0x80);
    if !latin1 {
        return s.to_string();
    }
    let bytes: Vec<u8> = s.chars().map(|c| c as u8).collect();
    if let Ok(utf8) = std::str::from_utf8(&bytes) {
        return utf8.to_string();
    }
    let mut det = chardetng::EncodingDetector::new(chardetng::Iso2022JpDetection::Deny);
    det.feed(&bytes, true);
    let enc = det.guess(None, chardetng::Utf8Detection::Allow);
    if enc == encoding_rs::WINDOWS_1252 {
        return s.to_string(); // genuinely Latin text (Spanish, French, ...)
    }
    match enc.decode_without_bom_handling_and_without_replacement(&bytes) {
        Some(fixed) => fixed.into_owned(),
        None => s.to_string(),
    }
}

/// Splits "Artist - Title" (also with en/em/full-width dashes).
fn split_artist_title(stem: &str) -> Option<(&str, &str)> {
    for sep in [" - ", " – ", " — ", " － ", "－", " ー "] {
        if let Some((a, t)) = stem.split_once(sep) {
            if !a.trim().is_empty() && !t.trim().is_empty() {
                return Some((a, t));
            }
        }
    }
    None
}

/// What the file's own tags say.
#[derive(Default)]
pub struct Meta {
    pub title: String,
    pub artist: String,
    pub album: String,
    /// 1..=5 stars.
    pub rating: Option<u8>,
    /// Genre, grouping and mood, split into single tags.
    pub tags: Vec<String>,
    pub year: Option<u16>,
    pub genre: String,
}

/// First plausible year (1900..=2100) in a date string like "2019-04-05" or "05/04/2019".
fn year_in(s: &str) -> Option<u16> {
    let b = s.as_bytes();
    (0..b.len().saturating_sub(3)).find_map(|i| {
        let w = &b[i..i + 4];
        let digits = w.iter().all(u8::is_ascii_digit);
        let edge_ok = (i == 0 || !b[i - 1].is_ascii_digit()) && (i + 4 == b.len() || !b[i + 4].is_ascii_digit());
        if !digits || !edge_ok {
            return None;
        }
        let y: u16 = std::str::from_utf8(w).ok()?.parse().ok()?;
        (1900..=2100).contains(&y).then_some(y)
    })
}

/// POPM (0..=255, Windows Media Player buckets) to stars.
fn popm_stars(v: u64) -> Option<u8> {
    match v {
        0 => None,
        1..=31 => Some(1),
        32..=95 => Some(2),
        96..=159 => Some(3),
        160..=223 => Some(4),
        _ => Some(5),
    }
}

fn push_tags(out: &mut Vec<String>, s: &str) {
    for part in s.split([';', ',', '/', '\u{ff0c}', '\u{3001}']) {
        let t = clean_text(&fix_mojibake(part));
        if !t.is_empty() && !out.iter().any(|x| x.eq_ignore_ascii_case(&t)) {
            out.push(t);
        }
    }
}

/// What's inside an MP4/MOV-style container, so artwork videos aren't imported as songs.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum MediaKind {
    Audio,
    /// Video with no sound (e.g. Apple Music motion artwork).
    SilentVideo,
    /// Video with sound (a music video).
    MusicVideo,
    Unknown,
}

pub fn media_kind(path: &Path) -> MediaKind {
    let Ok(src) = std::fs::File::open(path) else { return MediaKind::Unknown };
    let mss = MediaSourceStream::new(Box::new(src), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let Ok(format) = symphonia::default::get_probe().probe(&hint, mss, FormatOptions::default(), MetadataOptions::default()) else {
        return MediaKind::Unknown;
    };
    match (format.default_track(TrackType::Audio).is_some(), format.default_track(TrackType::Video).is_some()) {
        (false, true) => MediaKind::SilentVideo,
        (true, true) => MediaKind::MusicVideo,
        (true, false) => MediaKind::Audio,
        (false, false) => MediaKind::Unknown,
    }
}

/// A fingerprint of a file's audio (codec, rate and the first packets), to check a tag edit
/// left the sound untouched. None when Symphonia can't read the file.
pub fn audio_sig(path: &Path) -> Option<String> {
    let src = std::fs::File::open(path).ok()?;
    let mss = MediaSourceStream::new(Box::new(src), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let mut format = symphonia::default::get_probe().probe(&hint, mss, FormatOptions::default(), MetadataOptions::default()).ok()?;
    let track = format.default_track(TrackType::Audio)?;
    let id = track.id;
    let params = track.codec_params.as_ref().and_then(|p| p.audio())?;
    let mut sig = format!("{:?}/{:?}/{:?}", params.codec, params.sample_rate, params.channels);
    let (mut n, mut bytes, mut hash) = (0u32, 0usize, 0u64);
    while n < 400 {
        match format.next_packet() {
            Ok(Some(p)) if p.track_id == id => {
                n += 1;
                bytes += p.data.len();
                for b in p.data.iter().step_by(97) {
                    hash = hash.wrapping_mul(1_099_511_628_211).wrapping_add(*b as u64);
                }
            }
            Ok(Some(_)) => {}
            _ => break,
        }
    }
    sig.push_str(&format!("/{n}/{bytes}/{hash:x}"));
    Some(sig)
}

/// The picture embedded in the file, front cover first.
pub fn embedded_art(path: &Path) -> Option<Vec<u8>> {
    use symphonia::core::meta::StandardVisualKey;
    let src = std::fs::File::open(path).ok()?;
    let mss = MediaSourceStream::new(Box::new(src), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let mut format = symphonia::default::get_probe().probe(&hint, mss, FormatOptions::default(), MetadataOptions::default()).ok()?;
    let mut md = format.metadata();
    let rev = md.skip_to_latest()?;
    let visuals: Vec<_> = rev.media.visuals.iter().chain(rev.per_track.iter().flat_map(|t| t.metadata.visuals.iter())).collect();
    visuals
        .iter()
        .find(|v| v.usage == Some(StandardVisualKey::FrontCover))
        .or_else(|| visuals.first())
        .map(|v| v.data.to_vec())
}

/// Title, artist, album, rating and genre-style tags, falling back to "Artist - Title" in the file name.
pub fn read_meta(path: &Path) -> Meta {
    use symphonia::core::meta::RawValue;
    let mut m = Meta::default();
    let probed = std::fs::File::open(path).ok().and_then(|src| {
        let mss = MediaSourceStream::new(Box::new(src), Default::default());
        let mut hint = Hint::new();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(ext);
        }
        symphonia::default::get_probe()
            .probe(&hint, mss, FormatOptions::default(), MetadataOptions::default())
            .ok()
    });
    if let Some(mut format) = probed {
        let mut md = format.metadata();
        if let Some(rev) = md.skip_to_latest() {
            let tags = rev.media.tags.iter().chain(rev.per_track.iter().flat_map(|t| t.metadata.tags.iter()));
            for tag in tags {
                match &tag.std {
                    Some(StandardTag::TrackTitle(s)) if m.title.is_empty() => m.title = clean_text(&fix_mojibake(s)),
                    Some(StandardTag::Artist(s)) if m.artist.is_empty() => m.artist = clean_text(&fix_mojibake(s)),
                    Some(StandardTag::Album(s)) if m.album.is_empty() => m.album = clean_text(&fix_mojibake(s)),
                    Some(StandardTag::Genre(s)) => {
                        if m.genre.is_empty() {
                            m.genre = clean_text(&fix_mojibake(s));
                        }
                        push_tags(&mut m.tags, s)
                    }
                    Some(StandardTag::Grouping(s)) | Some(StandardTag::Mood(s)) => push_tags(&mut m.tags, s),
                    Some(StandardTag::RecordingYear(y)) | Some(StandardTag::ReleaseYear(y)) | Some(StandardTag::OriginalReleaseYear(y))
                        if m.year.is_none() && (1900..=2100).contains(y) =>
                    {
                        m.year = Some(*y)
                    }
                    Some(StandardTag::RecordingDate(s)) | Some(StandardTag::ReleaseDate(s)) | Some(StandardTag::OriginalReleaseDate(s))
                        if m.year.is_none() =>
                    {
                        m.year = year_in(s)
                    }
                    Some(StandardTag::Rating(ppm)) if m.rating.is_none() && *ppm > 0 => {
                        m.rating = Some(((*ppm as f32 / 1_000_000.0) * 5.0).round().clamp(1.0, 5.0) as u8);
                    }
                    _ => {
                        let key = tag.raw.key.to_ascii_uppercase();
                        if m.rating.is_none() {
                            m.rating = match (key.as_str(), &tag.raw.value) {
                                ("POPM", RawValue::UnsignedInt(v)) => popm_stars(*v),
                                ("POPM", RawValue::SignedInt(v)) => popm_stars(*v as u64),
                                ("FMPS_RATING", RawValue::String(s)) => s
                                    .trim()
                                    .parse::<f32>()
                                    .ok()
                                    .filter(|v| *v > 0.0)
                                    .map(|v| (v * 5.0).round().clamp(1.0, 5.0) as u8),
                                _ => None,
                            };
                        }
                        if matches!(key.as_str(), "GENRE" | "TCON" | "STYLE" | "MOOD" | "TMOO" | "GROUPING" | "TIT1") {
                            match &tag.raw.value {
                                RawValue::String(s) => push_tags(&mut m.tags, s),
                                RawValue::StringList(l) => l.iter().for_each(|s| push_tags(&mut m.tags, s)),
                                _ => {}
                            }
                        }
                    }
                }
            }
        }
    }
    // Tags Symphonia doesn't reach (e.g. ID3 or INFO after a WAV's audio data): ask lofty.
    if m.title.is_empty() {
        if let Ok((f, _)) = crate::tags::read(path) {
            m.title = clean_text(&f.title);
            if m.artist.is_empty() {
                m.artist = clean_text(&f.artist);
            }
            if m.album.is_empty() {
                m.album = clean_text(&f.album);
            }
            if m.genre.is_empty() && !f.genre.is_empty() {
                m.genre = clean_text(&f.genre);
                push_tags(&mut m.tags, &f.genre);
            }
            if m.year.is_none() {
                m.year = year_in(&f.year);
            }
        }
    }
    if m.title.is_empty() {
        let stem = clean_text(&path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default());
        match split_artist_title(&stem) {
            Some((a, t)) if m.artist.is_empty() => {
                m.artist = clean_text(a);
                m.title = clean_text(t);
            }
            _ => m.title = stem,
        }
    }
    m
}

/// Re-reads only the tag-derived fields of a cached analysis.
pub fn refresh_meta(path: &Path, a: &mut Analysis) {
    let m = read_meta(path);
    (a.title, a.artist, a.album, a.rating, a.tags, a.year, a.genre) = (m.title, m.artist, m.album, m.rating, m.tags, m.year, m.genre);
    a.meta_version = META_VERSION;
}

fn khz(rate: u32) -> String {
    let k = rate as f32 / 1000.0;
    if (k - k.round()).abs() < 0.01 { format!("{k:.0} kHz") } else { format!("{k:.1} kHz") }
}

fn layout(channels: usize) -> String {
    match channels {
        1 => "mono".into(),
        2 => "stereo".into(),
        6 => "5.1".into(),
        8 => "7.1".into(),
        10 => "5.1.4".into(),
        12 => "7.1.4".into(),
        n => format!("{n} ch"),
    }
}

fn kbps(bytes: u64, secs: f32) -> String {
    format!("{:.0} kbps", bytes as f32 * 8.0 / secs.max(0.001) / 1000.0)
}

struct Mp4Audio {
    fourcc: [u8; 4],
    channels: u16,
    rate: u32,
    /// ALAC only: bit depth.
    alac_bits: Option<u32>,
    /// E-AC-3 only: (bitrate kbps, bed layout).
    ec3: Option<(u32, String)>,
    /// E-AC-3 JOC (Dolby Atmos) complexity index, i.e. the object count.
    joc: Option<u8>,
}

enum Container {
    Mp4(Mp4Audio),
    /// adm: has ADM metadata (chna/axml); dolby: has a Dolby Atmos master metadata chunk (dbmd).
    Wav { adm: bool, dolby: bool },
    /// DSD in a DSF or DSDIFF (.dff) file. dst: DST-compressed DSDIFF.
    Dsd { rate: u32, channels: u32, data_bytes: u64, dst: bool },
}

fn probe_container(path: &Path) -> Option<Container> {
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let mut head = [0u8; 12];
    f.read_exact(&mut head).ok()?;
    if &head[0..4] == b"DSD " {
        // DSF: "DSD " chunk (28 bytes), then "fmt " chunk; all little-endian.
        let mut b = [0u8; 80];
        f.seek(SeekFrom::Start(0)).ok()?;
        f.read_exact(&mut b).ok()?;
        if &b[28..32] != b"fmt " {
            return None;
        }
        let u32le = |o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap());
        let fmt_size = u64::from_le_bytes(b[32..40].try_into().unwrap());
        let mut data_bytes = 0;
        let mut d = [0u8; 12];
        if f.seek(SeekFrom::Start(28 + fmt_size)).is_ok() && f.read_exact(&mut d).is_ok() && &d[0..4] == b"data" {
            data_bytes = u64::from_le_bytes(d[4..12].try_into().unwrap()).saturating_sub(12);
        }
        return Some(Container::Dsd { rate: u32le(56), channels: u32le(52), data_bytes, dst: false });
    }
    if &head[0..4] == b"FRM8" {
        // DSDIFF: big-endian chunks with 64-bit sizes.
        let mut form = [0u8; 4];
        f.seek(SeekFrom::Start(12)).ok()?;
        f.read_exact(&mut form).ok()?;
        if &form != b"DSD " {
            return None;
        }
        let (mut rate, mut channels, mut data_bytes, mut dst) = (0u32, 0u32, 0u64, false);
        let mut pos = 16u64;
        let mut h = [0u8; 12];
        while pos + 12 <= len {
            f.seek(SeekFrom::Start(pos)).ok()?;
            f.read_exact(&mut h).ok()?;
            let size = u64::from_be_bytes(h[4..12].try_into().unwrap());
            match &h[0..4] {
                b"PROP" if size < 1 << 20 => {
                    let mut p = vec![0u8; size as usize];
                    f.read_exact(&mut p).ok()?;
                    let mut q = 4; // skip "SND "
                    while q + 12 <= p.len() {
                        let sz = u64::from_be_bytes(p[q + 4..q + 12].try_into().unwrap()) as usize;
                        let body = p.get(q + 12..q + 12 + sz).unwrap_or(&[]);
                        match &p[q..q + 4] {
                            b"FS  " if body.len() >= 4 => rate = u32::from_be_bytes(body[0..4].try_into().unwrap()),
                            b"CHNL" if body.len() >= 2 => channels = u16::from_be_bytes([body[0], body[1]]) as u32,
                            b"CMPR" => dst = body.starts_with(b"DST "),
                            _ => {}
                        }
                        q += 12 + sz + (sz & 1);
                    }
                }
                b"DSD " | b"DST " => data_bytes = size,
                _ => {}
            }
            pos += 12 + size + (size & 1);
        }
        return Some(Container::Dsd { rate, channels, data_bytes, dst });
    }
    if &head[4..8] == b"ftyp" {
        return probe_mp4(&mut f, len).map(Container::Mp4);
    }
    if matches!(&head[0..4], b"RIFF" | b"RF64" | b"BW64") && &head[8..12] == b"WAVE" {
        let (mut adm, mut dolby) = (false, false);
        let mut data_size64 = None;
        let mut pos = 12u64;
        let mut h = [0u8; 8];
        while pos + 8 <= len {
            f.seek(SeekFrom::Start(pos)).ok()?;
            if f.read_exact(&mut h).is_err() {
                break;
            }
            let mut size = u32::from_le_bytes([h[4], h[5], h[6], h[7]]) as u64;
            match &h[0..4] {
                b"ds64" => {
                    let mut b = [0u8; 16];
                    f.read_exact(&mut b).ok()?;
                    data_size64 = Some(u64::from_le_bytes(b[8..16].try_into().unwrap()));
                }
                b"data" if size == 0xFFFF_FFFF => size = data_size64?,
                b"chna" | b"axml" => adm = true,
                b"dbmd" => dolby = true,
                _ => {}
            }
            pos += 8 + size + (size & 1);
        }
        return Some(Container::Wav { adm, dolby });
    }
    None
}

/// Iterates the boxes in an MP4 byte slice as (type, payload).
fn boxes(mut d: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    std::iter::from_fn(move || {
        if d.len() < 8 {
            return None;
        }
        let size = u32::from_be_bytes(d[0..4].try_into().unwrap()) as usize;
        let ty: [u8; 4] = d[4..8].try_into().unwrap();
        let (hdr, size) = match size {
            0 => (8, d.len()),
            1 if d.len() >= 16 => (16, u64::from_be_bytes(d[8..16].try_into().unwrap()) as usize),
            s => (8, s),
        };
        if size < hdr || size > d.len() {
            return None;
        }
        let payload = &d[hdr..size];
        d = &d[size..];
        Some((ty, payload))
    })
}

fn child<'a>(d: &'a [u8], ty: &[u8; 4]) -> Option<&'a [u8]> {
    boxes(d).find(|(t, _)| t == ty).map(|(_, p)| p)
}

/// Reads the first audio track's sample entry (and its dec3 box, if E-AC-3) from the moov box.
fn probe_mp4(f: &mut std::fs::File, len: u64) -> Option<Mp4Audio> {
    let mut pos = 0u64;
    let moov = loop {
        if pos + 8 > len {
            return None;
        }
        f.seek(SeekFrom::Start(pos)).ok()?;
        let mut h = [0u8; 16];
        f.read_exact(&mut h[..8]).ok()?;
        let mut size = u32::from_be_bytes(h[0..4].try_into().unwrap()) as u64;
        let mut hdr = 8u64;
        if size == 1 {
            f.read_exact(&mut h[8..]).ok()?;
            size = u64::from_be_bytes(h[8..16].try_into().unwrap());
            hdr = 16;
        } else if size == 0 {
            size = len - pos;
        }
        if size < hdr {
            return None;
        }
        if &h[4..8] == b"moov" {
            if size > 256 << 20 {
                return None;
            }
            let mut buf = vec![0u8; (size - hdr) as usize];
            f.read_exact(&mut buf).ok()?;
            break buf;
        }
        pos += size;
    };

    for (ty, trak) in boxes(&moov) {
        if &ty != b"trak" {
            continue;
        }
        let Some(mdia) = child(trak, b"mdia") else { continue };
        let is_audio = child(mdia, b"hdlr").is_some_and(|h| h.len() >= 12 && &h[8..12] == b"soun");
        if !is_audio {
            continue;
        }
        let stsd = child(mdia, b"minf")
            .and_then(|m| child(m, b"stbl"))
            .and_then(|s| child(s, b"stsd"))?;
        let (fourcc, entry) = boxes(stsd.get(8..)?).next()?;
        if entry.len() < 28 {
            return None;
        }
        let mut a = Mp4Audio {
            fourcc,
            channels: u16::from_be_bytes([entry[16], entry[17]]),
            rate: u32::from_be_bytes(entry[24..28].try_into().unwrap()) >> 16,
            alac_bits: None,
            ec3: None,
            joc: None,
        };
        // QuickTime sound sample description v1 / v2 carry extra fields before the child boxes.
        let kids = match u16::from_be_bytes([entry[8], entry[9]]) {
            1 => entry.get(44..),
            2 => entry.get(64..),
            _ => entry.get(28..),
        }
        .unwrap_or(&[]);
        a.alac_bits = child(kids, b"alac").filter(|d| d.len() >= 10).map(|d| d[9] as u32);
        if let Some(d) = child(kids, b"dec3").filter(|d| d.len() >= 5) {
            // data_rate(13) num_ind_sub(3) | fscod(2) bsid(5) rsvd(1) asvc(1) bsmod(3) acmod(3) lfeon(1) | rsvd(3) num_dep_sub(4) chan_loc(9)/rsvd(1)
            let rate_kbps = (u16::from_be_bytes([d[0], d[1]]) >> 3) as u32;
            let acmod = (d[3] >> 1) & 7;
            let lfe = (d[3] & 1) as u32;
            let mut mains = [2u32, 1, 2, 3, 3, 4, 4, 5][acmod as usize];
            let mut lfes = lfe;
            let num_dep = (d[4] >> 1) & 0xF;
            let mut used = 5;
            if num_dep > 0 && d.len() >= 6 {
                let loc = (((d[4] & 1) as u16) << 8) | d[5] as u16;
                for (bit, n) in [(0, 2), (1, 2), (2, 1), (3, 1), (4, 2), (5, 2), (6, 2), (7, 1)] {
                    if loc & (1 << bit) != 0 {
                        mains += n;
                    }
                }
                lfes += (loc >> 8) as u32 & 1;
                used = 6;
            }
            a.ec3 = Some((rate_kbps, format!("{mains}.{lfes}")));
            // Optional trailer: rsvd(7) flag_ec3_extension_type_a(1) complexity_index_type_a(8)
            if d.len() >= used + 2 && d[used] & 1 == 1 {
                a.joc = Some(d[used + 1]);
            }
        }
        return Some(a);
    }
    None
}

/// Decodes via an ffmpeg binary, for codecs Symphonia has no decoder for.
/// An ffmpeg binary, if one is installed.
pub fn ffmpeg_bin() -> Option<&'static str> {
    ["/opt/homebrew/bin/ffmpeg", "/usr/local/bin/ffmpeg", "/usr/bin/ffmpeg", "ffmpeg"]
        .into_iter()
        .find(|b| std::process::Command::new(b).arg("-version").stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().is_ok_and(|s| s.success()))
}

fn decode_ffmpeg(path: &Path, container: Option<&Container>) -> Result<Decoded, String> {
    const RATE: u32 = 11025;
    let mut out = None;
    for bin in ["/opt/homebrew/bin/ffmpeg", "/usr/local/bin/ffmpeg", "ffmpeg"] {
        let mut cmd = Command::new(bin);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let run = cmd
            .args(["-v", "error", "-nostdin", "-i"])
            .arg(path)
            .args(["-vn", "-map", "0:a:0", "-ac", "1", "-ar", &RATE.to_string(), "-f", "f32le", "-"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output();
        if let Ok(o) = run {
            out = Some(o);
            break;
        }
    }
    let out = out.ok_or("ffmpeg not found for fallback decode")?;
    let x: Vec<f32> = out
        .stdout
        .chunks_exact(4)
        .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .collect();
    if x.is_empty() {
        return Err("ffmpeg could not decode it either".into());
    }
    let duration = x.len() as f32 / RATE as f32;

    let quality = match container {
        Some(Container::Mp4(m)) => {
            let codec = match &m.fourcc {
                b"ec-3" if m.joc.is_some() => "E-AC-3 JOC".to_string(),
                b"ec-3" => "E-AC-3".into(),
                b"ac-3" => "AC-3".into(),
                b"ac-4" => "AC-4".into(),
                b"mlpa" => "TrueHD".into(),
                other => String::from_utf8_lossy(other).trim().to_string(),
            };
            let mut parts = vec![codec, khz(m.rate)];
            match (&m.ec3, m.joc) {
                (Some((_, bed)), Some(objects)) => parts.push(format!("{bed} bed + {objects} obj")),
                (Some((_, bed)), None) => parts.push(bed.clone()),
                _ => parts.push(layout(m.channels as usize)),
            }
            if let Some((rate, _)) = &m.ec3 {
                parts.push(format!("{rate} kbps"));
            }
            parts.join(" · ")
        }
        Some(Container::Dsd { rate, channels, data_bytes, dst }) => {
            let mut parts = vec![
                format!("{}DSD{}", if *dst { "DST " } else { "" }, (*rate as f32 / 44100.0).round()),
                format!("{:.1} MHz", *rate as f32 / 1e6),
                "1-bit".into(),
                layout(*channels as usize),
            ];
            if *data_bytes > 0 {
                parts.push(kbps(*data_bytes, duration));
            }
            parts.join(" · ")
        }
        _ => "decoded via ffmpeg".into(),
    };
    Ok(Decoded { x, sr: RATE as f32, duration, quality, tier: "Lossy", lufs: None, true_peak: None, cutoff: None })
}

/// Decodes the first audio track to mono, box-decimated to roughly 11 kHz.
/// Analysed files are read once: keep them out of the OS file cache so big libraries
/// (multi-GB Atmos masters) don't push everything else out of memory.
pub fn open_uncached(path: &Path) -> std::io::Result<std::fs::File> {
    let f = std::fs::File::open(path)?;
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::io::AsRawFd;
        unsafe {
            libc::fcntl(f.as_raw_fd(), libc::F_NOCACHE, 1);
        }
    }
    Ok(f)
}

fn decode_mono(path: &Path, bits_hint: Option<u32>, advanced: bool) -> Result<Decoded, String> {
    let src = open_uncached(path).map_err(|e| format!("open failed: {e}"))?;
    let mss = MediaSourceStream::new(Box::new(src), Default::default());

    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }

    let mut format = symphonia::default::get_probe()
        .probe(&hint, mss, FormatOptions::default(), MetadataOptions::default())
        .map_err(|e| format!("unsupported format: {e}"))?;

    let track = format.default_track(TrackType::Audio).ok_or("no audio track")?;
    let track_id = track.id;
    let params = track
        .codec_params
        .as_ref()
        .and_then(|p| p.audio())
        .ok_or("no audio codec parameters")?;
    let codecs = symphonia::default::get_codecs();
    let short = codecs.get_audio_decoder(params.codec).map_or("", |r| r.codec.info.short_name);
    let bits = params.bits_per_sample.or(bits_hint);
    let mut decoder = codecs
        .make_audio_decoder(params, &AudioDecoderOptions::default())
        .map_err(|e| format!("unsupported codec: {e}"))?;
    let mut channels = 0usize;
    let mut bytes = 0u64;

    let mut out: Vec<f32> = Vec::new();
    let mut buf: Vec<f32> = Vec::new();
    let mut loud: Option<ebur128::EbuR128> = None;
    let mut probe: Option<SpectrumProbe> = None;
    let mut stereo: Vec<f32> = Vec::new();
    let mut rate = 0u32;
    let mut factor = 1usize;
    let (mut acc, mut n_acc) = (0.0f32, 0usize);
    let mut frames = 0u64;

    loop {
        let packet = match format.next_packet() {
            Ok(Some(p)) => p,
            Ok(None) => break,
            Err(e) => {
                if out.is_empty() {
                    return Err(format!("read failed: {e}"));
                }
                break; // keep what we decoded so far
            }
        };
        if packet.track_id != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(d) => d,
            Err(Error::DecodeError(_)) | Err(Error::IoError(_)) => continue,
            Err(e) => {
                if out.is_empty() {
                    return Err(format!("decode failed: {e}"));
                }
                break;
            }
        };
        bytes += packet.data.len() as u64;
        let ch = decoded.spec().channels().count().max(1);
        if rate == 0 {
            channels = ch;
            rate = decoded.spec().rate();
            factor = ((rate as f32 / 11025.0).round() as usize).max(1);
            if advanced {
                // Loudness of the front pair (a mix's L/R; for Atmos masters the bed's).
                loud = ebur128::EbuR128::new(ch.min(2) as u32, rate, ebur128::Mode::I | ebur128::Mode::TRUE_PEAK).ok();
                probe = Some(SpectrumProbe::new(rate));
            }
        }
        decoded.copy_to_vec_interleaved(&mut buf);
        if let Some(l) = loud.as_mut() {
            if ch <= 2 {
                let _ = l.add_frames_f32(&buf);
            } else {
                stereo.clear();
                stereo.extend(buf.chunks_exact(ch).flat_map(|f| [f[0], f[1]]));
                let _ = l.add_frames_f32(&stereo);
            }
        }
        for frame in buf.chunks_exact(ch) {
            let mono = frame.iter().sum::<f32>() / ch as f32;
            if let Some(p) = probe.as_mut() {
                p.push(mono);
            }
            acc += mono;
            n_acc += 1;
            if n_acc == factor {
                out.push(acc / factor as f32);
                acc = 0.0;
                n_acc = 0;
            }
        }
        frames += (buf.len() / ch) as u64;
    }

    if rate == 0 || out.is_empty() {
        return Err("no audio decoded".into());
    }
    let duration = frames as f32 / rate as f32;

    let pcm = short.starts_with("pcm");
    let float = pcm && short.contains("_f");
    let lossless = (pcm && !short.contains("law")) || matches!(short, "flac" | "alac" | "wavpack" | "ape");
    let codec = match short {
        "" => "?".to_string(),
        s if pcm => if float { "PCM float".into() } else { let _ = s; "PCM".into() },
        s => s.to_ascii_uppercase(),
    };
    let mut parts = vec![codec, khz(rate)];
    if let Some(b) = bits.filter(|_| lossless) {
        parts.push(format!("{b}-bit"));
    }
    parts.push(layout(channels));
    parts.push(kbps(bytes, duration));
    let tier = if !lossless { "Lossy" } else { lossless_tier(rate) };

    let lufs = loud.as_ref().and_then(|l| l.loudness_global().ok()).filter(|v| v.is_finite()).map(|v| v as f32);
    let true_peak = loud.as_ref().and_then(|l| {
        let n = if channels >= 2 { 2 } else { 1 };
        (0..n).filter_map(|c| l.true_peak(c).ok()).fold(None, |m: Option<f64>, v| Some(m.map_or(v, |m| m.max(v))))
    });
    let true_peak = true_peak.filter(|v| *v > 0.0).map(|v| (20.0 * v.log10()) as f32);
    let cutoff = probe.as_ref().and_then(|p| p.cutoff(rate));
    Ok(Decoded { x: out, sr: rate as f32 / factor as f32, duration, quality: parts.join(" · "), tier, lufs, true_peak, cutoff })
}

fn hann(n: usize) -> Vec<f32> {
    (0..n)
        .map(|i| 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / n as f32).cos())
        .collect()
}

/// Calls f(magnitudes of bins 0..win/2) for every hop.
fn stft(x: &[f32], win: usize, hop: usize, mut f: impl FnMut(&[f32])) {
    let fft = FftPlanner::<f32>::new().plan_fft_forward(win);
    let w = hann(win);
    let mut buf = vec![Complex::new(0.0f32, 0.0); win];
    let mut mag = vec![0.0f32; win / 2];
    let mut pos = 0;
    while pos + win <= x.len() {
        for i in 0..win {
            buf[i] = Complex::new(x[pos + i] * w[i], 0.0);
        }
        fft.process(&mut buf);
        for (m, c) in mag.iter_mut().zip(&buf) {
            *m = c.norm();
        }
        f(&mag);
        pos += hop;
    }
}

/// (bpm, confidence 0..1, half/double alternative if it fits almost as well)
fn detect_bpm(x: &[f32], sr: f32) -> (f32, f32, Option<f32>) {
    const WIN: usize = 512;
    const HOP: usize = 128;
    let fps = sr / HOP as f32;

    // Log-compressed spectral flux.
    let mut prev = vec![0.0f32; WIN / 2];
    let mut env: Vec<f32> = Vec::with_capacity(x.len() / HOP);
    stft(x, WIN, HOP, |mag| {
        let mut flux = 0.0;
        for (m, p) in mag.iter().zip(prev.iter_mut()) {
            let v = (1.0 + 100.0 * m / (WIN as f32 / 4.0)).ln();
            flux += (v - *p).max(0.0);
            *p = v;
        }
        env.push(flux);
    });
    let n = env.len();
    if n < 16 {
        return (0.0, 0.0, None);
    }

    // Subtract a local average (~0.8 s), half-wave rectify, remove the mean.
    let half = (fps * 0.4) as usize;
    let mut prefix = vec![0.0f64; n + 1];
    for i in 0..n {
        prefix[i + 1] = prefix[i] + env[i] as f64;
    }
    let mut e: Vec<f32> = (0..n)
        .map(|i| {
            let (a, b) = (i.saturating_sub(half), (i + half + 1).min(n));
            (env[i] - ((prefix[b] - prefix[a]) / (b - a) as f64) as f32).max(0.0)
        })
        .collect();
    let mean = e.iter().sum::<f32>() / n as f32;
    e.iter_mut().for_each(|v| *v -= mean);

    // Autocorrelation out to 16 beats at 60 BPM.
    let max_lag = ((16.0 * fps) as usize + 2).min(n / 2);
    let mut acf = vec![0.0f32; max_lag + 1];
    for (lag, a) in acf.iter_mut().enumerate() {
        let s: f32 = e[..n - lag].iter().zip(&e[lag..]).map(|(p, q)| p * q).sum();
        *a = s / (n - lag) as f32;
    }
    let at = |lag: f32| -> Option<f32> {
        let i = lag.floor() as usize;
        if i + 1 > max_lag {
            return None;
        }
        let fr = lag - i as f32;
        Some(acf[i] * (1.0 - fr) + acf[i + 1] * fr)
    };
    // Autocorrelation at the first k_max multiples of the beat period: (mean, min).
    // A real beat period peaks at every multiple; 1.5x the period (beat + off-beat hats)
    // only peaks fully at every other one, which the min exposes.
    let comb = |bpm: f32, k_max: usize| -> (f32, f32) {
        let period = 60.0 * fps / bpm;
        let (mut s, mut lo, mut c) = (0.0, f32::MAX, 0);
        for k in 1..=k_max {
            match at(period * k as f32) {
                Some(v) => {
                    s += v;
                    lo = lo.min(v);
                    c += 1;
                }
                None => break,
            }
        }
        if c == 0 { (0.0, 0.0) } else { (s / c as f32, lo) }
    };

    // Coarse search with a log-normal tempo prior to settle half/double tempo.
    let mut best = (f32::MIN, 120.0f32);
    let mut coarse: Vec<(f32, f32)> = Vec::with_capacity(1400);
    let mut bpm = 60.0f32;
    while bpm <= 200.0 {
        let prior = (-0.5 * (bpm / 135.0).log2().powi(2)).exp();
        let s = comb(bpm, 4).1 * prior;
        coarse.push((bpm, s));
        if s > best.0 {
            best = (s, bpm);
        }
        bpm += 0.1;
    }
    // Confidence: how far the winner stands above the best tempo that isn't it, half or double it.
    let related = |b: f32| [1.0f32, 0.5, 2.0, 1.5, 2.0 / 3.0].iter().any(|r| ((b / (best.1 * r)) - 1.0).abs() < 0.03);
    let second = coarse.iter().filter(|(b, _)| !related(*b)).map(|(_, s)| *s).fold(0.0f32, f32::max);
    let conf = if best.0 > 0.0 { (1.0 - second.max(0.0) / best.0).clamp(0.0, 1.0) } else { 0.0 };

    // Fine search around the winner using more multiples (longer lags = finer resolution).
    let mut fine = (f32::MIN, best.1);
    let mut bpm = best.1 - 1.5;
    while bpm <= best.1 + 1.5 {
        let s = comb(bpm, 16).0;
        if s > fine.0 {
            fine = (s, bpm);
        }
        bpm += 0.01;
    }
    let chosen = fine.1;
    let here = comb(chosen, 16).0;
    let alt = [chosen / 2.0, chosen * 2.0]
        .into_iter()
        .filter(|b| (55.0..=220.0).contains(b))
        .map(|b| (b, comb(b, 16).0))
        .filter(|(_, s)| here > 0.0 && *s >= 0.8 * here)
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(b, _)| b);
    (chosen, conf, alt)
}

const MAJOR: [f32; 12] = [6.35, 2.23, 3.48, 2.33, 4.38, 4.09, 2.52, 5.19, 2.39, 3.66, 2.29, 2.88];
const MINOR: [f32; 12] = [6.33, 2.68, 3.52, 5.38, 2.60, 3.53, 2.54, 4.75, 3.98, 2.69, 3.34, 3.17];
const MAJOR_NAMES: [&str; 12] = ["C", "Db", "D", "Eb", "E", "F", "F#", "G", "Ab", "A", "Bb", "B"];
const MINOR_NAMES: [&str; 12] = ["Cm", "C#m", "Dm", "Ebm", "Em", "Fm", "F#m", "Gm", "G#m", "Am", "Bbm", "Bm"];

fn pearson(a: &[f32; 12], b: &[f32; 12]) -> f32 {
    let (ma, mb) = (a.iter().sum::<f32>() / 12.0, b.iter().sum::<f32>() / 12.0);
    let (mut num, mut da, mut db) = (0.0, 0.0, 0.0);
    for i in 0..12 {
        let (x, y) = (a[i] - ma, b[i] - mb);
        num += x * y;
        da += x * x;
        db += y * y;
    }
    num / (da * db).sqrt().max(1e-12)
}

/// Returns (tonic pitch class, is minor, confidence 0..1, close runner-up).
fn detect_key(x: &[f32], sr: f32) -> (u8, bool, f32, Option<(u8, bool)>) {
    const WIN: usize = 8192;
    let win = if x.len() >= WIN { WIN } else { x.len().next_power_of_two() / 2 };
    let bin_hz = sr / win as f32;

    // Per-bin pitch class and weight (how close the bin is to an equal-tempered pitch, A4 = 440).
    let map: Vec<Option<(usize, f32)>> = (0..win / 2)
        .map(|k| {
            let f = k as f32 * bin_hz;
            if !(55.0..=2000.0).contains(&f) {
                return None;
            }
            let midi = 69.0 + 12.0 * (f / 440.0).log2();
            let dev = midi - midi.round();
            let pc = (midi.round() as i32).rem_euclid(12) as usize;
            Some((pc, (-0.5 * (dev / 0.2).powi(2)).exp()))
        })
        .collect();

    let mut chroma = [0.0f32; 12];
    stft(x, win, win / 2, |mag| {
        let mut frame = [0.0f32; 12];
        for (m, entry) in mag.iter().zip(&map) {
            if let Some((pc, w)) = entry {
                frame[*pc] += m * w;
            }
        }
        for i in 0..12 {
            chroma[i] += frame[i];
        }
    });

    let mut scores: Vec<(f32, usize, bool)> = Vec::with_capacity(24);
    for tonic in 0..12 {
        for (profile, minor) in [(&MAJOR, false), (&MINOR, true)] {
            let mut rotated = [0.0f32; 12];
            for i in 0..12 {
                rotated[(i + tonic) % 12] = profile[i];
            }
            scores.push((pearson(&chroma, &rotated), tonic, minor));
        }
    }
    scores.sort_by(|a, b| b.0.total_cmp(&a.0));
    let (best, second) = (scores[0], scores[1]);
    let gap = best.0 - second.0;
    let conf = (gap / 0.12).clamp(0.0, 1.0);
    let alt = (gap < 0.04).then_some((second.1 as u8, second.2));
    (best.1 as u8, best.2, conf, alt)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decomposed_vietnamese_is_recomposed() {
        let nfd = "ca\u{302}y ma\u{300}u \u{111}en"; // "cây màu đen" as macOS may store it
        assert_eq!(clean_text(nfd), "cây màu đen");
    }

    #[test]
    fn legacy_cjk_tags_are_repaired() {
        let (sjis, _, _) = encoding_rs::SHIFT_JIS.encode("初めまして");
        let as_latin1: String = sjis.iter().map(|&b| b as char).collect();
        assert_eq!(fix_mojibake(&as_latin1), "初めまして");
        let (gbk, _, _) = encoding_rs::GBK.encode("你好世界音乐");
        let as_latin1: String = gbk.iter().map(|&b| b as char).collect();
        assert_eq!(fix_mojibake(&as_latin1), "你好世界音乐");
        let utf8_twice: String = "Mỹ Tâm".as_bytes().iter().map(|&b| b as char).collect();
        assert_eq!(fix_mojibake(&utf8_twice), "Mỹ Tâm");
    }

    #[test]
    fn real_latin_text_is_untouched() {
        for s in ["Café del Mar", "Où est la fête", "Canción de amor", "Björk"] {
            assert_eq!(fix_mojibake(s), s);
        }
    }

    #[test]
    fn years_are_found_in_dates() {
        assert_eq!(year_in("2019-04-05"), Some(2019));
        assert_eq!(year_in("05/04/2019"), Some(2019));
        assert_eq!(year_in("12345"), None);
        assert_eq!(year_in("1850"), None);
    }

    #[test]
    fn popm_maps_to_stars() {
        assert_eq!(popm_stars(0), None);
        assert_eq!(popm_stars(1), Some(1));
        assert_eq!(popm_stars(64), Some(2));
        assert_eq!(popm_stars(128), Some(3));
        assert_eq!(popm_stars(196), Some(4));
        assert_eq!(popm_stars(255), Some(5));
    }

    #[test]
    fn genre_strings_split_into_tags() {
        let mut t = Vec::new();
        push_tags(&mut t, "House; Deep House / Chill");
        push_tags(&mut t, "house");
        assert_eq!(t, vec!["House", "Deep House", "Chill"]);
    }

    #[test]
    fn artist_title_split_handles_other_dashes() {
        assert_eq!(split_artist_title("米津玄師 － Lemon"), Some(("米津玄師", "Lemon")));
        assert_eq!(split_artist_title("Sơn Tùng M-TP – Lạc Trôi"), Some(("Sơn Tùng M-TP", "Lạc Trôi")));
        assert_eq!(split_artist_title("No separator"), None);
    }
}
