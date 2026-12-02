//! The full-window "Now Playing" view that takes over the window when lyrics are opened, and its
//! idle "chill" mode.
//!
//! The layout follows Apple Music's full-screen player: the cover with a soft shadow, title and
//! artist/album links, a slim progress bar with the quality badge between the times, the transport
//! row and a volume bar on the left; synced lyrics (see [crate::lyrics]) on the right. Behind it
//! all flows an ambient background in the spirit of AMLL's mesh-gradient renderer: a coarse grid of
//! the cover's colours, sampled through a slowly drifting domain warp and drawn as a fine
//! vertex-coloured mesh, toned down and vignetted so white text always reads. A new palette
//! cross-fades in over the old one.
//!
//! After a while without input during playback the view slips into chill mode: the controls and
//! cover fade out and the lyrics grow and float centred over the background (or, without lyrics,
//! the cover drifts slowly with the title under it). Any input brings the controls back.

use std::f32::consts::PI;
use std::sync::Arc;

use eframe::egui::{
    self, emath::TSTransform, epaint, text::LayoutJob, Color32, CursorIcon, FontId, Galley, Id, Pos2, Rect, Response,
    Sense, Stroke, Vec2,
};

use crate::{lyrics, theme};

/// What is playing, as the view needs it. Borrowed for one frame.
pub struct Track<'a> {
    pub title: &'a str,
    pub artist: &'a str,
    pub album: &'a str,
    /// The cover art; a quiet placeholder is drawn without one.
    pub cover: Option<&'a egui::TextureHandle>,
    /// e.g. "Hi-Res Lossless", "Lossless", "Dolby Atmos"; empty = no badge.
    pub badge: &'a str,
    /// Every file of this song, best first; with more than one the badge opens a menu to switch.
    pub versions: &'a [Version],
    /// Which of [Track::versions] is playing.
    pub current: usize,
    /// Playback position in seconds.
    pub position: f64,
    /// Track length in seconds (0 when unknown).
    pub duration: f64,
    pub playing: bool,
    pub shuffle: bool,
    pub repeat: bool,
    /// 0..=1.
    pub volume: f32,
    /// Lyrics for the track; without them the controls column is centred.
    pub lyrics: Option<&'a lyrics::Lyrics>,
}

/// One file of the playing song, as the version menu lists it.
#[derive(Clone, Debug)]
pub struct Version {
    /// "Dolby Atmos", "Hi-Res Lossless", "Lossless", or the codec for lossy files.
    pub label: String,
    /// Codec, bit depth, sample rate (or bitrate), channels.
    pub detail: String,
    pub path: std::path::PathBuf,
}

/// The version menu's rows: a check on the playing one, the name, and its format on the right.
/// Returns the clicked row.
pub fn version_menu(ui: &mut egui::Ui, versions: &[Version], current: usize, text: Color32, muted: Color32, hover: Color32) -> Option<usize> {
    let mut picked = None;
    let label_font = theme::medium(12.5);
    let detail_font = FontId::proportional(11.5);
    // As wide as the widest row needs, so details line up on the right.
    let need = versions
        .iter()
        .map(|v| {
            let l = ui.painter().layout_no_wrap(v.label.clone(), label_font.clone(), text).size().x;
            let d = ui.painter().layout_no_wrap(v.detail.clone(), detail_font.clone(), muted).size().x;
            28.0 + l + 24.0 + d + 10.0
        })
        .fold(200.0f32, f32::max);
    for (i, v) in versions.iter().enumerate() {
        let (r, resp) = ui.allocate_exact_size(Vec2::new(need, 30.0), Sense::click());
        if resp.hovered() {
            ui.painter().rect_filled(r, 6.0, hover);
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        let p = ui.painter();
        let cy = r.center().y;
        if i == current {
            let s = Stroke::new(1.5, text);
            let o = Pos2::new(r.left() + 13.0, cy);
            p.line_segment([o + Vec2::new(-4.0, 0.0), o + Vec2::new(-1.2, 3.0)], s);
            p.line_segment([o + Vec2::new(-1.2, 3.0), o + Vec2::new(4.5, -3.5)], s);
        }
        p.text(Pos2::new(r.left() + 28.0, cy), egui::Align2::LEFT_CENTER, &v.label, label_font.clone(), text);
        p.text(Pos2::new(r.right() - 10.0, cy), egui::Align2::RIGHT_CENTER, &v.detail, detail_font.clone(), muted);
        if resp.clicked() {
            picked = Some(i);
        }
    }
    picked
}

/// Something the user asked for; the caller applies it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    /// The close chevron, the grab handle or Esc.
    Close,
    PlayPause,
    Prev,
    Next,
    Shuffle,
    Repeat,
    /// Seek to this many seconds (progress bar release, or a lyric line click).
    Seek(f64),
    /// New volume, 0..=1, sent continuously while the volume bar is dragged or scrolled.
    Volume(f32),
    GoToArtist,
    GoToAlbum,
    GoToTrack,
    /// Switch to this entry of [Track::versions], keeping the position.
    Version(usize),
}

/// How the view looks and behaves.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// Ambient colours from the cover (true) or the app's own theme colours (false).
    ///
    /// With the ambient background on, text is drawn light (the background is kept dark enough
    /// for it); with it off, [Options::text] and [Options::muted] are used over
    /// [Options::background].
    pub ambient: bool,
    /// Seconds without input before chill mode; 0 = never.
    pub chill_after: f32,
    pub text: Color32,
    pub muted: Color32,
    pub background: Color32,
}

impl Default for Options {
    fn default() -> Self {
        let p = theme::pal(true);
        Options { ambient: true, chill_after: 20.0, text: p.text, muted: p.muted, background: p.doc }
    }
}

/// Animation and idle state; keep one in the app.
#[derive(Default)]
pub struct State {
    palette: Vec<Color32>,
    /// Bumped whenever the palette changes.
    palette_gen: u32,
    /// Ambient layers, oldest first; the newest one fades in over the rest.
    layers: Vec<Layer>,
    /// What the newest layer was built from: palette generation, ambient on, base colour.
    built: Option<(u32, bool, Color32)>,
    last_time: Option<f64>,
    last_input: f64,
    reset_idle: bool,
    /// Chill wanted (auto or forced).
    chill_on: bool,
    /// Chill transition, 0 = controls, 1 = chill (linear; eased when used).
    chill_t: f32,
    /// Position under the pointer while the progress bar is held.
    seek: Option<f64>,
    /// Volume while the volume bar is held.
    volume: Option<f32>,
    /// Show "-remaining" instead of the total on the right of the progress bar.
    remaining: bool,
}

impl State {
    /// Sets the ambient colours (usually [palette] of the new cover); the background cross-fades to
    /// them. Setting the same colours again does nothing.
    pub fn set_palette(&mut self, colors: Vec<Color32>) {
        if colors != self.palette {
            self.palette = colors;
            self.palette_gen = self.palette_gen.wrapping_add(1);
        }
    }

    /// Enter/leave chill mode now. Leaving also restarts the idle timer.
    pub fn set_chill(&mut self, on: bool) {
        self.chill_on = on;
        if !on {
            self.reset_idle = true;
        }
    }

    /// Whether chill mode is on (or fading in).
    pub fn chill(&self) -> bool {
        self.chill_on
    }
}

/// Seconds for chill mode to fade in, and to fade back out.
const CHILL_IN: f32 = 1.2;
const CHILL_OUT: f32 = 0.45;
/// Seconds for a new palette to cross-fade in.
const PALETTE_FADE: f32 = 1.6;
/// Control points per side of the ambient colour grid.
const GRID: usize = 4;
/// Space kept free at the top left for the macOS window buttons.
const TRAFFIC_LIGHTS: Vec2 = Vec2::new(78.0, 30.0);

