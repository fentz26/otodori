//! Optional MusicBrainz lookup: finds a track's canonical metadata (title, artists, album, year,
//! track and disc numbers, genre) and its front cover from the Cover Art Archive.
//!
//! Nothing else in the app depends on this module. Every call blocks, so run it off the UI
//! thread. All requests to musicbrainz.org pass through one process-wide gate that keeps to
//! MusicBrainz's limit of one request per second (across every [`Client`]) and backs off when the
//! server answers 503 or 429.
//!
//! Matching works in up to three passes, stopping as soon as a convincing match turns up:
//!
//! 1. an exact phrase search on title and artist, with the album and a ±6 s length window as
//!    optional boosts;
//! 2. a looser word search on title and artist;
//! 3. the artist's MusicBrainz id (found through its aliases) plus the length window or album,
//!    for titles MusicBrainz files in another script (for example "Sakura Nagashi", filed
//!    as "桜流し").
//!
//! Each recording keeps its best-fitting release (album title agreement first, then official
//! studio albums before EPs, singles, soundtracks, live albums and compilations). Results are
//! re-ranked by our own title, artist, album and length agreement on top of MusicBrainz's score,
//! and variants the query did not ask for (instrumental, nightcore, live, 360 Reality Audio
//! mixes...) are pushed down.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Deserializer};
use unicode_normalization::char::is_combining_mark;
use unicode_normalization::UnicodeNormalization;

const API: &str = "https://musicbrainz.org/ws/2";
const COVERS: &str = "https://coverartarchive.org";
/// MusicBrainz allows one request per second per client; a little slack avoids edge 503s.
const MIN_INTERVAL: Duration = Duration::from_millis(1050);
/// Tries per request when MusicBrainz is busy (503) or rate-limiting (429).
const MAX_ATTEMPTS: u32 = 5;
/// Longest back-off we honour from a Retry-After header.
const MAX_BACKOFF: Duration = Duration::from_secs(20);
/// Recordings asked for per search.
const SEARCH_LIMIT: &str = "25";
/// Candidates returned by [`Client::search`].
const MAX_RESULTS: usize = 10;
/// Length window (seconds) used as a search boost and for the artist-id pass.
const LENGTH_WINDOW: f64 = 6.0;
/// Cover images larger than this are refused.
const MAX_COVER_BYTES: u64 = 16 << 20;

/// One possible match for a track.
#[derive(Clone, Debug)]
pub struct Candidate {
    /// MusicBrainz recording id.
    pub recording_id: String,
    /// The release (album) this candidate was matched on, if the recording has any.
    pub release_id: Option<String>,
    /// The release group of that release; covers fall back to it (see [`Client::cover_for`]).
    pub release_group_id: Option<String>,
    pub title: String,
    /// Credited artists joined with MusicBrainz's join phrases ("A feat. B").
    pub artist: String,
    pub album: String,
    pub album_artist: String,
    /// From the release date, or the recording's first release when the release has none.
    pub year: Option<u16>,
    pub track: Option<u32>,
    /// Tracks on this track's disc.
    pub track_total: Option<u32>,
    pub disc: Option<u32>,
    /// Most-voted MusicBrainz genre of the release group (or artist), in title case.
    /// Only looked up for the best candidate and those sharing its release group or artist.
    pub genre: Option<String>,
    /// Seconds.
    pub length: Option<f64>,
    /// 0..=100 from MusicBrainz plus our own length/title agreement.
    pub score: u8,
}

/// A MusicBrainz client. Cheap to keep around; holds no connection state that matters.
pub struct Client {
    agent: ureq::Agent,
    user_agent: String,
    token: Option<String>,
    /// Set once MusicBrainz refuses the token; later requests go out anonymously.
    token_rejected: AtomicBool,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("user_agent", &self.user_agent)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("token_rejected", &self.token_rejected.load(Ordering::Relaxed))
            .finish()
    }
}