// Vertical rhythm of the column under the cover, in points.
/// Title and artist/album lines.
const INFO_H: f32 = 50.0;
const INFO_GAP: f32 = 20.0;
/// Progress bar, times, transport row and volume bar.
const CTRL_H: f32 = 146.0;
const BAR_Y: f32 = 6.0;
const TIMES_Y: f32 = 17.0;
const TRANSPORT_Y: f32 = 78.0;
const VOLUME_Y: f32 = 136.0;
const COVER_GAP: f32 = 30.0;

/// Light text over the ambient background.
const LIGHT: Color32 = Color32::from_rgb(0xf5, 0xf5, 0xf5);

/// Draws the whole view into ui's rect. Esc returns [Action::Close] (in chill mode it only
/// brings the controls back).
pub fn show(ui: &mut egui::Ui, state: &mut State, track: &Track, opts: &Options) -> Vec<Action> {
    let rect = ui.available_rect_before_wrap();
    ui.advance_cursor_after_rect(rect);
    let mut actions = Vec::new();
    if rect.width() < 40.0 || rect.height() < 40.0 {
        return actions;
    }
    let ctx = ui.ctx().clone();
    let now = ui.input(|i| i.time);
    let dt = state.last_time.map_or(0.0, |t| (now - t).clamp(0.0, 0.1)) as f32;
    let first = state.last_time.is_none();
    state.last_time = Some(now);

    // Idle tracking and chill mode.
    let input = ui.input(|i| i.events.iter().any(is_user_input));
    if input || first || state.reset_idle {
        state.last_input = now;
        state.reset_idle = false;
    }
    if input {
        state.chill_on = false;
    }
    if opts.chill_after > 0.0 && track.playing && !state.chill_on && now - state.last_input >= opts.chill_after as f64 {
        state.chill_on = true;
    }
    if ui.input(|i| i.key_pressed(egui::Key::Escape)) && state.chill_t < 0.5 {
        actions.push(Action::Close);
    }
    let target = if state.chill_on { 1.0 } else { 0.0 };
    let speed = if target > state.chill_t { 1.0 / CHILL_IN } else { 1.0 / CHILL_OUT };
    state.chill_t = approach(state.chill_t, target, speed * dt);
    let chill = smootherstep(state.chill_t);
    // Controls and cover are gone before the lyrics finish moving.
    let shown = 1.0 - smoothstep(0.0, 0.6, state.chill_t);
    let enabled = shown > 0.6;

    let (fg, sub) = if opts.ambient { (LIGHT, Color32::from_white_alpha(150)) } else { (opts.text, opts.muted) };

    let fading = paint_ambient(&ui.painter_at(rect), state, opts, rect, now, dt);

    let lyr = track.lyrics.filter(|l| !l.lines.is_empty());
    let mut lay = Layout::new(rect, lyr.is_some());
    if let Some(l) = lyr {
        lay.center_chill_lyrics(ui, l);
    }

    // Lyrics, scaled between their normal and chill places.
    if let Some(l) = lyr {
        let (font, logical, transform) = if chill <= 0.0 {
            (lay.lyrics_font, lay.lyrics, TSTransform::IDENTITY)
        } else if chill >= 1.0 {
            (lay.chill_font, lay.chill_lyrics, TSTransform::IDENTITY)
        } else {
            // Laid out at the normal size and scaled up, so no in-between font sizes are rasterised.
            let s = egui::lerp(1.0..=lay.chill_font / lay.lyrics_font, chill);
            let g = lerp_rect(lay.lyrics, lay.chill_lyrics, chill);
            (lay.lyrics_font, Rect::from_min_size(g.min, g.size() / s), TSTransform::new(g.min.to_vec2() * (1.0 - s), s))
        };
        let style = lyrics::LyricsStyle {
            text: fg,
            dim: if opts.ambient { Color32::from_white_alpha(80) } else { opts.muted.gamma_multiply(0.7) },
            font: theme::medium(font),
        };
        ui.with_visual_transform(transform, |ui| {
            let mut child = ui.new_child(egui::UiBuilder::new().id_salt("np-lyrics").max_rect(logical));
            if let Some(t) = lyrics::show(&mut child, l, track.position, track.playing, &style) {
                actions.push(Action::Seek(t));
            }
        });
    }

    // Cover.
    let cover_rect = if lyr.is_some() {
        lay.cover
    } else {
        let drift = Vec2::new(
            (now * 0.11).sin() as f32 * rect.width() * 0.025,
            (now * 0.083 + 1.0).sin() as f32 * rect.height() * 0.02,
        );
        lerp_rect(lay.cover, lay.chill_cover.translate(drift * chill), chill)
    };
    let cover_alpha = if lyr.is_some() { shown } else { 1.0 };
    if cover_alpha > 0.005 {
        let tile = if opts.ambient { Color32::from_gray(52) } else { lerp_color(opts.background, opts.text, 0.07) };
        paint_cover(ui.painter(), track.cover, cover_rect, cover_alpha, fg, tile, if opts.ambient { 1.0 } else { 0.45 });
    }

    // Everything that fades out in chill mode.
    let mut cui = ui.new_child(egui::UiBuilder::new().id_salt("np-controls").max_rect(rect));
    cui.multiply_opacity(shown);
    if shown > 0.005 {
        info(&cui, &lay.info, false, track, fg, sub, enabled, lay.compact, &mut actions);
        progress(&cui, state, &lay.ctrl, track, fg, sub, enabled, &mut actions);
        transport(&cui, lay.ctrl, track, fg, sub, enabled, &mut actions);
        volume(&cui, state, lay.ctrl, track, fg, sub, enabled, &mut actions);
        chrome(&cui, rect, fg, enabled, &mut actions);
    }
    // Without lyrics, chill keeps the title under the drifting cover.
    if lyr.is_none() && chill > 0.005 {
        let mut chui = ui.new_child(egui::UiBuilder::new().id_salt("np-chill-info").max_rect(rect));
        chui.multiply_opacity(chill);
        let w = cover_rect.width().max(320.0).min(rect.width() - 48.0);
        let r = Rect::from_min_size(Pos2::new(cover_rect.center().x - w * 0.5, cover_rect.bottom() + 26.0), Vec2::new(w, INFO_H));
        info(&chui, &r, true, track, fg, sub, false, false, &mut actions);
    }

    if state.chill_t >= 1.0 {
        ctx.set_cursor_icon(CursorIcon::None);
    }
    if fading || state.chill_t != target || state.seek.is_some() {
        ctx.request_repaint();
    } else {
        // The background never stops drifting, but slowly enough for a calm frame rate.
        ctx.request_repaint_after_secs(if opts.ambient { 1.0 / 30.0 } else { 1.0 / 15.0 });
    }
    actions
}

fn is_user_input(e: &egui::Event) -> bool {
    matches!(
        e,
        egui::Event::PointerMoved(_)
            | egui::Event::PointerButton { .. }
            | egui::Event::MouseWheel { .. }
            | egui::Event::Key { .. }
            | egui::Event::Text(_)
            | egui::Event::Touch { .. }
            | egui::Event::Zoom(_)
    )
}

// ---------------------------------------------------------------------------------------------
// Layout
// ---------------------------------------------------------------------------------------------

struct Layout {
    /// Lyrics beside narrow controls: small cover and title in a header, controls at the bottom.
    compact: bool,
    cover: Rect,
    /// Title and artist/album.
    info: Rect,
    /// Progress, transport and volume.
    ctrl: Rect,
    lyrics: Rect,
    lyrics_font: f32,
    chill_lyrics: Rect,
    chill_font: f32,
    chill_cover: Rect,
}

impl Layout {
    /// Narrows the chill lyrics column to the widest line so the left-aligned block sits
    /// optically centred.
    fn center_chill_lyrics(&mut self, ui: &egui::Ui, l: &lyrics::Lyrics) {
        let font = theme::medium(self.chill_font);
        let painter = ui.painter();
        let mut widths: Vec<f32> = l
            .lines
            .iter()
            .map(|line| painter.layout_no_wrap(line.text.clone(), font.clone(), Color32::WHITE).size().x)
            .collect();
        widths.sort_by(f32::total_cmp);
        // A typical long line, so one very long line doesn't push the block aside.
        let typical = widths[(widths.len() * 3 / 4).min(widths.len() - 1)];
        // lyrics::show pads its text by this much on the left.
        let pad = (self.chill_font * 0.8).min(self.chill_lyrics.width() * 0.08);
        let full = self.chill_lyrics;
        let left = (full.center().x - typical * 0.5 - pad).max(full.left());
        self.chill_lyrics = Rect::from_x_y_ranges(left..=full.right(), full.y_range());
    }

    fn new(rect: Rect, has_lyrics: bool) -> Layout {
        let (w, h) = (rect.width(), rect.height());
        let top = rect.top() + 52.0;
        let bottom = rect.bottom() - 36.0;
        let below = COVER_GAP + INFO_H + INFO_GAP + CTRL_H;

        // Chill: lyrics in a wide centred column, or a large drifting cover.
        let cw = (w * 0.72).min(1000.0);
        let chill_lyrics = Rect::from_min_max(
            Pos2::new(rect.center().x - cw * 0.5, rect.top() + h * 0.16),
            Pos2::new(rect.center().x + cw * 0.5, rect.bottom() - h * 0.08),
        );
        let chill_font = (w * 0.036).clamp(30.0, 58.0).round();
        let cs = (h * 0.56).min(w * 0.5).clamp(80.0, 640.0);
        let chill_cover = Rect::from_center_size(rect.center() - Vec2::new(0.0, h * 0.06), Vec2::splat(cs));

        let column = |cx: f32, max_w: f32, max_s: f32| {
            let s = (h - 52.0 - 36.0 - below).min(max_s).max(96.0);
            let cw = s.max(280.0).min(max_w);
            let total = s + below;
            let y = (top + ((bottom - top) - total) * 0.5).max(rect.top() + 44.0);
            let cover = Rect::from_min_size(Pos2::new(cx - s * 0.5, y), Vec2::splat(s));
            let info = Rect::from_min_size(Pos2::new(cx - cw * 0.5, cover.bottom() + COVER_GAP), Vec2::new(cw, INFO_H));
            let ctrl = Rect::from_min_size(Pos2::new(info.left(), info.bottom() + INFO_GAP), Vec2::new(cw, CTRL_H));
            (cover, info, ctrl)
        };

        if !has_lyrics {
            let (cover, info, ctrl) = column(rect.center().x, w - 48.0, (w - 96.0).min(480.0));
            return Layout {
                compact: false,
                cover,
                info,
                ctrl,
                lyrics: Rect::NOTHING,
                lyrics_font: 30.0,
                chill_lyrics,
                chill_font,
                chill_cover,
            };
        }
        if w >= 820.0 {
            let left_w = w * 0.46;
            let (cover, info, ctrl) = column(rect.left() + left_w * 0.5 + w * 0.02, left_w - 48.0, (left_w * 0.7).min(520.0));
            let lyrics = Rect::from_min_max(
                Pos2::new(rect.left() + w * 0.5, rect.top() + 40.0),
                Pos2::new(rect.right() - (w * 0.06).max(40.0), rect.bottom() - 24.0),
            );
            return Layout {
                compact: false,
                cover,
                info,
                ctrl,
                lyrics,
                lyrics_font: (w * 0.024).clamp(26.0, 40.0).round(),
                chill_lyrics,
                chill_font,
                chill_cover,
            };
        }
        // Narrow: header with a small cover, lyrics in the middle, controls at the bottom.
        let pad = 24.0;
        let cover = Rect::from_min_size(Pos2::new(rect.left() + pad, rect.top() + 44.0), Vec2::splat(56.0));
        let info = Rect::from_min_max(
            Pos2::new(cover.right() + 14.0, cover.top() + 6.0),
            Pos2::new(rect.right() - pad, cover.bottom()),
        );
        let cw = (w - pad * 2.0).min(520.0);
        let ctrl = Rect::from_min_size(Pos2::new(rect.center().x - cw * 0.5, rect.bottom() - 20.0 - CTRL_H), Vec2::new(cw, CTRL_H));
        let lyrics = Rect::from_min_max(
            Pos2::new(rect.left() + pad * 0.5, cover.bottom() + 12.0),
            Pos2::new(rect.right() - pad * 0.5, ctrl.top() - 8.0),
        );
        Layout {
            compact: true,
            cover,
            info,
            ctrl,
            lyrics,
            lyrics_font: (w * 0.045).clamp(20.0, 30.0).round(),
            chill_lyrics,
            chill_font,
            chill_cover,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Cover, text and controls
// ---------------------------------------------------------------------------------------------

/// Draws the cover (or, without one, an opaque placeholder tile in `tile` with a note) with a soft
/// shadow of the given strength.
#[allow(clippy::too_many_arguments)]
fn paint_cover(painter: &egui::Painter, cover: Option<&egui::TextureHandle>, rect: Rect, alpha: f32, fg: Color32, tile: Color32, shadow: f32) {
    let radius = (rect.width() * 0.022).clamp(4.0, 12.0);
    let shadow = epaint::Shadow {
        offset: [0, (rect.width() * 0.035).min(18.0) as i8],
        blur: (rect.width() * 0.12).min(60.0) as u8,
        spread: 0,
        color: Color32::from_black_alpha((110.0 * alpha * shadow) as u8),
    };
    painter.add(shadow.as_shape(rect, radius));
    match cover {
        Some(tex) => {
            let shape = epaint::RectShape::filled(rect, radius, Color32::WHITE.gamma_multiply(alpha))
                .with_texture(tex.id(), Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)));
            painter.add(shape);
        }
        None => {
            painter.rect_filled(rect, radius, tile.gamma_multiply(alpha));
            note_icon(painter, rect.center(), rect.width() * 0.28, fg.gamma_multiply(0.35 * alpha));
        }
    }
}

/// One line of text cut with an ellipsis at max_w.
fn line(ui: &egui::Ui, text: &str, font: FontId, max_w: f32) -> Arc<Galley> {
    let mut job = LayoutJob::simple_singleline(text.to_owned(), font, Color32::PLACEHOLDER);
    job.wrap = epaint::text::TextWrapping::truncate_at_width(max_w.max(1.0));
    ui.painter().layout_job(job)
}

/// Text that underlines on hover and returns true when clicked.
fn link(ui: &egui::Ui, galley: Arc<Galley>, pos: Pos2, color: Color32, id: Id, enabled: bool) -> bool {
    let r = Rect::from_min_size(pos, galley.size());
    let underline_y = pos.y + galley.rows.first().map_or(galley.size().y, |row| row.rect().height() * 0.86);
    ui.painter().galley(pos, galley, color);
    if !enabled {
        return false;
    }
    let resp = ui.interact(r, id, Sense::click());
    if resp.hovered() {
        ui.painter().hline(r.x_range(), underline_y, Stroke::new(1.0, color));
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp.clicked()
}

#[allow(clippy::too_many_arguments)]
fn info(ui: &egui::Ui, r: &Rect, center: bool, t: &Track, fg: Color32, sub: Color32, enabled: bool, compact: bool, out: &mut Vec<Action>) {
    let (ts, ss) = if compact { (16.0, 13.0) } else { (19.0, 15.0) };
    let w = r.width();
    let id = ui.scope_id().with("np-info");
    let x_for = |gw: f32| if center { r.center().x - gw * 0.5 } else { r.left() };

    let title = line(ui, t.title, theme::medium(ts), w);
    let tw = title.size().x;
    let th = title.size().y;
    if link(ui, title, Pos2::new(x_for(tw), r.top()), fg, id.with("title"), enabled) {
        out.push(Action::GoToTrack);
    }

    let font = FontId::proportional(ss);
    let sep = if t.artist.is_empty() || t.album.is_empty() { "" } else { " — " };
    let sep_w = if sep.is_empty() { 0.0 } else { line(ui, sep, font.clone(), f32::INFINITY).size().x };
    let natural = |s: &str| if s.is_empty() { 0.0 } else { line(ui, s, font.clone(), f32::INFINITY).size().x };
    let (an, bn) = (natural(t.artist), natural(t.album));
    let room = (w - sep_w).max(0.0);
    // Share the room; the album gives way first.
    let (aw, bw) = if an + bn <= room {
        (an, bn)
    } else if bn == 0.0 {
        (room, 0.0)
    } else {
        let aw = an.min((room * 0.6).max(room - bn));
        (aw, (room - aw).min(bn))
    };
    let artist = (!t.artist.is_empty()).then(|| line(ui, t.artist, font.clone(), aw + 0.5));
    let album = (!t.album.is_empty()).then(|| line(ui, t.album, font.clone(), bw + 0.5));
    let total = artist.as_ref().map_or(0.0, |g| g.size().x) + sep_w + album.as_ref().map_or(0.0, |g| g.size().x);
    let mut x = x_for(total);
    let y = r.top() + th + 4.0;
    if let Some(g) = artist {
        let gw = g.size().x;
        if link(ui, g, Pos2::new(x, y), sub, id.with("artist"), enabled) {
            out.push(Action::GoToArtist);
        }
        x += gw;
    }
    if !sep.is_empty() {
        ui.painter().galley(Pos2::new(x, y), line(ui, sep, font.clone(), f32::INFINITY), sub);
        x += sep_w;
    }
    if let Some(g) = album {
        if link(ui, g, Pos2::new(x, y), sub, id.with("album"), enabled) {
            out.push(Action::GoToAlbum);
        }
    }
}

fn clock(secs: f64) -> String {
    let s = secs.max(0.0).round() as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

/// A slim, rounded bar that thickens under the pointer.
fn bar(ui: &egui::Ui, id: Id, x: egui::Rangef, y: f32, frac: f32, fg: Color32, enabled: bool) -> Response {
    let hit = Rect::from_x_y_ranges(x, (y - 9.0)..=(y + 9.0));
    let sense = if enabled { Sense::click_and_drag() } else { Sense::hover() };
    let resp = ui.interact(hit, id, sense);
    let hot = ui.ctx().animate_bool_with_time(id.with("hot"), enabled && (resp.hovered() || resp.dragged()), 0.15);
    let th = egui::lerp(4.0..=7.0, hot);
    let track = Rect::from_x_y_ranges(x, (y - th * 0.5)..=(y + th * 0.5));
    let p = ui.painter();
    p.rect_filled(track, th * 0.5, fg.gamma_multiply(0.2));
    let fill_w = track.width() * frac.clamp(0.0, 1.0);
    if fill_w > 0.5 {
        let filled = Rect::from_min_size(track.min, Vec2::new(fill_w.max(th), th));
        p.rect_filled(filled, th * 0.5, fg.gamma_multiply(egui::lerp(0.72..=1.0, hot)));
    }
    resp
}

#[allow(clippy::too_many_arguments)]
fn progress(ui: &egui::Ui, st: &mut State, c: &Rect, t: &Track, fg: Color32, sub: Color32, enabled: bool, out: &mut Vec<Action>) {
    let dur = t.duration.max(0.0);
    let pos = st.seek.unwrap_or(t.position).clamp(0.0, dur);
    let frac = if dur > 0.0 { (pos / dur) as f32 } else { 0.0 };
    let id = ui.scope_id().with("np-progress");
    let resp = bar(ui, id, c.x_range(), c.top() + BAR_Y, frac, fg, enabled);
    let held = resp.is_pointer_button_down_on() || resp.dragged();
    if enabled && dur > 0.0 {
        if held {
            if let Some(p) = resp.interact_pointer_pos() {
                st.seek = Some(((p.x - c.left()) / c.width()).clamp(0.0, 1.0) as f64 * dur);
            }
        } else if let Some(s) = st.seek.take() {
            // Released (click or end of a drag): seek once.
            out.push(Action::Seek(s));
        }
    } else {
        st.seek = None;
    }

    // Times, with the badge between them.
    let font = FontId::proportional(11.0);
    let y = c.top() + TIMES_Y;
    let p = ui.painter();
    p.text(Pos2::new(c.left(), y), egui::Align2::LEFT_TOP, clock(pos), font.clone(), sub);
    let right = if st.remaining { format!("-{}", clock(dur - pos)) } else { clock(dur) };
    let rr = p.text(Pos2::new(c.right(), y), egui::Align2::RIGHT_TOP, right, font, sub);
    if enabled && ui.interact(rr.expand(4.0), id.with("total"), Sense::click()).clicked() {
        st.remaining = !st.remaining;
    }
    if !t.badge.is_empty() {
        let switchable = enabled && t.versions.len() > 1;
        let g = line(ui, t.badge, theme::medium(10.0), c.width() * 0.5);
        let size = g.size() + Vec2::new(12.0, 3.0);
        let r = Rect::from_center_size(Pos2::new(c.center().x, y + 7.0), size);
        let resp = ui.interact(r.expand(3.0), id.with("badge"), if switchable { Sense::click() } else { Sense::hover() });
        let hot = switchable && (resp.hovered() || egui::Popup::is_id_open(ui.ctx(), egui::Popup::default_response_id(&resp)));
        let p = ui.painter();
        p.rect_filled(r, size.y * 0.5, fg.gamma_multiply(if hot { 0.22 } else { 0.12 }));
        let ink = if hot { fg } else { sub };
        p.galley(r.min + Vec2::new(6.0, 1.5), g, ink);
        if switchable {
            if resp.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            let hover = ui.visuals().widgets.hovered.weak_bg_fill;
            let (text, muted) = (ui.visuals().strong_text_color(), ui.visuals().weak_text_color());
            egui::Popup::menu(&resp)
                .align(egui::RectAlign::BOTTOM)
                .gap(8.0)
                .frame(egui::Frame::menu(ui.style()).inner_margin(egui::Margin::symmetric(6, 6)).corner_radius(10.0))
                .show(|ui| {
                    if let Some(i) = version_menu(ui, t.versions, t.current, text, muted, hover) {
                        out.push(Action::Version(i));
                        ui.close();
                    }
                });
        }
    }
}

/// A round hit area with hover brightening and a small press squeeze; returns the response, the
/// hover amount and the icon scale.
fn icon_button(ui: &egui::Ui, id: Id, center: Pos2, radius: f32, enabled: bool) -> (Response, f32, f32) {
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let resp = ui.interact(Rect::from_center_size(center, Vec2::splat(radius * 2.0)), id, sense);
    let hover = ui.ctx().animate_bool_with_time(id.with("h"), enabled && resp.hovered(), 0.12);
    let press = ui.ctx().animate_bool_with_time(id.with("p"), enabled && resp.is_pointer_button_down_on(), 0.08);
    if enabled && resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    (resp, hover, 1.0 - 0.12 * press)
}

#[allow(clippy::too_many_arguments)]
fn transport(ui: &egui::Ui, c: Rect, t: &Track, fg: Color32, sub: Color32, enabled: bool, out: &mut Vec<Action>) {
    let y = c.top() + TRANSPORT_Y;
    let x = |f: f32| c.left() + c.width() * f;
    let id = ui.scope_id().with("np-transport");
    let p = ui.painter();
    let unit = (c.width() / 14.0).clamp(20.0, 28.0);

    for (k, f, act, on) in [(0, 0.06, Action::Shuffle, t.shuffle), (4, 0.94, Action::Repeat, t.repeat)] {
        let center = Pos2::new(x(f), y);
        let (resp, hover, scale) = icon_button(ui, id.with(k), center, unit * 0.95, enabled);
        if on {
            p.rect_filled(Rect::from_center_size(center, Vec2::splat(unit * 1.55)), unit * 0.3, fg.gamma_multiply(0.16));
        }
        let col = if on { fg } else { lerp_color(sub, fg, hover * 0.7) };
        let s = unit * 0.78 * scale;
        if k == 0 {
            shuffle_icon(p, center, s, col);
        } else {
            repeat_icon(p, center, s, col);
        }
        if resp.clicked() {
            out.push(act);
        }
    }
    for (k, f, size) in [(1usize, 0.28, 1.05), (2, 0.5, 1.45), (3, 0.72, 1.05)] {
        let center = Pos2::new(x(f), y);
        let (resp, hover, scale) = icon_button(ui, id.with(k), center, unit * size, enabled);
        let col = lerp_color(fg.gamma_multiply(0.88), fg, hover);
        let s = unit * size * scale;
        match k {
            1 => skip_icon(p, center, s, col, false),
            3 => skip_icon(p, center, s, col, true),
            _ if t.playing => pause_icon(p, center, s, col),
            _ => play_icon(p, center, s, col),
        }
        if resp.clicked() {
            out.push([Action::Prev, Action::PlayPause, Action::Next][k - 1]);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn volume(ui: &egui::Ui, st: &mut State, c: Rect, t: &Track, fg: Color32, sub: Color32, enabled: bool, out: &mut Vec<Action>) {
    let y = c.top() + VOLUME_Y;
    let p = ui.painter();
    speaker_icon(p, Pos2::new(c.left() + 5.0, y), 12.0, sub, 0);
    speaker_icon(p, Pos2::new(c.right() - 9.0, y), 12.0, sub, 2);
    let (x0, x1) = (c.left() + 22.0, c.right() - 26.0);
    let id = ui.scope_id().with("np-volume");
    let v = st.volume.unwrap_or(t.volume).clamp(0.0, 1.0);
    let resp = bar(ui, id, egui::Rangef::new(x0, x1), y, v, fg, enabled);
    if !enabled {
        st.volume = None;
        return;
    }
    let held = resp.is_pointer_button_down_on() || resp.dragged();
    let mut new = None;
    if held {
        if let Some(pp) = resp.interact_pointer_pos() {
            new = Some(((pp.x - x0) / (x1 - x0)).clamp(0.0, 1.0));
        }
    } else {
        st.volume = None;
    }
    if resp.hovered() {
        let d = ui.input(|i| i.smooth_scroll_delta.y + i.smooth_scroll_delta.x);
        if d != 0.0 {
            new = Some((v + d / 400.0).clamp(0.0, 1.0));
            ui.ctx().input_mut(|i| i.smooth_scroll_delta = Vec2::ZERO);
        }
    }
    if let Some(n) = new {
        if held {
            st.volume = Some(n);
        }
        if (n - v).abs() > 1e-4 {
            out.push(Action::Volume(n));
        }
    }
}

/// The close chevron, the grab handle, and the title strip that moves the window.
fn chrome(ui: &egui::Ui, rect: Rect, fg: Color32, enabled: bool, out: &mut Vec<Action>) {
    let id = ui.scope_id().with("np-chrome");
    let strip = Rect::from_min_max(rect.min, Pos2::new(rect.right(), rect.top() + TRAFFIC_LIGHTS.y));
    if enabled {
        let r = ui.interact(strip, id.with("strip"), Sense::click_and_drag());
        if r.drag_started() {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
        }
        if r.double_clicked() {
            let max = ui.ctx().input(|i| i.viewport().maximized.unwrap_or(false));
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Maximized(!max));
        }
    }
    let p = ui.painter();

    // Chevron, just right of the window buttons.
    let center = Pos2::new(rect.left() + TRAFFIC_LIGHTS.x + 22.0, rect.top() + 16.0);
    let (resp, hover, scale) = icon_button(ui, id.with("close"), center, 14.0, enabled);
    if hover > 0.0 {
        p.circle_filled(center, 14.0, fg.gamma_multiply(0.12 * hover));
    }
    let (w, h) = (6.5 * scale, 3.4 * scale);
    let col = fg.gamma_multiply(egui::lerp(0.7..=1.0, hover));
    p.line(
        vec![center + Vec2::new(-w, -h * 0.5), center + Vec2::new(0.0, h * 0.5 + 0.6), center + Vec2::new(w, -h * 0.5)],
        Stroke::new(2.0, col),
    );
    if resp.clicked() {
        out.push(Action::Close);
    }

    // Grab handle.
    let hc = Pos2::new(rect.center().x, rect.top() + 12.0);
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let hr = ui.interact(Rect::from_center_size(hc, Vec2::new(64.0, 20.0)), id.with("handle"), sense);
    let hot = ui.ctx().animate_bool_with_time(id.with("handle-h"), enabled && hr.hovered(), 0.12);
    p.rect_filled(Rect::from_center_size(hc, Vec2::new(36.0, 5.0)), 2.5, fg.gamma_multiply(egui::lerp(0.22..=0.5, hot)));
    if enabled && hr.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    if hr.clicked() {
        out.push(Action::Close);
    }
}

// ---------------------------------------------------------------------------------------------
// Icons (vector, drawn at any size; s = the icon's nominal size)
// ---------------------------------------------------------------------------------------------

/// A convex polygon with rounded corners (each corner replaced by a short quadratic curve).
fn rounded(points: &[Pos2], r: f32) -> Vec<Pos2> {
    let n = points.len();
    let mut out = Vec::with_capacity(n * 7);
    for i in 0..n {
        let (a, p, b) = (points[(i + n - 1) % n], points[i], points[(i + 1) % n]);
        let (da, db) = ((a - p).normalized(), (b - p).normalized());
        let angle = da.dot(db).clamp(-1.0, 1.0).acos();
        let d = (r / (angle * 0.5).tan().max(0.2)).min((a - p).length() * 0.45).min((b - p).length() * 0.45);
        let (p0, p1) = (p + da * d, p + db * d);
        for k in 0..=6 {
            let t = k as f32 / 6.0;
            let q = p0.to_vec2() * (1.0 - t) * (1.0 - t) + p.to_vec2() * 2.0 * t * (1.0 - t) + p1.to_vec2() * t * t;
            out.push(q.to_pos2());
        }
    }
    out
}

fn fill(p: &egui::Painter, pts: Vec<Pos2>, col: Color32) {
    p.add(egui::Shape::convex_polygon(pts, col, Stroke::NONE));
}

fn play_icon(p: &egui::Painter, c: Pos2, s: f32, col: Color32) {
    let h = s * 0.8;
    let pts = [c + Vec2::new(-h * 0.38, -h * 0.5), c + Vec2::new(h * 0.5, 0.0), c + Vec2::new(-h * 0.38, h * 0.5)];
    fill(p, rounded(&pts, h * 0.09), col);
}

fn pause_icon(p: &egui::Painter, c: Pos2, s: f32, col: Color32) {
    let h = s * 0.74;
    let w = h * 0.28;
    for dx in [-h * 0.26, h * 0.26] {
        p.rect_filled(Rect::from_center_size(c + Vec2::new(dx, 0.0), Vec2::new(w, h)), w * 0.28, col);
    }
}

/// Two joined triangles, pointing right when forward.
fn skip_icon(p: &egui::Painter, c: Pos2, s: f32, col: Color32, forward: bool) {
    let h = s * 0.62;
    let w = h * 0.86;
    let dir = if forward { 1.0 } else { -1.0 };
    for k in 0..2 {
        let base = c.x + dir * (-w + k as f32 * w);
        let tip = base + dir * w;
        let pts = if forward {
            [Pos2::new(base, c.y - h * 0.5), Pos2::new(tip, c.y), Pos2::new(base, c.y + h * 0.5)]
        } else {
            [Pos2::new(base, c.y - h * 0.5), Pos2::new(base, c.y + h * 0.5), Pos2::new(tip, c.y)]
        };
        fill(p, rounded(&pts, h * 0.07), col);
    }
}

fn arrow_head(p: &egui::Painter, tip: Pos2, dir: Vec2, size: f32, stroke: Stroke) {
    let back = -dir.normalized() * size;
    let side = dir.normalized().rot90() * size * 0.85;
    p.line(vec![tip + back + side, tip, tip + back - side], stroke);
}

fn shuffle_icon(p: &egui::Painter, c: Pos2, s: f32, col: Color32) {
    let (w, h) = (s * 0.62, s * 0.36);
    let stroke = Stroke::new((s * 0.085).max(1.4), col);
    let curve = |a: Pos2, b: Pos2| {
        let k = (b.x - a.x) * 0.45;
        p.add(epaint::CubicBezierShape::from_points_stroke(
            [a, a + Vec2::new(k, 0.0), b - Vec2::new(k, 0.0), b],
            false,
            Color32::TRANSPARENT,
            stroke,
        ));
    };
    let (l, r) = (c.x - w, c.x + w - s * 0.12);
    curve(Pos2::new(l, c.y + h), Pos2::new(r, c.y - h));
    curve(Pos2::new(l, c.y - h), Pos2::new(r, c.y + h));
    p.line_segment([Pos2::new(r, c.y - h), Pos2::new(c.x + w, c.y - h)], stroke);
    p.line_segment([Pos2::new(r, c.y + h), Pos2::new(c.x + w, c.y + h)], stroke);
    arrow_head(p, Pos2::new(c.x + w, c.y - h), Vec2::X, s * 0.2, stroke);
    arrow_head(p, Pos2::new(c.x + w, c.y + h), Vec2::X, s * 0.2, stroke);
}

fn arc(center: Pos2, r: f32, a0: f32, a1: f32) -> Vec<Pos2> {
    (0..=10).map(|k| center + Vec2::angled(egui::lerp(a0..=a1, k as f32 / 10.0)) * r).collect()
}

fn repeat_icon(p: &egui::Painter, c: Pos2, s: f32, col: Color32) {
    let (w, h) = (s * 0.6, s * 0.34);
    let stroke = Stroke::new((s * 0.085).max(1.4), col);
    let r = h;
    // Top: from the left end of the loop round to the right, arrow pointing right.
    let mut top = arc(Pos2::new(c.x - w + r, c.y), r, PI * 0.95, PI * 1.5);
    top.push(Pos2::new(c.x + w * 0.62, c.y - h));
    p.line(top, stroke);
    arrow_head(p, Pos2::new(c.x + w * 0.68, c.y - h), Vec2::X, s * 0.2, stroke);
    // Bottom: mirrored, arrow pointing left.
    let mut bottom = arc(Pos2::new(c.x + w - r, c.y), r, -PI * 0.05, PI * 0.5);
    bottom.push(Pos2::new(c.x - w * 0.62, c.y + h));
    p.line(bottom, stroke);
    arrow_head(p, Pos2::new(c.x - w * 0.68, c.y + h), -Vec2::X, s * 0.2, stroke);
}

/// A small speaker with this many sound waves.
fn speaker_icon(p: &egui::Painter, c: Pos2, s: f32, col: Color32, waves: usize) {
    let u = s;
    let body = Rect::from_min_max(c + Vec2::new(-u * 0.5, -u * 0.17), c + Vec2::new(-u * 0.18, u * 0.17));
    p.rect_filled(body, u * 0.05, col);
    let cone = [
        c + Vec2::new(-u * 0.22, -u * 0.17),
        c + Vec2::new(u * 0.08, -u * 0.42),
        c + Vec2::new(u * 0.08, u * 0.42),
        c + Vec2::new(-u * 0.22, u * 0.17),
    ];
    fill(p, rounded(&cone, u * 0.04), col);
    let stroke = Stroke::new(1.3, col);
    for k in 0..waves {
        let r = u * (0.3 + 0.24 * k as f32);
        p.line(arc(c + Vec2::new(u * 0.1, 0.0), r, -PI * 0.27, PI * 0.27), stroke);
    }
}

fn note_icon(p: &egui::Painter, c: Pos2, s: f32, col: Color32) {
    let stem_x = c.x + s * 0.18;
    p.add(egui::Shape::ellipse_filled(Pos2::new(stem_x - s * 0.17, c.y + s * 0.32), Vec2::new(s * 0.2, s * 0.15), col));
    p.line_segment([Pos2::new(stem_x, c.y + s * 0.32), Pos2::new(stem_x, c.y - s * 0.45)], Stroke::new(s * 0.07, col));
    p.line_segment([Pos2::new(stem_x, c.y - s * 0.45), Pos2::new(stem_x + s * 0.28, c.y - s * 0.3)], Stroke::new(s * 0.07, col));
}

// ---------------------------------------------------------------------------------------------
// Ambient background
// ---------------------------------------------------------------------------------------------

struct Layer {
    /// sRGB floats (0..1) of the control grid, row-major.
    grid: [[f32; 3]; GRID * GRID],
    seed: f32,
    /// Fade-in progress, 0..1.
    alpha: f32,
    vignette: f32,
}

/// Paints the ambient background; returns true while a cross-fade is running.
fn paint_ambient(painter: &egui::Painter, st: &mut State, opts: &Options, rect: Rect, time: f64, dt: f32) -> bool {
    let use_cover = opts.ambient && !st.palette.is_empty();
    let key = (st.palette_gen, use_cover, opts.background);
    if st.built != Some(key) {
        st.built = Some(key);
        let tones: Vec<[f32; 3]> = if use_cover {
            st.palette.iter().map(|&c| ambient_tone(c)).collect()
        } else {
            quiet_tones(opts.background)
        };
        let seed = hash(st.palette_gen, 7) * 100.0;
        let mut layer = Layer::new(&tones, seed, if opts.ambient { 0.6 } else { 0.0 });
        if st.layers.is_empty() {
            layer.alpha = 1.0;
        }
        st.layers.push(layer);
        if st.layers.len() > 3 {
            st.layers.remove(0);
        }
    }
    if let Some(last) = st.layers.last_mut() {
        last.alpha = (last.alpha + dt / PALETTE_FADE).min(1.0);
        if last.alpha >= 1.0 {
            let n = st.layers.len();
            st.layers.drain(..n - 1);
        }
    }

    // Phases of the drift, kept in f64 so hours of uptime don't cost precision.
    let ph = |rate: f64| (time * rate).rem_euclid(std::f64::consts::TAU) as f32;
    let phases = [ph(0.031), ph(0.19), ph(0.13), ph(0.17), ph(0.23)];
    for (i, layer) in st.layers.iter().enumerate() {
        let a = if i == 0 { 1.0 } else { smootherstep(layer.alpha) };
        painter.add(layer.mesh(rect, &phases, a));
    }
    st.layers.len() > 1
}

impl Layer {
    fn new(tones: &[[f32; 3]], seed: f32, vignette: f32) -> Layer {
        let tones = if tones.is_empty() { vec![[0.1; 3]] } else { tones.to_vec() };
        // Earlier colours weigh more.
        let weights: Vec<f32> = (0..tones.len()).map(|i| 1.0 / (1.0 + i as f32 * 0.55)).collect();
        let total: f32 = weights.iter().sum();
        let mut grid = [[0.0; 3]; GRID * GRID];
        for (k, g) in grid.iter_mut().enumerate() {
            let mut h = hash(k as u32 + 1, seed.to_bits()) * total;
            let mut pick = tones.len() - 1;
            for (i, w) in weights.iter().enumerate() {
                if h < *w {
                    pick = i;
                    break;
                }
                h -= w;
            }
            *g = tones[pick];
        }
        Layer { grid, seed, alpha: 0.0, vignette }
    }

    fn sample(&self, u: f32, v: f32) -> [f32; 3] {
        // Mirror outside 0..1 so the warp never shows a clamped edge.
        let m = |x: f32| {
            let x = x.rem_euclid(2.0);
            if x > 1.0 { 2.0 - x } else { x }
        };
        let (gx, gy) = (m(u) * (GRID - 1) as f32, m(v) * (GRID - 1) as f32);
        let (i0, j0) = ((gx as usize).min(GRID - 2), (gy as usize).min(GRID - 2));
        let (fx, fy) = (smootherstep(gx - i0 as f32), smootherstep(gy - j0 as f32));
        let at = |i: usize, j: usize| self.grid[j * GRID + i];
        let (a, b, c, d) = (at(i0, j0), at(i0 + 1, j0), at(i0, j0 + 1), at(i0 + 1, j0 + 1));
        std::array::from_fn(|k| {
            let top = a[k] + (b[k] - a[k]) * fx;
            let bot = c[k] + (d[k] - c[k]) * fx;
            top + (bot - top) * fy
        })
    }

    fn mesh(&self, rect: Rect, ph: &[f32; 5], alpha: f32) -> egui::Shape {
        let nx = 40usize;
        let ny = ((nx as f32 * rect.height() / rect.width()).round() as usize).clamp(12, 48);
        let s = self.seed;
        let (sin_r, cos_r) = (ph[0] + s).sin_cos();
        let mut mesh = egui::Mesh::default();
        for j in 0..=ny {
            for i in 0..=nx {
                let (u, v) = (i as f32 / nx as f32, j as f32 / ny as f32);
                // Slow rotation plus a two-octave domain warp.
                let (x, y) = (u - 0.5, v - 0.5);
                let (x, y) = (x * cos_r - y * sin_r, x * sin_r + y * cos_r);
                let wx = x + 0.22 * (y * 2.6 + ph[1] + s * 1.3).sin() + 0.09 * (x * 4.1 - ph[2] + s).sin();
                let wy = y + 0.22 * (x * 2.2 - ph[3] + s * 2.1).cos() + 0.09 * (y * 3.7 + ph[4] - s).cos();
                let c = self.sample(wx * 0.9 + 0.5, wy * 0.9 + 0.5);
                let d = ((u - 0.5).powi(2) + (v - 0.5).powi(2)).sqrt() * std::f32::consts::SQRT_2;
                let shade = 1.0 - self.vignette * smoothstep(0.25, 1.05, d);
                let to8 = |x: f32| (x * shade * alpha * 255.0).round().clamp(0.0, 255.0) as u8;
                let col = Color32::from_rgba_premultiplied(to8(c[0]), to8(c[1]), to8(c[2]), (alpha * 255.0).round() as u8);
                mesh.colored_vertex(rect.lerp_inside(Vec2::new(u, v)), col);
            }
        }
        let row = nx as u32 + 1;
        for j in 0..ny as u32 {
            for i in 0..nx as u32 {
                let k = j * row + i;
                mesh.add_triangle(k, k + 1, k + row);
                mesh.add_triangle(k + 1, k + row + 1, k + row);
            }
        }
        egui::Shape::mesh(mesh)
    }
}

/// A palette colour toned for the background: kept in a mid-dark lightness band, a little more
/// saturated, so the flow stays colourful while white text keeps its contrast.
fn ambient_tone(c: Color32) -> [f32; 3] {
    let [l, a, b] = oklab(c);
    let chroma = (a * a + b * b).sqrt();
    let boost = if chroma > 1e-4 { (chroma * 1.5).min(0.16) / chroma } else { 1.0 };
    let l = 0.20 + 0.32 * l;
    srgb_f(from_oklab([l, a * boost, b * boost]))
}

/// Nearly flat variations of the app background for the theme-coloured mode.
fn quiet_tones(bg: Color32) -> Vec<[f32; 3]> {
    let [l, a, b] = oklab(bg);
    let dir = if l < 0.6 { 1.0 } else { -1.0 };
    [0.0, 0.03, 0.055, -0.02, 0.015]
        .iter()
        .map(|d| srgb_f(from_oklab([(l + d * dir).clamp(0.0, 1.0), a, b])))
        .collect()
}

fn srgb_f(c: Color32) -> [f32; 3] {
    [c.r() as f32 / 255.0, c.g() as f32 / 255.0, c.b() as f32 / 255.0]
}

/// The cover's dominant colours for the ambient background (call once per cover).
///
/// K-means in OKLab on a downsampled copy of the image; clusters are ranked by their share of the
/// picture, with near-black and near-white areas counting less and colourful ones more. The most
/// colourful sizeable cluster is always kept, and greyscale or single-colour covers are padded
/// with lighter, darker and hue-shifted variants, so the result has 4 to 6 colours (none for an
/// empty or fully transparent image).
pub fn palette(image: &egui::ColorImage) -> Vec<Color32> {
    let [w, h] = image.size;
    if w == 0 || h == 0 || image.pixels.len() < w * h {
        return Vec::new();
    }
    let step = (((w * h) as f32 / 4096.0).sqrt().ceil() as usize).max(1);
    let px: Vec<[f32; 3]> = (0..h)
        .step_by(step)
        .flat_map(|y| (0..w).step_by(step).map(move |x| y * w + x))
        .map(|i| image.pixels[i])
        .filter(|c| c.a() >= 128)
        .map(oklab)
        .collect();
    if px.is_empty() {
        return Vec::new();
    }

    // Farthest-point seeding (deterministic), then Lloyd iterations.
    const K: usize = 8;
    let dist = |a: &[f32; 3], b: &[f32; 3]| (a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2);
    let n = px.len() as f32;
    let mut centers: Vec<[f32; 3]> = vec![std::array::from_fn(|k| px.iter().map(|p| p[k]).sum::<f32>() / n)];
    let mut nearest: Vec<f32> = px.iter().map(|p| dist(p, &centers[0])).collect();
    while centers.len() < K {
        let (i, d) = nearest.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1)).map(|(i, d)| (i, *d)).unwrap_or((0, 0.0));
        if d <= 1e-6 {
            break;
        }
        centers.push(px[i]);
        for (q, p) in nearest.iter_mut().zip(&px) {
            *q = q.min(dist(p, &px[i]));
        }
    }
    let mut counts = vec![0usize; centers.len()];
    for _ in 0..12 {
        let mut sums = vec![[0.0f32; 3]; centers.len()];
        counts.iter_mut().for_each(|c| *c = 0);
        for p in &px {
            let k = (0..centers.len()).min_by(|&a, &b| dist(p, &centers[a]).total_cmp(&dist(p, &centers[b]))).unwrap_or(0);
            counts[k] += 1;
            (0..3).for_each(|i| sums[k][i] += p[i]);
        }
        for (k, c) in centers.iter_mut().enumerate() {
            if counts[k] > 0 {
                *c = std::array::from_fn(|i| sums[k][i] / counts[k] as f32);
            }
        }
    }

    // Merge near-duplicates, then rank by visual weight.
    let mut clusters: Vec<([f32; 3], f32)> =
        centers.iter().zip(&counts).filter(|(_, &c)| c > 0).map(|(c, &k)| (*c, k as f32 / n)).collect();
    clusters.sort_by(|a, b| b.1.total_cmp(&a.1));
    let mut merged: Vec<([f32; 3], f32)> = Vec::new();
    for (c, share) in clusters {
        match merged.iter_mut().find(|(m, _)| dist(m, &c) < 0.06f32.powi(2)) {
            Some((m, s)) => {
                *m = std::array::from_fn(|i| (m[i] * *s + c[i] * share) / (*s + share));
                *s += share;
            }
            None => merged.push((c, share)),
        }
    }
    let chroma = |c: &[f32; 3]| (c[1] * c[1] + c[2] * c[2]).sqrt();
    let weight = |(c, share): &([f32; 3], f32)| {
        let extreme = (1.0 - smoothstep(0.08, 0.24, c[0])).max(smoothstep(0.86, 0.97, c[0]));
        share * (1.0 - 0.7 * extreme) * (0.4 + 6.0 * chroma(c).min(0.12))
    };
    merged.sort_by(|a, b| weight(b).total_cmp(&weight(a)));
    let top_w = merged.first().map_or(0.0, weight);
    let mut picked: Vec<[f32; 3]> = merged.iter().filter(|m| weight(m) >= top_w * 0.04).take(6).map(|m| m.0).collect();

    // Keep the most colourful sizeable cluster for saturation variety.
    let vivid = merged.iter().filter(|m| m.1 >= 0.012 && chroma(&m.0) > 0.06).max_by(|a, b| chroma(&a.0).total_cmp(&chroma(&b.0)));
    if let Some(v) = vivid {
        if !picked.iter().any(|p| dist(p, &v.0) < 1e-6) {
            if picked.len() >= 6 {
                picked.pop();
            }
            picked.push(v.0);
        }
    }
    // Pad thin palettes with variants of the main colour.
    let base = picked[0];
    for (dl, rot) in [(0.12f32, 0.0f32), (-0.12, 0.0), (0.05, 0.45), (-0.06, -0.45)] {
        if picked.len() >= 4 {
            break;
        }
        let (s, c) = rot.sin_cos();
        picked.push([(base[0] + dl).clamp(0.05, 0.95), base[1] * c - base[2] * s, base[1] * s + base[2] * c]);
    }
    picked.into_iter().map(from_oklab).collect()
}

// ---------------------------------------------------------------------------------------------
// Colour and maths helpers
// ---------------------------------------------------------------------------------------------

fn to_linear(c: u8) -> f32 {
    let c = c as f32 / 255.0;
    if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
}

fn from_linear(c: f32) -> u8 {
    let c = c.clamp(0.0, 1.0);
    let s = if c <= 0.003_130_8 { c * 12.92 } else { 1.055 * c.powf(1.0 / 2.4) - 0.055 };
    (s * 255.0).round() as u8
}

/// sRGB to OKLab (Björn Ottosson's matrices).
fn oklab(c: Color32) -> [f32; 3] {
    let (r, g, b) = (to_linear(c.r()), to_linear(c.g()), to_linear(c.b()));
    let l = (0.412_221_46 * r + 0.536_332_55 * g + 0.051_445_995 * b).cbrt();
    let m = (0.211_903_5 * r + 0.680_699_5 * g + 0.107_396_96 * b).cbrt();
    let s = (0.088_302_46 * r + 0.281_718_85 * g + 0.629_978_7 * b).cbrt();
    [
        0.210_454_26 * l + 0.793_617_8 * m - 0.004_072_047 * s,
        1.977_998_5 * l - 2.428_592_2 * m + 0.450_593_7 * s,
        0.025_904_037 * l + 0.782_771_77 * m - 0.808_675_77 * s,
    ]
}

fn from_oklab([l, a, b]: [f32; 3]) -> Color32 {
    let l_ = (l + 0.396_337_78 * a + 0.215_803_76 * b).powi(3);
    let m_ = (l - 0.105_561_346 * a - 0.063_854_17 * b).powi(3);
    let s_ = (l - 0.089_484_18 * a - 1.291_485_5 * b).powi(3);
    Color32::from_rgb(
        from_linear(4.076_741_7 * l_ - 3.307_711_6 * m_ + 0.230_969_94 * s_),
        from_linear(-1.268_438 * l_ + 2.609_757_4 * m_ - 0.341_319_38 * s_),
        from_linear(-0.004_196_086_3 * l_ - 0.703_418_6 * m_ + 1.707_614_7 * s_),
    )
}

fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let mix = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgba_premultiplied(mix(a.r(), b.r()), mix(a.g(), b.g()), mix(a.b(), b.b()), mix(a.a(), b.a()))
}

fn lerp_rect(a: Rect, b: Rect, t: f32) -> Rect {
    Rect::from_min_max(a.min.lerp(b.min, t), a.max.lerp(b.max, t))
}

fn approach(x: f32, target: f32, step: f32) -> f32 {
    if x < target { (x + step).min(target) } else { (x - step).max(target) }
}

fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn smootherstep(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * t * (t * (t * 6.0 - 15.0) + 10.0)
}

/// A stable pseudo-random number in 0..1.
fn hash(a: u32, b: u32) -> f32 {
    let mut x = (a as u64) << 32 | b as u64;
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    (x >> 40) as f32 / (1u64 << 24) as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(colors: &[(Color32, usize)]) -> egui::ColorImage {
        let pixels: Vec<Color32> = colors.iter().flat_map(|&(c, n)| std::iter::repeat_n(c, n)).collect();
        let w = 64;
        let h = pixels.len() / w;
        egui::ColorImage::new([w, h], pixels[..w * h].to_vec())
    }

    #[test]
    fn palette_size_and_order() {
        let red = Color32::from_rgb(200, 30, 40);
        let blue = Color32::from_rgb(30, 60, 200);
        let img = image(&[(Color32::BLACK, 64 * 40), (red, 64 * 16), (blue, 64 * 8)]);
        let p = palette(&img);
        assert!((4..=6).contains(&p.len()), "{p:?}");
        // Black covers most of the picture but must not lead.
        assert!(p[0].r() > 120, "{p:?}");
        assert!(p.iter().any(|c| c.b() > 150));
    }

    #[test]
    fn palette_pads_flat_images() {
        let p = palette(&image(&[(Color32::from_rgb(90, 90, 90), 64 * 64)]));
        assert!((4..=6).contains(&p.len()));
        assert!(palette(&egui::ColorImage::new([0, 0], vec![])).is_empty());
    }

    #[test]
    fn oklab_round_trip() {
        for c in [Color32::from_rgb(12, 200, 99), Color32::WHITE, Color32::BLACK, Color32::from_rgb(250, 5, 130)] {
            let back = from_oklab(oklab(c));
            let close = |x: u8, y: u8| (x as i32 - y as i32).abs() <= 1;
            assert!(close(back.r(), c.r()) && close(back.g(), c.g()) && close(back.b(), c.b()), "{c:?} {back:?}");
        }
    }

    #[test]
    fn ambient_tones_stay_dark_enough() {
        for c in [Color32::WHITE, Color32::from_rgb(255, 240, 0), Color32::from_rgb(0, 255, 255)] {
            let t = ambient_tone(c);
            let [l, ..] = oklab(Color32::from_rgb((t[0] * 255.0) as u8, (t[1] * 255.0) as u8, (t[2] * 255.0) as u8));
            assert!(l < 0.64, "{c:?} -> {l}");
        }
    }

    #[test]
    fn clock_format() {
        assert_eq!(clock(0.0), "0:00");
        assert_eq!(clock(61.4), "1:01");
        assert_eq!(clock(3725.0), "1:02:05");
    }
}