impl Client {
    /// `token`: optional MusicBrainz OAuth bearer token (lookups work without one). If
    /// MusicBrainz rejects it, the client drops it and carries on anonymously.
    pub fn new(app_version: &str, token: Option<String>) -> Client {
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(20)))
            .http_status_as_error(false)
            .build()
            .into();
        Client {
            agent,
            user_agent: format!("Otodori/{app_version} ( https://github.com/fentz26/otodori )"),
            token: token.map(|t| t.trim().to_string()).filter(|t| !t.is_empty()),
            token_rejected: AtomicBool::new(false),
        }
    }

    /// Whether a token was given and MusicBrainz refused it (requests now go anonymously).
    pub fn token_rejected(&self) -> bool {
        self.token_rejected.load(Ordering::Relaxed)
    }

    /// Blocking. Best matches first. Respects MusicBrainz's 1 request/second rule across calls
    /// (and backs off on 503). Takes one to four requests, plus up to two for the genre.
    ///
    /// `title`, `artist` and `album` may carry file-name noise ("01 ", "-ADM",
    /// "(Dolby Atmos)", "(feat. ...)"); it is stripped before searching. `artist` and `album`
    /// may be empty. `duration` is the file's length in seconds.
    pub fn search(&self, title: &str, artist: &str, album: &str, duration: Option<f64>) -> Result<Vec<Candidate>, String> {
        let q = Query::new(title, artist, album, duration);
        if q.title.is_empty() {
            return Err("a title is needed to search MusicBrainz".into());
        }

        let mut seen: Vec<Recording> = Vec::new();
        let mut merge = |new: Vec<Recording>| {
            for r in new {
                if !seen.iter().any(|s| s.id == r.id) {
                    seen.push(r);
                }
            }
            rank(&q, &seen)
        };

        let mut ranked = merge(self.recordings(&q.strict_query())?);
        if !convincing(&q, &ranked) {
            if let Some(loose) = q.loose_query() {
                ranked = merge(self.recordings(&loose)?);
            }
        }
        if !convincing(&q, &ranked) && !q.artist.is_empty() && (q.duration.is_some() || !q.album.is_empty()) {
            if let Some(artist_id) = self.find_artist(&q.artist)? {
                if let Some(by_id) = q.artist_id_query(&artist_id) {
                    ranked = merge(self.recordings(&by_id)?);
                }
            }
        }

        ranked.truncate(MAX_RESULTS);
        self.fill_genres(&mut ranked);
        Ok(ranked.into_iter().map(|r| r.candidate).collect())
    }

    /// Front cover from the Cover Art Archive (500 px), if any.
    pub fn cover(&self, release_id: &str) -> Result<Option<Vec<u8>>, String> {
        self.cover_at("release", release_id)
    }

    /// Front cover for a candidate: its release's, else its release group's (500 px).
    pub fn cover_for(&self, candidate: &Candidate) -> Result<Option<Vec<u8>>, String> {
        if let Some(id) = &candidate.release_id {
            if let Some(bytes) = self.cover(id)? {
                return Ok(Some(bytes));
            }
        }
        match &candidate.release_group_id {
            Some(id) => self.cover_at("release-group", id),
            None => Ok(None),
        }
    }

    fn cover_at(&self, kind: &str, id: &str) -> Result<Option<Vec<u8>>, String> {
        if !is_mbid(id) {
            return Err(format!("\"{id}\" is not a MusicBrainz id"));
        }
        let url = format!("{COVERS}/{kind}/{id}/front-500");
        match self.fetch(&url, &[], false)? {
            None => Ok(None),
            Some(mut resp) => resp
                .body_mut()
                .with_config()
                .limit(MAX_COVER_BYTES)
                .read_to_vec()
                .map(Some)
                .map_err(|e| format!("cover download failed: {e}")),
        }
    }

    fn recordings(&self, query: &str) -> Result<Vec<Recording>, String> {
        let reply: SearchReply = self.get_json("recording", &[("query", query), ("limit", SEARCH_LIMIT)])?;
        Ok(reply.recordings)
    }

    /// The MusicBrainz id of the artist whose name or alias matches `name`.
    fn find_artist(&self, name: &str) -> Result<Option<String>, String> {
        let query = format!("{} OR {}", phrase("artist", name), phrase("alias", name));
        let reply: ArtistSearch = self.get_json("artist", &[("query", &query), ("limit", "5")])?;
        let want = fold(name);
        Ok(reply
            .artists
            .into_iter()
            .filter(|a| a.score >= 80)
            .map(|a| {
                let best = std::iter::once(&a.name)
                    .chain(a.aliases.iter().map(|al| &al.name))
                    .map(|n| similarity(&fold(n), &want))
                    .fold(0.0, f32::max);
                (best, a.id)
            })
            .filter(|(sim, _)| *sim >= 0.85)
            .max_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, id)| id))
    }

    /// Looks up the genre of the best candidate and copies it to candidates that share its
    /// release group or artist. Failures are ignored: the genre is a nicety.
    fn fill_genres(&self, ranked: &mut [Ranked]) {
        let Some(top) = ranked.first() else { return };
        if top.candidate.score < 50 {
            return;
        }
        let (group, artist) = (top.candidate.release_group_id.clone(), top.artist_id.clone());
        let lookup = |kind: &str, id: &str| -> Option<String> {
            let reply: GenreReply = self.get_json(&format!("{kind}/{id}"), &[("inc", "genres")]).ok()?;
            reply.genres.into_iter().max_by_key(|g| g.count).map(|g| title_case(&g.name))
        };
        if let Some(genre) = group.as_deref().and_then(|g| lookup("release-group", g)) {
            for r in ranked.iter_mut().filter(|r| r.candidate.release_group_id == group) {
                r.candidate.genre.get_or_insert_with(|| genre.clone());
            }
        }
        if ranked[0].candidate.genre.is_none() {
            if let Some(genre) = artist.as_deref().and_then(|a| lookup("artist", a)) {
                for r in ranked.iter_mut().filter(|r| r.artist_id == artist) {
                    r.candidate.genre.get_or_insert_with(|| genre.clone());
                }
            }
        }
    }

    fn get_json<T: for<'de> Deserialize<'de>>(&self, path: &str, query: &[(&str, &str)]) -> Result<T, String> {
        let url = format!("{API}/{path}");
        let mut params = vec![("fmt", "json")];
        params.extend_from_slice(query);
        let mut resp = self.fetch(&url, &params, true)?.ok_or("MusicBrainz has no such entry")?;
        resp.body_mut().read_json::<T>().map_err(|e| format!("unexpected reply from MusicBrainz: {e}"))
    }

    /// GETs `url`; `Ok(None)` on 404. MusicBrainz requests (`musicbrainz`) wait their turn at
    /// the shared gate and carry the token; all requests retry with back-off on 503/429.
    fn fetch(&self, url: &str, query: &[(&str, &str)], musicbrainz: bool) -> Result<Option<ureq::http::Response<ureq::Body>>, String> {
        let service = if musicbrainz { "MusicBrainz" } else { "the Cover Art Archive" };
        let mut attempt = 0;
        loop {
            if musicbrainz {
                wait_turn();
            }
            let mut req = self.agent.get(url).header("User-Agent", self.user_agent.as_str());
            for (k, v) in query {
                req = req.query(*k, *v);
            }
            let bearer = self.token.as_deref().filter(|_| musicbrainz && !self.token_rejected());
            if let Some(token) = bearer {
                req = req.header("Authorization", format!("Bearer {token}").as_str());
            }
            let resp = req.call().map_err(|e| format!("could not reach {service}: {e}"))?;
            match resp.status().as_u16() {
                200..=299 => return Ok(Some(resp)),
                404 => return Ok(None),
                // A stale or wrong token: forget it and ask again anonymously.
                401 if bearer.is_some() => self.token_rejected.store(true, Ordering::Relaxed),
                503 | 429 if attempt + 1 < MAX_ATTEMPTS => {
                    let wait = retry_after(&resp).unwrap_or(Duration::from_secs(1 << attempt)).min(MAX_BACKOFF);
                    if musicbrainz {
                        hold_off(wait);
                    } else {
                        std::thread::sleep(wait);
                    }
                    attempt += 1;
                }
                503 | 429 => return Err(format!("{service} is busy; try again in a moment")),
                status => return Err(format!("{service} answered HTTP {status}")),
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Rate limiting

/// When the last MusicBrainz request went out (after a back-off: when the next may go, minus
/// [`MIN_INTERVAL`]). Shared by every client in the process.
static GATE: Mutex<Option<Instant>> = Mutex::new(None);

/// Blocks until this thread may send the next MusicBrainz request, then claims the slot.
fn wait_turn() {
    let mut last = GATE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(t) = *last {
        let next = t + MIN_INTERVAL;
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        }
    }
    *last = Some(Instant::now());
}

/// Pushes the next allowed request at least `wait` into the future, for every thread.
fn hold_off(wait: Duration) {
    let mut last = GATE.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    let earliest = (now + wait).checked_sub(MIN_INTERVAL).unwrap_or(now);
    *last = Some(last.map_or(earliest, |t| t.max(earliest)));
}

fn retry_after<B>(resp: &ureq::http::Response<B>) -> Option<Duration> {
    let secs: u64 = resp.headers().get("retry-after")?.to_str().ok()?.trim().parse().ok()?;
    Some(Duration::from_secs(secs.max(1)))
}

/// A MusicBrainz id: a lowercase-or-uppercase hex UUID. Guards the URLs we build.
fn is_mbid(id: &str) -> bool {
    id.len() == 36
        && id.char_indices().all(|(i, c)| if matches!(i, 8 | 13 | 18 | 23) { c == '-' } else { c.is_ascii_hexdigit() })
}

// ---------------------------------------------------------------------------------------------
// Queries

/// Backslash-escapes every character Lucene's query syntax treats specially.
pub fn escape_lucene(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        if "+-&|!(){}[]^\"~*?:\\/".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// `field:"value"`, escaped.
fn phrase(field: &str, value: &str) -> String {
    format!("{field}:\"{}\"", escape_lucene(value))
}

/// `field:(w1 w2 ...)`, escaped, with operator words lowercased so they stay plain words.
fn words(field: &str, value: &str) -> Option<String> {
    let ws: Vec<String> = value
        .split_whitespace()
        .map(|w| match w {
            "AND" | "OR" | "NOT" | "TO" => w.to_lowercase(),
            _ => escape_lucene(w),
        })
        .collect();
    (!ws.is_empty()).then(|| format!("{field}:({})", ws.join(" ")))
}

/// The search as given, cleaned, plus folded forms for comparison.
struct Query {
    title: String,
    artist: String,
    album: String,
    duration: Option<f64>,
    title_norm: String,
    artist_norm: String,
    album_norm: String,
    /// Folded raw title and album, space-padded, to tell which variants the user actually has.
    raw: String,
}

impl Query {
    fn new(title: &str, artist: &str, album: &str, duration: Option<f64>) -> Query {
        let raw = format!(" {} ", fold(&format!("{title} {album}")));
        let title = clean_title(title);
        let artist = artist.split_whitespace().collect::<Vec<_>>().join(" ");
        let album = clean_title(album);
        Query {
            title_norm: fold(&title),
            artist_norm: fold(&artist),
            album_norm: fold(&album),
            raw,
            duration: duration.filter(|d| d.is_finite() && *d > 0.0),
            title,
            artist,
            album,
        }
    }

    fn length_range(&self) -> Option<String> {
        self.duration.map(|d| {
            let ms = |s: f64| (s.max(0.0) * 1000.0).round() as u64;
            format!("dur:[{} TO {}]", ms(d - LENGTH_WINDOW), ms(d + LENGTH_WINDOW))
        })
    }

    /// Exact title (and artist) required; album and length only boost.
    fn strict_query(&self) -> String {
        let mut parts = vec![format!("+{}", phrase("recording", &self.title))];
        if !self.artist.is_empty() {
            parts.push(format!("+{}", phrase("artist", &self.artist)));
        }
        if !self.album.is_empty() {
            parts.push(phrase("release", &self.album));
        }
        parts.extend(self.length_range());
        parts.join(" ")
    }

    /// Any title word, any artist word.
    fn loose_query(&self) -> Option<String> {
        let mut parts = vec![format!("+{}", words("recording", &self.title)?)];
        if let Some(a) = words("artist", &self.artist) {
            parts.push(format!("+{a}"));
        }
        if !self.album.is_empty() {
            parts.push(phrase("release", &self.album));
        }
        parts.extend(self.length_range());
        Some(parts.join(" "))
    }

    /// The artist's recordings of about the right length (or on the right album).
    fn artist_id_query(&self, artist_id: &str) -> Option<String> {
        let id = format!("+arid:{}", escape_lucene(artist_id));
        let album = (!self.album.is_empty()).then(|| phrase("release", &self.album));
        match (self.length_range(), album) {
            (Some(len), Some(album)) => Some(format!("{id} +{len} {album}")),
            (Some(len), None) => Some(format!("{id} +{len}")),
            (None, Some(album)) => Some(format!("{id} +{album}")),
            (None, None) => None,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Title clean-up and comparison

const AUDIO_EXTENSIONS: [&str; 9] = [".mp3", ".flac", ".m4a", ".alac", ".wav", ".aif", ".aiff", ".ogg", ".opus"];

/// Bracketed or dash-separated asides that describe the file, not the song.
fn is_noise(aside: &str) -> bool {
    let a = aside.to_lowercase();
    let a = a.trim_matches(|c: char| c == '-' || c == '–' || c.is_whitespace());
    matches!(a, "explicit" | "clean" | "adm" | "atmos" | "hi-res" | "mono" | "stereo")
        || ["dolby atmos", "spatial audio", "360 reality audio", "remaster", "feat.", "feat ", "ft. ", "featuring "]
            .iter()
            .any(|n| a.contains(n))
        || a.starts_with("with ")
}

/// Strips file-name noise from a title: a leading track number ("01 ", "1-03. ", "3) "), an
/// audio extension, "-ADM", "(Dolby Atmos)", "[Explicit]", "(feat. ...)", " - 2011 Remaster",
/// "-2021 Remastered-" and the like. Keeps the original spelling and case; never returns an
/// empty string for a non-empty title.
pub fn clean_title(s: &str) -> String {
    let mut t = s.trim().to_string();

    let lower = t.to_lowercase();
    if let Some(ext) = AUDIO_EXTENSIONS.iter().find(|e| lower.ends_with(*e) && lower.len() == t.len()) {
        t.truncate(t.len() - ext.len());
    }

    // Leading track number. Bare numbers stay: "7 rings", "1979", "99 Problems".
    let digits = t.chars().take_while(|c| c.is_ascii_digit()).count();
    if (1..=3).contains(&digits) {
        let rest = &t[digits..];
        let after_disc = rest.strip_prefix('-').map(|r| r.trim_start_matches(|c: char| c.is_ascii_digit()));
        let stripped = match after_disc {
            Some(r) if r.len() + 1 < rest.len() && r.starts_with([' ', '.']) => Some(r.trim_start_matches(['.', ' '])),
            _ if rest.starts_with(['.', ')', '_']) => Some(rest[1..].trim_start()),
            _ if rest.starts_with(" - ") || rest.starts_with(" – ") => Some(rest.trim_start_matches([' ', '-', '–'])),
            _ if digits == 2 && t.starts_with('0') && rest.starts_with(' ') => Some(rest.trim_start()),
            _ => None,
        };
        if let Some(r) = stripped.filter(|r| r.chars().any(char::is_alphanumeric)) {
            t = r.to_string();
        }
    }

    // Bracketed asides anywhere.
    let mut out = String::with_capacity(t.len());
    let mut rest = t.as_str();
    while let Some(open) = rest.find(['(', '[', '{', '（', '【']) {
        let opener = rest[open..].chars().next().unwrap_or('(');
        let closer = match opener {
            '(' => ')',
            '[' => ']',
            '{' => '}',
            '（' => '）',
            _ => '】',
        };
        let inner = open + opener.len_utf8();
        match rest[inner..].find(closer) {
            Some(len) if is_noise(&rest[inner..inner + len]) => {
                out.push_str(&rest[..open]);
                rest = &rest[inner + len + closer.len_utf8()..];
            }
            _ => {
                out.push_str(&rest[..inner]);
                rest = &rest[inner..];
            }
        }
    }
    out.push_str(rest);
    let mut t = out;

    // Trailing asides: "-ADM", " feat. X", "-2021 Remastered-", " - 2011 Remaster".
    loop {
        let trimmed = t.trim_end().to_string();
        let lower = trimmed.to_lowercase();
        let cut = if lower.len() != trimmed.len() {
            None // lowercasing changed byte offsets; leave such rare titles alone
        } else if lower.len() > 4 && lower.ends_with("adm") && lower[..lower.len() - 3].ends_with(['-', '_', ' ', '.']) {
            Some(trimmed.len() - 4)
        } else if let Some(i) = [" feat. ", " ft. ", " featuring "].iter().filter_map(|m| lower.find(m)).min() {
            Some(i)
        } else if lower.ends_with(['-', '–']) {
            // "Title -2021 Remastered-"
            let body = lower.trim_end_matches(['-', '–']);
            body.rfind(" -").or_else(|| body.rfind(" –")).filter(|&i| is_noise(&trimmed[i..]))
        } else {
            lower.rfind(" - ").or_else(|| lower.rfind(" – ")).filter(|&i| is_noise(&trimmed[i..]))
        };
        match cut.filter(|&i| i > 0 && trimmed.is_char_boundary(i)) {
            Some(i) => t = trimmed[..i].trim_end_matches([' ', '-', '–', '_']).to_string(),
            None => {
                t = trimmed;
                break;
            }
        }
    }
    let cleaned = t.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.is_empty() {
        s.trim().to_string()
    } else {
        cleaned
    }
}

/// Folds a string for comparison: compatibility forms, no accents, lowercase, "&" as "and",
/// punctuation as spaces.
fn fold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.nfkd().filter(|c| !is_combining_mark(*c)) {
        if c == '&' {
            out.push_str(" and ");
        } else if c.is_alphanumeric() {
            out.extend(c.to_lowercase());
        } else if matches!(c, '\'' | '’' | '.') {
            // "don't" ~ "dont", "Mr." ~ "Mr"
        } else {
            out.push(' ');
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// [`clean_title`] then folded (no accents, lowercase, no punctuation): the form titles are
/// compared in.
pub fn normalize(s: &str) -> String {
    fold(&clean_title(s))
}

/// Dice coefficient over character bigrams of two strings (spaces ignored): 1.0 for equal
/// strings, 0.0 for nothing in common. Pass [`normalize`]d strings.
pub fn similarity(a: &str, b: &str) -> f32 {
    let a: Vec<char> = a.chars().filter(|c| !c.is_whitespace()).collect();
    let b: Vec<char> = b.chars().filter(|c| !c.is_whitespace()).collect();
    if a == b {
        return if a.is_empty() { 0.0 } else { 1.0 };
    }
    if a.len() < 2 || b.len() < 2 {
        return 0.0;
    }
    let bigrams = |s: &[char]| {
        let mut v: Vec<(char, char)> = s.windows(2).map(|w| (w[0], w[1])).collect();
        v.sort_unstable();
        v
    };
    let (ab, bb) = (bigrams(&a), bigrams(&b));
    let (mut i, mut j, mut common) = (0, 0, 0);
    while i < ab.len() && j < bb.len() {
        match ab[i].cmp(&bb[j]) {
            std::cmp::Ordering::Equal => {
                common += 1;
                i += 1;
                j += 1;
            }
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
        }
    }
    2.0 * common as f32 / (ab.len() + bb.len()) as f32
}

/// Whether folded `needle` appears in folded `haystack` as whole words.
fn has_words(haystack: &str, needle: &str) -> bool {
    !needle.is_empty() && format!(" {} ", haystack.trim()).contains(&format!(" {needle} "))
}

/// "contemporary r&b" -> "Contemporary R&B", "j-pop" -> "J-Pop".
fn title_case(genre: &str) -> String {
    genre
        .split(' ')
        .map(|w| {
            if w.contains('&') {
                return w.to_uppercase();
            }
            let mut out = String::with_capacity(w.len());
            let mut start = true;
            for c in w.chars() {
                if start {
                    out.extend(c.to_uppercase());
                } else {
                    out.push(c);
                }
                start = c == '-' || c == '/';
            }
            out
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------------------------------------
// Ranking

/// Versions of a song people rarely mean unless they say so (folded forms).
const VARIANTS: [&str; 17] = [
    "instrumental", "karaoke", "a cappella", "acapella", "nightcore", "sped up", "slowed", "remix",
    "live", "acoustic", "demo", "cover", "reprise", "360 reality audio", "dolby atmos", "dj mix", "megamix",
];

/// Whether folded `text` names a variant the query did not mention. Dolby Atmos mixes count as
/// asked for when the file itself is an Atmos one ("-ADM", "(Dolby Atmos)").
fn unasked_variant(q: &Query, text: &str) -> bool {
    let atmos_file = has_words(&q.raw, "atmos") || has_words(&q.raw, "adm");
    VARIANTS
        .iter()
        .any(|v| has_words(text, v) && !has_words(&q.raw, v) && !(atmos_file && v.contains("atmos")))
}

/// How much a release looks like "the" album for a song, 0..=1.
fn release_quality(rel: &Release) -> f32 {
    let status = match rel.status.as_deref() {
        Some("Official") => 1.0,
        Some("Promotion") => 0.6,
        Some("Pseudo-Release") => 0.45,
        Some("Withdrawn" | "Cancelled") => 0.25,
        Some("Bootleg") => 0.1,
        _ => 0.5,
    };
    let group = &rel.release_group;
    let secondary = |t: &str| group.secondary_types.iter().any(|s| s == t);
    let kind = if secondary("Compilation") {
        0.35
    } else if secondary("DJ-mix") || secondary("Mixtape/Street") {
        0.25
    } else if secondary("Remix") {
        0.3
    } else if secondary("Live") {
        0.4
    } else if secondary("Soundtrack") {
        0.7
    } else {
        match group.primary_type.as_deref() {
            Some("Album") => 1.0,
            Some("EP") => 0.85,
            Some("Single") => 0.8,
            Some("Broadcast" | "Other") => 0.4,
            _ => 0.5,
        }
    };
    let disambiguation = rel.disambiguation.to_lowercase();
    let alt_mix = ["360 reality", "atmos", "spatial"].iter().any(|m| disambiguation.contains(m));
    status * kind * if alt_mix { 0.9 } else { 1.0 }
}

fn release_date(rel: &Release) -> &str {
    if !rel.date.is_empty() {
        return &rel.date;
    }
    rel.release_events.iter().map(|e| e.date.as_str()).filter(|d| !d.is_empty()).min().unwrap_or("")
}

fn year_of(date: &str) -> Option<u16> {
    date.get(..4)?.parse().ok().filter(|y| *y > 0)
}

/// 1 within 1.5 s, falling linearly to 0 at 20 s apart.
fn length_agreement(want: f64, have: f64) -> f32 {
    let d = (want - have).abs();
    (1.0 - (d - 1.5).max(0.0) / 18.5).clamp(0.0, 1.0) as f32
}

/// Joins an artist credit, swapping in an alias where the query spells an artist that way
/// (for example "Hikaru Utada" for "宇多田ヒカル").
fn credit_name(q: &Query, credit: &[Credit], aliases: &[(String, String)]) -> String {
    credit
        .iter()
        .map(|c| {
            let mut name = c.name.as_str();
            if !q.artist_norm.is_empty() && !has_words(&q.artist_norm, &fold(name)) {
                // The fullest alias the query spells out ("Hikaru Utada" over "Utada").
                if let Some((_, alias)) = aliases
                    .iter()
                    .filter(|(id, alias)| *id == c.artist.id && has_words(&q.artist_norm, &fold(alias)))
                    .max_by_key(|(_, alias)| fold(alias).len())
                {
                    name = alias;
                }
            }
            format!("{name}{}", c.joinphrase)
        })
        .collect()
}

struct Ranked {
    candidate: Candidate,
    /// Unrounded score, for sorting.
    fit: f32,
    title_sim: f32,
    artist_sim: f32,
    /// First credited artist.
    artist_id: Option<String>,
}

/// Whether the best result is clearly the song asked for.
fn convincing(q: &Query, ranked: &[Ranked]) -> bool {
    ranked.first().is_some_and(|r| r.title_sim >= 0.75 && (q.artist_norm.is_empty() || r.artist_sim >= 0.6))
}

/// Ranks recordings for a query, best first, one candidate per distinct title/artist/album/year.
fn rank(q: &Query, recordings: &[Recording]) -> Vec<Ranked> {
    let mut ranked: Vec<Ranked> = recordings.iter().map(|r| rank_one(q, r)).collect();
    ranked.sort_by(|a, b| b.fit.total_cmp(&a.fit));
    let mut keys: Vec<(String, String, String, Option<u16>)> = Vec::new();
    ranked.retain(|r| {
        let c = &r.candidate;
        let key = (fold(&c.title), fold(&c.artist), fold(&c.album), c.year);
        let fresh = !keys.contains(&key);
        if fresh {
            keys.push(key);
        }
        fresh
    });
    ranked
}

fn rank_one(q: &Query, rec: &Recording) -> Ranked {
    // Best release: album agreement first, then the kind of release, then the earliest date.
    let fit_release = |rel: &Release| {
        let quality = release_quality(rel);
        if q.album_norm.is_empty() {
            quality
        } else {
            // A tiny edge for the release spelled exactly as the file has it.
            let exact = if rel.title == q.album { 0.01 } else { 0.0 };
            0.65 * similarity(&normalize(&rel.title), &q.album_norm) + 0.35 * quality + exact
        }
    };
    let release = rec.releases.iter().max_by(|a, b| {
        fit_release(a).total_cmp(&fit_release(b)).then_with(|| {
            // Earlier dates win; undated releases lose.
            let (da, db) = (release_date(a), release_date(b));
            (!db.is_empty(), db).cmp(&(!da.is_empty(), da))
        })
    });
    let medium = release.and_then(|r| r.media.first());
    let track = medium.and_then(|m| m.track.first());

    // Title: the recording's, unless some release lists it in the query's spelling
    // (romanised pseudo-releases).
    let title_sim_of = |t: &str| similarity(&normalize(t), &q.title_norm);
    let mut title = rec.title.as_str();
    let mut title_sim = title_sim_of(title);
    for t in rec.releases.iter().flat_map(|r| &r.media).flat_map(|m| &m.track).map(|t| t.title.as_str()) {
        let sim = title_sim_of(t);
        if sim > title_sim + 0.05 {
            (title, title_sim) = (t, sim);
        }
    }

    // Artist: credit names and aliases against the query.
    let aliases: Vec<(String, String)> = rec
        .artist_credit
        .iter()
        .flat_map(|c| c.artist.aliases.iter().map(|a| (c.artist.id.clone(), a.name.clone())))
        .collect();
    let artist = credit_name(q, &rec.artist_credit, &aliases);
    let artist_sim = if q.artist_norm.is_empty() {
        0.0
    } else {
        let whole = similarity(&fold(&artist), &q.artist_norm);
        let part = rec
            .artist_credit
            .iter()
            .map(|c| &c.name)
            .chain(aliases.iter().map(|(_, a)| a))
            .map(|n| if has_words(&q.artist_norm, &fold(n)) { 0.9 } else { similarity(&fold(n), &q.artist_norm) })
            .fold(0.0, f32::max);
        whole.max(part)
    };

    let length = rec.length.or_else(|| track.and_then(|t| t.length)).map(|ms| ms as f64 / 1000.0);
    let quality = release.map_or(0.3, release_quality);
    let album_sim = release.map_or(0.0, |r| similarity(&normalize(&r.title), &q.album_norm));

    let mut parts: Vec<(f32, f32)> = vec![(0.30, title_sim), (0.15, rec.score.min(100) as f32 / 100.0), (0.10, quality)];
    if !q.artist_norm.is_empty() {
        parts.push((0.20, artist_sim));
    }
    if let Some(want) = q.duration {
        parts.push((0.15, length.map_or(0.3, |have| length_agreement(want, have))));
    }
    if !q.album_norm.is_empty() {
        parts.push((0.10, album_sim));
    }
    let total: f32 = parts.iter().map(|(w, _)| w).sum();
    let mut fit = parts.iter().map(|(w, v)| w * v).sum::<f32>() / total;
    if unasked_variant(q, &fold(title)) {
        fit -= 0.15;
    } else if unasked_variant(q, &fold(&rec.disambiguation)) {
        fit -= 0.06;
    }
    let fit = fit.clamp(0.0, 1.0);

    let date = release.map(release_date).filter(|d| !d.is_empty()).unwrap_or(&rec.first_release_date);
    let album_artist = match release {
        Some(r) if !r.artist_credit.is_empty() => credit_name(q, &r.artist_credit, &aliases),
        Some(_) => artist.clone(),
        None => String::new(),
    };
    let candidate = Candidate {
        recording_id: rec.id.clone(),
        release_id: release.map(|r| r.id.clone()),
        release_group_id: release.map(|r| r.release_group.id.clone()).filter(|id| !id.is_empty()),
        title: title.to_string(),
        artist,
        album: release.map_or(String::new(), |r| r.title.clone()),
        album_artist,
        year: year_of(date),
        track: track.and_then(|t| t.number.parse().ok()).or_else(|| medium.and_then(|m| m.track_offset).map(|o| o + 1)),
        track_total: medium.and_then(|m| m.track_count),
        disc: medium.and_then(|m| m.position),
        genre: None,
        length,
        score: (fit * 100.0).round() as u8,
    };
    Ranked { candidate, fit, title_sim, artist_sim, artist_id: rec.artist_credit.first().map(|c| c.artist.id.clone()) }
}

// ---------------------------------------------------------------------------------------------
// MusicBrainz JSON (only the fields we read; nulls read as defaults)

fn nullable<'de, D: Deserializer<'de>, T: Default + Deserialize<'de>>(d: D) -> Result<T, D::Error> {
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SearchReply {
    #[serde(deserialize_with = "nullable")]
    recordings: Vec<Recording>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "kebab-case")]
struct Recording {
    id: String,
    score: u32,
    #[serde(deserialize_with = "nullable")]
    title: String,
    length: Option<u64>,
    #[serde(deserialize_with = "nullable")]
    disambiguation: String,
    #[serde(deserialize_with = "nullable")]
    artist_credit: Vec<Credit>,
    #[serde(deserialize_with = "nullable")]
    first_release_date: String,
    #[serde(deserialize_with = "nullable")]
    releases: Vec<Release>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Credit {
    #[serde(deserialize_with = "nullable")]
    name: String,
    #[serde(deserialize_with = "nullable")]
    joinphrase: String,
    #[serde(deserialize_with = "nullable")]
    artist: CreditedArtist,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CreditedArtist {
    id: String,
    #[serde(deserialize_with = "nullable")]
    aliases: Vec<Alias>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Alias {
    #[serde(deserialize_with = "nullable")]
    name: String,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "kebab-case")]
struct Release {
    id: String,
    #[serde(deserialize_with = "nullable")]
    title: String,
    status: Option<String>,
    #[serde(deserialize_with = "nullable")]
    disambiguation: String,
    #[serde(deserialize_with = "nullable")]
    date: String,
    #[serde(deserialize_with = "nullable")]
    release_events: Vec<ReleaseEvent>,
    #[serde(deserialize_with = "nullable")]
    artist_credit: Vec<Credit>,
    #[serde(deserialize_with = "nullable")]
    release_group: ReleaseGroup,
    #[serde(deserialize_with = "nullable")]
    media: Vec<Medium>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ReleaseEvent {
    #[serde(deserialize_with = "nullable")]
    date: String,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "kebab-case")]
struct ReleaseGroup {
    #[serde(deserialize_with = "nullable")]
    id: String,
    primary_type: Option<String>,
    #[serde(deserialize_with = "nullable")]
    secondary_types: Vec<String>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "kebab-case")]
struct Medium {
    position: Option<u32>,
    #[serde(deserialize_with = "nullable")]
    track: Vec<Track>,
    track_count: Option<u32>,
    track_offset: Option<u32>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Track {
    #[serde(deserialize_with = "nullable")]
    number: String,
    #[serde(deserialize_with = "nullable")]
    title: String,
    length: Option<u64>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ArtistSearch {
    #[serde(deserialize_with = "nullable")]
    artists: Vec<ArtistHit>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ArtistHit {
    id: String,
    score: u32,
    #[serde(deserialize_with = "nullable")]
    name: String,
    #[serde(deserialize_with = "nullable")]
    aliases: Vec<Alias>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct GenreReply {
    #[serde(deserialize_with = "nullable")]
    genres: Vec<Genre>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Genre {
    #[serde(deserialize_with = "nullable")]
    name: String,
    count: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recording(json: serde_json::Value) -> Recording {
        serde_json::from_value(json).expect("fixture parses")
    }

    fn release(id: &str, title: &str, status: &str, primary: &str, secondary: &[&str], date: &str, track: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id, "title": title, "status": status, "date": date,
            "release-group": { "id": format!("rg-{id}"), "primary-type": primary, "secondary-types": secondary },
            "media": [{ "position": 1, "track-count": 23, "track-offset": 1,
                        "track": [{ "number": "2", "title": track, "length": 153946 }] }]
        })
    }

    #[test]
    fn escapes_lucene_specials() {
        assert_eq!(escape_lucene(r#"AC/DC: "Live" (1991)"#), r#"AC\/DC\: \"Live\" \(1991\)"#);
        assert_eq!(escape_lucene("a && b || !c"), r"a \&\& b \|\| \!c");
        assert_eq!(escape_lucene(r"x\y+z-1~2*?^[]{}"), r"x\\y\+z\-1\~2\*\?\^\[\]\{\}");
        assert_eq!(escape_lucene("桜流し"), "桜流し");
    }

    #[test]
    fn builds_queries() {
        let q = Query::new("01 Kill Bill-ADM", "SZA", "SOS (Dolby Atmos)", Some(153.9));
        assert_eq!(q.strict_query(), r#"+recording:"Kill Bill" +artist:"SZA" release:"SOS" dur:[147900 TO 159900]"#);
        assert_eq!(q.loose_query().unwrap(), r#"+recording:(Kill Bill) +artist:(SZA) release:"SOS" dur:[147900 TO 159900]"#);
        assert_eq!(
            q.artist_id_query("272989c8-5535-492d-a25c-9f58803e027f").unwrap(),
            r#"+arid:272989c8\-5535\-492d\-a25c\-9f58803e027f +dur:[147900 TO 159900] release:"SOS""#
        );
        let q = Query::new("Love AND Hate", "", "", None);
        assert_eq!(q.strict_query(), r#"+recording:"Love AND Hate""#);
        assert_eq!(q.loose_query().unwrap(), "+recording:(Love and Hate)");
        assert_eq!(q.artist_id_query("x"), None);
    }

    #[test]
    fn cleans_titles() {
        for (raw, clean) in [
            ("01 Kill Bill", "Kill Bill"),
            ("01. Kill Bill.flac", "Kill Bill"),
            ("1-03 Kill Bill", "Kill Bill"),
            ("3) Kill Bill", "Kill Bill"),
            ("12 - Kill Bill", "Kill Bill"),
            ("Kill Bill-ADM", "Kill Bill"),
            ("Kill Bill_ADM", "Kill Bill"),
            ("Kill Bill (Dolby Atmos)", "Kill Bill"),
            ("Kill Bill [Explicit] (Spatial Audio)", "Kill Bill"),
            ("Creepin' (feat. The Weeknd)", "Creepin'"),
            ("Creepin' feat. The Weeknd", "Creepin'"),
            ("Bohemian Rhapsody - Remastered 2011", "Bohemian Rhapsody"),
            ("Bohemian Rhapsody - 2011 Remaster", "Bohemian Rhapsody"),
            ("桜流し -2021 Remastered-", "桜流し"),
            ("SOS (Deluxe)", "SOS (Deluxe)"),
            ("Kill Bill (Instrumental)", "Kill Bill (Instrumental)"),
            ("Lose Yourself - From \"8 Mile\"", "Lose Yourself - From \"8 Mile\""),
            ("7 rings", "7 rings"),
            ("1979", "1979"),
            ("99 Problems", "99 Problems"),
            ("22", "22"),
            ("(Dolby Atmos)", "(Dolby Atmos)"),
            ("  Lovesong  ", "Lovesong"),
        ] {
            assert_eq!(clean_title(raw), clean, "clean_title({raw:?})");
        }
    }

    #[test]
    fn normalises_for_comparison() {
        assert_eq!(normalize("Fantôme"), "fantome");
        assert_eq!(normalize("ＦＡＶＥＬＡ"), "favela");
        assert_eq!(normalize("Don’t Stop Me Now (Remastered)"), "dont stop me now");
        assert_eq!(normalize("Simon & Garfunkel"), "simon and garfunkel");
        assert_eq!(normalize("02 LOST IN HEAVEN - Dolby Atmos"), "lost in heaven");
    }

    #[test]
    fn similarity_is_sane() {
        assert_eq!(similarity("kill bill", "kill bill"), 1.0);
        assert_eq!(similarity("killbill", "kill bill"), 1.0);
        assert!(similarity("kill bill", "kill bill instrumental") > 0.5);
        assert!(similarity("kill bill", "lovesong") < 0.2);
        assert_eq!(similarity("", ""), 0.0);
        assert!(similarity("桜流し", "桜流し") == 1.0);
    }

    #[test]
    fn genre_title_case() {
        assert_eq!(title_case("contemporary r&b"), "Contemporary R&B");
        assert_eq!(title_case("j-pop"), "J-Pop");
        assert_eq!(title_case("hip hop"), "Hip Hop");
    }

    #[test]
    fn mbid_guard() {
        assert!(is_mbid("a38f8a03-faf9-4f09-849e-e6596c16ae5c"));
        assert!(!is_mbid("a38f8a03-faf9-4f09-849e-e6596c16ae5c/../x"));
        assert!(!is_mbid("../../release/x"));
    }

    #[test]
    fn prefers_official_album_over_compilation() {
        let rec = recording(serde_json::json!({
            "id": "r1", "score": 90, "title": "Kill Bill", "length": 153946,
            "artist-credit": [{ "name": "SZA", "artist": { "id": "a1" } }],
            "releases": [
                release("comp", "Summer Smash Hits 2024", "Official", "Album", &["Compilation"], "2024-06-01", "Kill Bill"),
                release("boot", "SOS", "Bootleg", "Album", &[], "2022-01-01", "Kill Bill"),
                release("sos", "SOS", "Official", "Album", &[], "2022-12-09", "Kill Bill"),
                release("sos2", "SOS", "Official", "Album", &[], "2023-03-01", "Kill Bill"),
            ]
        }));
        for album in ["SOS", ""] {
            let q = Query::new("Kill Bill", "SZA", album, Some(153.9));
            let c = &rank(&q, std::slice::from_ref(&rec))[0].candidate;
            assert_eq!(c.release_id.as_deref(), Some("sos"), "album {album:?}");
            assert_eq!((c.album.as_str(), c.year, c.track, c.track_total, c.disc), ("SOS", Some(2022), Some(2), Some(23), Some(1)));
            assert!(c.score > 90, "score {}", c.score);
        }
    }

    #[test]
    fn ranks_by_length_and_pushes_variants_down() {
        let mk = |id: &str, title: &str, length: u64, disamb: &str, score: u32| {
            recording(serde_json::json!({
                "id": id, "score": score, "title": title, "length": length, "disambiguation": disamb,
                "artist-credit": [{ "name": "SZA", "artist": { "id": "a1" } }],
                "releases": [release(id, "SOS", "Official", "Album", &[], "2022-12-09", title)]
            }))
        };
        let recs = [
            mk("nightcore", "kill bill [nightcore]", 134_000, "", 100),
            mk("instrumental", "Kill Bill (instrumental)", 154_000, "", 100),
            mk("live", "Kill Bill", 169_628, "live, 2023-10-06", 100),
            mk("sped", "Kill Bill", 120_000, "", 100),
            mk("album", "Kill Bill", 154_000, "", 77),
            mk("reality", "Kill Bill", 154_000, "360 Reality Audio mix", 100),
        ];
        let q = Query::new("Kill Bill", "SZA", "SOS", Some(153.9));
        let ids: Vec<String> = rank(&q, &recs).into_iter().map(|r| r.candidate.recording_id).collect();
        assert_eq!(ids[0], "album", "{ids:?}");
        assert_eq!(ids.last().map(String::as_str), Some("nightcore"), "{ids:?}");
        // The plain album recording and the 360 mix share title/artist/album/year: one survives.
        assert!(!ids.contains(&"reality".to_string()), "{ids:?}");

        // An Atmos file asks for the Atmos mix: no penalty for it.
        let atmos = [mk("plain", "Kill Bill", 154_000, "", 100), mk("atmos", "Kill Bill", 154_000, "Dolby Atmos mix", 100)];
        let q = Query::new("Kill Bill (Dolby Atmos)", "SZA", "SOS", Some(153.9));
        let r = rank(&q, &atmos);
        assert!((r[0].fit - rank(&q, &atmos[1..])[0].fit).abs() < 1e-6);
    }

    #[test]
    fn uses_query_spelling_from_aliases_and_pseudo_releases() {
        let rec = recording(serde_json::json!({
            "id": "r1", "score": 100, "title": "桜流し", "length": 280760, "first-release-date": "2012-11-17",
            "artist-credit": [{ "name": "宇多田ヒカル", "joinphrase": "",
                "artist": { "id": "a1", "aliases": [{ "name": "Utada" }, { "name": "Hikaru Utada" }] } }],
            "releases": [
                { "id": "fan", "title": "Fantôme", "status": "Official",
                  "artist-credit": [{ "name": "宇多田ヒカル", "artist": { "id": "a1" } }],
                  "release-group": { "id": "rg1", "primary-type": "Album" },
                  "media": [{ "position": 1, "track-count": 11, "track-offset": 10,
                              "track": [{ "number": "11", "title": "桜流し", "length": 280760 }] }] },
                { "id": "eva", "title": "Evangelion: 3.0 You Can (Not) Redo. Original Sound Track", "status": "Pseudo-Release",
                  "release-group": { "id": "rg2", "primary-type": "Album", "secondary-types": ["Soundtrack"] },
                  "media": [{ "position": 1, "track": [{ "number": "33", "title": "Sakura Nagashi" }] }] }
            ]
        }));
        let q = Query::new("Sakura Nagashi", "Hikaru Utada", "Fantôme", Some(281.0));
        let r = &rank(&q, std::slice::from_ref(&rec))[0];
        let c = &r.candidate;
        assert_eq!((c.title.as_str(), c.artist.as_str(), c.album.as_str()), ("Sakura Nagashi", "Hikaru Utada", "Fantôme"));
        assert_eq!((c.album_artist.as_str(), c.track, c.year), ("Hikaru Utada", Some(11), Some(2012)));
        assert!(convincing(&q, std::slice::from_ref(r)));
    }

    #[test]
    fn tolerates_nulls_and_missing_fields() {
        let reply: SearchReply = serde_json::from_str(
            r#"{"recordings":[{"id":"x","score":50,"title":"T","length":null,"disambiguation":null,
                "artist-credit":null,"releases":[{"id":"y","title":"A","status":null,"date":null,"media":null,
                "release-group":null}]}]}"#,
        )
        .unwrap();
        let q = Query::new("T", "", "", None);
        let c = &rank(&q, &reply.recordings)[0].candidate;
        assert_eq!((c.year, c.track, c.length, c.release_group_id.as_deref()), (None, None, None, None));
    }

    #[test]
    fn debug_never_shows_the_token() {
        let c = Client::new("26.1.0", Some("secret-token-value".into()));
        let shown = format!("{c:?}");
        assert!(!shown.contains("secret-token-value") && shown.contains("<redacted>"), "{shown}");
        assert!(shown.contains("Otodori/26.1.0 ( https://github.com/fentz26/otodori )"));
    }

    /// Talks to MusicBrainz and the Cover Art Archive. Optional token via OTODORI_MB_TOKEN.
    /// cargo test -- --ignored --nocapture live_search
    #[test]
    #[ignore]
    fn live_search() {
        let client = Client::new("26.1.0", std::env::var("OTODORI_MB_TOKEN").ok());
        let mut first = None;
        for (title, artist, album, len) in [
            ("Sakura Nagashi", "Hikaru Utada", "Fantôme", 281.0),
            ("Kill Bill", "SZA", "SOS", 153.9),
            ("FAVELA", "Chase Atlantic", "LOST IN HEAVEN", 224.0),
            ("Lovesong", "Adele", "21", 316.0),
        ] {
            let started = Instant::now();
            let found = client.search(title, artist, album, Some(len)).expect("search works");
            println!("\n{title} / {artist} / {album} ({len} s): {} candidates in {:.1} s", found.len(), started.elapsed().as_secs_f32());
            for c in found.iter().take(3) {
                println!(
                    "  {:>3}  {} | {} | {} ({}) | {:?} | track {:?}/{:?} disc {:?} | {:?} | {:.1?} s | rec {} rel {:?}",
                    c.score, c.title, c.artist, c.album, c.album_artist, c.year, c.track, c.track_total, c.disc,
                    c.genre, c.length, c.recording_id, c.release_id
                );
            }
            assert!(!found.is_empty(), "nothing found for {title}");
            first.get_or_insert_with(|| found[0].clone());
        }
        println!("\ntoken rejected by MusicBrainz: {}", client.token_rejected());
        let top = first.unwrap();
        let cover = client.cover_for(&top).expect("cover request works");
        match cover {
            Some(bytes) => {
                let kind = if bytes.starts_with(&[0xFF, 0xD8]) { "JPEG" } else if bytes.starts_with(b"\x89PNG") { "PNG" } else { "unknown" };
                println!("cover for {}: {} bytes, {kind}", top.album, bytes.len());
                assert_ne!(kind, "unknown");
            }
            None => println!("cover for {}: none on the Cover Art Archive", top.album),
        }
    }
}
