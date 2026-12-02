//! Spatial audio view: a slightly tilted top-down room showing where each channel or
//! object sits and how loud it is right now.
//!
//! [`layout`] maps a channel count (plus an optional layout hint such as "7.1.4" or
//! "5.1 bed + 16 obj") to speaker positions; [`show`] draws them with a level-driven glow.

use std::f32::consts::{PI, TAU};
use std::sync::{Mutex, OnceLock};

use eframe::egui::{self, pos2, vec2, Pos2, Sense, Shape, Stroke};

/// One loudspeaker (bed channel) or audio object, in room coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Speaker {
    /// Short channel name: "FL", "LFE", "TFR", "Obj 3"...
    pub name: &'static str,
    /// -1 left .. 1 right.
    pub x: f32,
    /// -1 back .. 1 front.
    pub y: f32,
    /// 0 ear level .. 1 ceiling.
    pub z: f32,
}

/// Meter levels as the eye reads them: RMS (0..=1) to a 45 dB scale, so ordinary music at
/// -15 dBFS shows about two thirds lit and its dynamics are visible.
pub fn perceptual(levels: &[f32]) -> Vec<f32> {
    levels.iter().map(|&l| if l <= 1e-5 { 0.0 } else { ((20.0 * l.log10() + 45.0) / 45.0).clamp(0.0, 1.0) }).collect()
}

/// Object dots for formats whose objects aren't decoded (Dolby Atmos in E-AC-3 JOC: ffmpeg only
/// gives the 5.1 bed). Each object is lit from the bed speakers nearest to it, so the energy
/// moving around the bed shows on the dome. An estimate, not the stream's object positions.
pub fn spread_to_objects(speakers: &[Speaker], levels: &[f32]) -> Vec<f32> {
    let mut out = levels.to_vec();
    if levels.len() >= speakers.len() || levels.is_empty() {
        return out;
    }
    out.resize(speakers.len(), 0.0);
    for (i, s) in speakers.iter().enumerate().skip(levels.len()) {
        if !s.is_object() {
            continue;
        }
        let (mut sum, mut wsum) = (0.0f32, 0.0f32);
        for (j, b) in speakers.iter().enumerate().take(levels.len()) {
            if b.is_lfe() {
                continue;
            }
            let d2 = (s.x - b.x).powi(2) + (s.y - b.y).powi(2) + (s.z - b.z).powi(2);
            let w = (-d2 / 0.35).exp();
            sum += w * levels[j];
            wsum += w;
        }
        out[i] = if wsum > 0.0 { 0.9 * sum / wsum } else { 0.0 };
    }
    out
}

impl Speaker {
    /// The low-frequency effects channel (drawn as a small square).
    pub fn is_lfe(&self) -> bool {
        self.name.starts_with("LFE")
    }

    /// A channel beyond the bed, placed on the dome.
    pub fn is_object(&self) -> bool {
        self.name.starts_with("Obj")
    }

    /// A bed channel above ear level (TFL, TBR...).
    pub fn is_height(&self) -> bool {
        !self.is_object() && self.z > 0.0
    }
}

/// Colours for [`show`]. Everything is drawn in these, faded where it should recede.
#[derive(Clone, Copy, Debug)]
pub struct SpatialStyle {
    /// Room outline, rings, stems and quiet speakers.
    pub line: egui::Color32,
    /// Speaker dots at full level.
    pub dot: egui::Color32,
    /// The halo around loud speakers.
    pub glow: egui::Color32,
    /// Hover labels.
    pub text: egui::Color32,
}

/// A bed: main (ear-level) channels, LFE channels and height channels.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Bed {
    mains: usize,
    lfe: usize,
    tops: usize,
}

impl Bed {
    const fn new(mains: usize, lfe: usize, tops: usize) -> Self {
        Bed { mains, lfe, tops }
    }

    fn len(self) -> usize {
        self.mains + self.lfe + self.tops
    }

    /// The usual bed for a bare channel count; counts past 12 are taken to be an
    /// ADM-style 7.1.2 bed followed by objects.
    fn for_count(n: usize) -> Self {
        match n {
            0..=5 => Bed::new(n, 0, 0),
            6 => Bed::new(5, 1, 0),
            7 => Bed::new(6, 1, 0),
            8 | 9 => Bed::new(7, 1, 0),
            10 | 11 => Bed::new(5, 1, 4),
            12 => Bed::new(7, 1, 4),
            _ => Bed::new(7, 1, 2),
        }
    }
}

/// What a layout hint says: a bed (if it names one) and an object count (if it names one).
fn parse_hint(hint: &str) -> (Option<Bed>, Option<usize>) {
    let h = hint.trim().to_ascii_lowercase();
    let (bed_part, obj_part) = match h.split_once('+') {
        Some((b, o)) => (b.trim(), Some(o.trim())),
        None => (h.as_str(), None),
    };
    let objects = obj_part.and_then(|o| o.split_whitespace().next()?.parse().ok());
    let bed_part = bed_part.strip_suffix("bed").unwrap_or(bed_part).trim();
    let bed = match bed_part {
        "mono" => Some(Bed::new(1, 0, 0)),
        "stereo" => Some(Bed::new(2, 0, 0)),
        s if s.contains('.') => {
            let nums: Option<Vec<usize>> = s.split('.').map(|p| p.parse().ok()).collect();
            match nums.as_deref() {
                Some(&[m, l]) => Some(Bed::new(m, l, 0)),
                Some(&[m, l, t]) => Some(Bed::new(m, l, t)),
                _ => None,
            }
        }
        _ => None,
    };
    (bed, objects)
}

/// Radius of the height ring, relative to the ear-level ring.
const TOP_RADIUS: f32 = 0.7;

fn ear(name: &'static str, azimuth_deg: f32) -> Speaker {
    let a = azimuth_deg.to_radians();
    Speaker { name, x: a.sin(), y: a.cos(), z: 0.0 }
}

fn top(name: &'static str, azimuth_deg: f32) -> Speaker {
    let a = azimuth_deg.to_radians();
    Speaker { name, x: a.sin() * TOP_RADIUS, y: a.cos() * TOP_RADIUS, z: 1.0 }
}

/// Ear-level channels in standard (WAVE / SMPTE) order, before LFE is inserted.
fn mains(n: usize) -> Vec<Speaker> {
    let (fl, fr, fc) = (ear("FL", -30.0), ear("FR", 30.0), ear("FC", 0.0));
    match n {
        0 => vec![],
        1 => vec![ear("C", 0.0)],
        2 => vec![fl, fr],
        3 => vec![fl, fr, fc],
        4 => vec![fl, fr, ear("BL", -110.0), ear("BR", 110.0)],
        5 => vec![fl, fr, fc, ear("BL", -110.0), ear("BR", 110.0)],
        6 => vec![fl, fr, fc, ear("BC", 180.0), ear("SL", -100.0), ear("SR", 100.0)],
        7 | 8 => vec![fl, fr, fc, ear("BL", -145.0), ear("BR", 145.0), ear("SL", -90.0), ear("SR", 90.0)],
        // 9.x: seven mains plus front wides.
        _ => vec![
            fl,
            fr,
            fc,
            ear("BL", -145.0),
            ear("BR", 145.0),
            ear("SL", -90.0),
            ear("SR", 90.0),
            ear("FLW", -60.0),
            ear("FRW", 60.0),
        ],
    }
}

/// Height channels in standard order.
fn tops(n: usize) -> Vec<Speaker> {
    match n {
        0 => vec![],
        1 => vec![top("TC", 0.0)],
        2 | 3 => vec![top("TML", -90.0), top("TMR", 90.0)],
        4 | 5 => vec![top("TFL", -45.0), top("TFR", 45.0), top("TBL", -135.0), top("TBR", 135.0)],
        _ => vec![
            top("TFL", -45.0),
            top("TFR", 45.0),
            top("TML", -90.0),
            top("TMR", 90.0),
            top("TBL", -135.0),
            top("TBR", 135.0),
        ],
    }
}

/// The bed's speakers. Counts no layout covers (3 heights, 10 mains...) come back short;
/// [`layout`] fills the remainder with objects.
fn bed_speakers(bed: Bed) -> Vec<Speaker> {
    let mut out = mains(bed.mains);
    out.truncate(bed.mains);
    // LFE follows FC, or FR when there is no centre, as in WAVE channel order.
    let at = if out.iter().any(|s| s.name == "FC") { 3 } else { out.len().min(2) };
    let lfe = [("LFE", 0.28), ("LFE2", -0.28)];
    for (i, &(name, x)) in lfe.iter().take(bed.lfe).enumerate() {
        out.insert(at + i, Speaker { name, x, y: 0.82, z: 0.0 });
    }
    let mut t = tops(bed.tops);
    t.truncate(bed.tops);
    out.extend(t);
    out
}

/// "Obj 1", "Obj 2"... as static strings, each allocated once and then reused.
fn object_name(i: usize) -> &'static str {
    static NAMES: OnceLock<Mutex<Vec<&'static str>>> = OnceLock::new();
    let mut names = NAMES.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    while names.len() <= i {
        let n = names.len() + 1;
        names.push(Box::leak(format!("Obj {n}").into_boxed_str()));
    }
    names[i]
}

/// Objects spread evenly over a dome (Fibonacci spiral), clear of the ear-level ring and the apex.
fn dome(n: usize) -> impl Iterator<Item = Speaker> {
    let golden = PI * (3.0 - 5f32.sqrt());
    (0..n).map(move |k| {
        let t = (k as f32 + 0.5) / n as f32;
        let h = 0.3 + 0.55 * t;
        let r = (1.0 - h * h).sqrt() * 0.9;
        let a = k as f32 * golden;
        Speaker { name: object_name(k), x: r * a.sin(), y: r * a.cos(), z: h }
    })
}

/// Speaker positions for a channel count and an optional layout hint from the file
/// ("5.1", "7.1", "7.1.4", "5.1 bed + 16 obj", "21 ch"...).
///
/// Bed channels come in standard order (FL FR FC LFE BL BR SL SR TFL TFR TBL TBR...).
/// Channels beyond a known bed are objects ("Obj 1"...), placed on a dome so they read
/// as distinct from the bed. Without a usable hint the bed is guessed from the count
/// (6 is 5.1, 8 is 7.1, 10 is 5.1.4, 12 is 7.1.4, more than 12 is 7.1.2 plus objects).
/// A hint whose bed needs more channels than there are is ignored; with `channels == 0`
/// the hint alone decides the count.
pub fn layout(channels: usize, hint: &str) -> Vec<Speaker> {
    let (hinted, objects) = parse_hint(hint);
    let channels = match (channels, hinted) {
        (0, Some(bed)) => bed.len() + objects.unwrap_or(0),
        (n, _) => n,
    };
    let bed = hinted.filter(|b| b.len() <= channels).unwrap_or_else(|| Bed::for_count(channels));
    let mut out = bed_speakers(bed);
    let rest = channels - out.len();
    out.extend(dome(rest));
    out
}

/// Vertical squash of the floor.
const TILT: f32 = 0.5;
/// Screen lift of z = 1, relative to the ring radius.
const LIFT: f32 = 0.55;
/// Perspective strength: things scale by 1 - PERSP * y, so the front wall is farther away.
const PERSP: f32 = 0.15;
/// Half-size of the room box, relative to the ring radius.
const ROOM: f32 = 1.15;
/// Height of the room box.
const ROOM_H: f32 = 1.1;

/// Projection from room coordinates to the screen: a top-down view tilted towards the viewer.
struct View {
    centre: Pos2,
    radius: f32,
}

impl View {
    fn scale(&self, y: f32) -> f32 {
        1.0 - PERSP * y
    }

    fn at(&self, x: f32, y: f32, z: f32) -> Pos2 {
        let f = self.scale(y) * self.radius;
        pos2(self.centre.x + x * f, self.centre.y - (y * TILT + z * LIFT) * f)
    }

    /// Screen extents above and below the centre, in units of the radius.
    fn extents() -> (f32, f32) {
        let front = 1.0 - PERSP * ROOM;
        let back = 1.0 + PERSP * ROOM;
        ((ROOM * TILT + ROOM_H * LIFT) * front, ROOM * TILT * back)
    }

    fn ring(&self, r: f32, z: f32) -> Vec<Pos2> {
        (0..72).map(|i| i as f32 / 72.0 * TAU).map(|a| self.at(r * a.sin(), r * a.cos(), z)).collect()
    }
}

/// Smoothed meter state, kept in egui's temp memory per widget.
#[derive(Clone, Default)]
struct Meter {
    levels: Vec<f32>,
    time: Option<f64>,
}

/// Attack time constant (seconds).
const ATTACK: f32 = 0.012;
/// Release time constant (seconds): a level falls to ~5% within 250 ms.
const RELEASE: f32 = 0.083;

/// Moves each smoothed level towards its target (missing = 0) with one-pole smoothing,
/// exact for any step size. Returns whether anything is still moving.
fn smooth(current: &mut Vec<f32>, target: &[f32], dt: f32) -> bool {
    if current.len() < target.len() {
        current.resize(target.len(), 0.0);
    }
    let mut moving = false;
    for (i, c) in current.iter_mut().enumerate() {
        let t = target.get(i).copied().unwrap_or(0.0).clamp(0.0, 1.0);
        let tau = if t > *c { ATTACK } else { RELEASE };
        *c += (t - *c) * (1.0 - (-dt / tau).exp());
        if (t - *c).abs() > 1e-3 {
            moving = true;
        } else {
            *c = t;
        }
    }
    moving
}

/// Draws the room at the given width (height follows from it, about 0.6 × width), with
/// each speaker's dot and glow sized by `levels[i]` (0..=1; missing = 0). Static (all
/// quiet) when `levels` is empty.
///
/// Levels are smoothed over time (fast attack, ~250 ms release) independently of the
/// frame rate; a repaint is requested only while they are still settling, so the caller
/// keeps repainting during playback. Hovering a speaker shows its name.
pub fn show(ui: &mut egui::Ui, speakers: &[Speaker], levels: &[f32], style: &SpatialStyle, width: f32) {
    let width = width.max(80.0);
    let radius = width / (2.0 * ROOM * (1.0 + PERSP * ROOM) + 0.12);
    let (up, down) = View::extents();
    let pad = 6.0;
    let (rect, response) =
        ui.allocate_exact_size(vec2(width, (up + down) * radius + 2.0 * pad), Sense::hover());

    // Smooth the levels.
    let now = ui.input(|i| i.time);
    let id = response.id.with("spatial-meter");
    let mut meter: Meter = ui.data(|d| d.get_temp(id)).unwrap_or_default();
    let dt = meter.time.map_or(1.0, |t| (now - t) as f32).clamp(0.0, 1.0);
    meter.time = Some(now);
    meter.levels.truncate(speakers.len());
    let levels = spread_to_objects(speakers, levels);
    if smooth(&mut meter.levels, &levels[..levels.len().min(speakers.len())], dt) {
        ui.ctx().request_repaint();
    }

    if ui.is_rect_visible(rect) {
        let view = View { centre: pos2(rect.center().x, rect.top() + pad + up * radius), radius };
        paint(ui, rect, &view, speakers, &meter.levels, style, response.hover_pos());
    }
    ui.data_mut(|d| d.insert_temp(id, meter));
}

fn paint(
    ui: &egui::Ui,
    rect: egui::Rect,
    view: &View,
    speakers: &[Speaker],
    levels: &[f32],
    style: &SpatialStyle,
    hover: Option<Pos2>,
) {
    let painter = ui.painter_at(rect);
    let px = (view.radius / 100.0).clamp(0.7, 1.5);
    let hair = |alpha: f32| Stroke::new(1.0, style.line.gamma_multiply(alpha));

    // Room: the floor, and the front wall as a faint backdrop (the near walls are left
    // open so they never cross the speakers).
    let c = |x: f32, y: f32, z: f32| view.at(x * ROOM, y * ROOM, z);
    let floor = vec![c(-1.0, 1.0, 0.0), c(1.0, 1.0, 0.0), c(1.0, -1.0, 0.0), c(-1.0, -1.0, 0.0)];
    let wall = vec![c(-1.0, 1.0, 0.0), c(-1.0, 1.0, ROOM_H), c(1.0, 1.0, ROOM_H), c(1.0, 1.0, 0.0)];
    painter.add(Shape::convex_polygon(wall.clone(), style.line.gamma_multiply(0.03), Stroke::NONE));
    painter.add(Shape::line(wall, hair(0.2)));
    painter.add(Shape::convex_polygon(floor.clone(), style.line.gamma_multiply(0.06), Stroke::NONE));
    painter.add(Shape::closed_line(floor, hair(0.5)));
    // Axes through the listener, then the rings.
    painter.line_segment([c(0.0, 1.0, 0.0), c(0.0, -1.0, 0.0)], hair(0.14));
    painter.line_segment([c(-1.0, 0.0, 0.0), c(1.0, 0.0, 0.0)], hair(0.14));
    painter.add(Shape::closed_line(view.ring(1.0, 0.0), hair(0.4)));
    if speakers.iter().any(Speaker::is_height) {
        painter.add(Shape::closed_line(view.ring(TOP_RADIUS, 1.0), hair(0.22)));
    }

    // Stems from the floor up to each height speaker.
    for s in speakers.iter().filter(|s| s.is_height()) {
        let foot = view.at(s.x, s.y, 0.0);
        painter.line_segment([foot, view.at(s.x, s.y, s.z)], hair(0.35));
        painter.circle_filled(foot, 1.2 * px, style.line.gamma_multiply(0.4));
    }

    // Front to back so nearer speakers overlap farther ones; the listener sits at y = 0.
    let mut order: Vec<usize> = (0..speakers.len()).collect();
    order.sort_by(|&a, &b| speakers[b].y.total_cmp(&speakers[a].y));
    let head_at = order.iter().position(|&i| speakers[i].y < 0.0).unwrap_or(order.len());

    let mut hovered: Option<(usize, Pos2, f32)> = None;
    for (k, &i) in order.iter().enumerate() {
        if k == head_at {
            draw_head(&painter, view, style, px);
        }
        let s = &speakers[i];
        let p = view.at(s.x, s.y, s.z);
        let l = levels.get(i).copied().unwrap_or(0.0);
        let (base, fade) = if s.is_object() {
            (1.9, 0.8)
        } else if s.is_height() {
            (2.6, 0.75)
        } else {
            (3.2, 1.0)
        };
        let r = base * px * view.scale(s.y);

        // Glow: stacked translucent discs give a soft falloff.
        if l > 0.002 {
            const LAYERS: usize = 6;
            let reach = r * (2.0 + 6.0 * l);
            for n in (1..=LAYERS).rev() {
                let t = n as f32 / LAYERS as f32;
                painter.circle_filled(p, r + (reach - r) * t, style.glow.gamma_multiply(0.07 * l * fade));
            }
        }
        let colour = style.line.lerp_to_gamma(style.dot, (0.3 + 0.7 * l) * fade);
        let size = r * (1.0 + 0.4 * l);
        if s.is_lfe() {
            let rect = egui::Rect::from_center_size(p, egui::Vec2::splat(1.8 * size));
            painter.rect_filled(rect, 1.0, colour);
        } else if s.is_object() {
            painter.circle(p, size, colour.gamma_multiply(0.5 + 0.5 * l), Stroke::new(0.8, colour));
        } else {
            painter.circle_filled(p, size, colour);
        }

        if let Some(h) = hover {
            let d = h.distance(p);
            if d < 9.0 * px && hovered.is_none_or(|(_, _, best)| d < best) {
                hovered = Some((i, p, d));
            }
        }
    }
    if head_at == order.len() {
        draw_head(&painter, view, style, px);
    }

    if let Some((i, p, _)) = hovered {
        painter.circle_stroke(p, 6.0 * px, Stroke::new(1.0, style.text.gamma_multiply(0.7)));
        let font = egui::TextStyle::Small.resolve(ui.style());
        let galley = painter.layout_no_wrap(speakers[i].name.to_owned(), font, style.text);
        let size = galley.size();
        let mut at = p - vec2(size.x / 2.0, size.y + 8.0 * px);
        at.x = at.x.clamp(rect.left() + 2.0, rect.right() - size.x - 2.0);
        at.y = at.y.max(rect.top());
        painter.galley(at, galley, style.text);
    }
}

/// The listener: a head outline with a small nose pointing to the front.
fn draw_head(painter: &egui::Painter, view: &View, style: &SpatialStyle, px: f32) {
    let centre = view.at(0.0, 0.0, 0.0);
    let r = 5.5 * px;
    let colour = style.line.lerp_to_gamma(style.dot, 0.35);
    painter.circle_stroke(centre, r, Stroke::new(1.0, colour));
    let tip = centre - vec2(0.0, r + 3.0 * px);
    let base = centre - vec2(0.0, r - 0.5);
    painter.add(Shape::convex_polygon(
        vec![base - vec2(2.5 * px, 0.0), tip, base + vec2(2.5 * px, 0.0)],
        colour,
        Stroke::NONE,
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(v: &[Speaker]) -> Vec<&'static str> {
        v.iter().map(|s| s.name).collect()
    }

    fn in_range(v: &[Speaker]) {
        for s in v {
            assert!((-1.0..=1.0).contains(&s.x), "{s:?}");
            assert!((-1.0..=1.0).contains(&s.y), "{s:?}");
            assert!((0.0..=1.0).contains(&s.z), "{s:?}");
        }
    }

    #[test]
    fn stereo() {
        let v = layout(2, "stereo");
        assert_eq!(names(&v), ["FL", "FR"]);
        assert!(v[0].x < 0.0 && v[1].x > 0.0 && v[0].y > 0.0);
        assert_eq!(layout(2, ""), v);
    }

    #[test]
    fn five_one() {
        let v = layout(6, "5.1");
        assert_eq!(names(&v), ["FL", "FR", "FC", "LFE", "BL", "BR"]);
        assert!(v[3].is_lfe() && v[4].y < 0.0);
        assert_eq!(layout(6, ""), v);
        in_range(&v);
    }

    #[test]
    fn seven_one() {
        let v = layout(8, "");
        assert_eq!(names(&v), ["FL", "FR", "FC", "LFE", "BL", "BR", "SL", "SR"]);
        assert_eq!(layout(8, "7.1"), v);
        in_range(&v);
    }

    #[test]
    fn seven_one_four() {
        let v = layout(12, "7.1.4");
        assert_eq!(names(&v), ["FL", "FR", "FC", "LFE", "BL", "BR", "SL", "SR", "TFL", "TFR", "TBL", "TBR"]);
        assert!(v[8..].iter().all(|s| s.is_height() && s.z == 1.0));
        assert_eq!(layout(12, ""), v);
        in_range(&v);
    }

    #[test]
    fn twenty_one_channels_are_bed_plus_objects() {
        let v = layout(21, "21 ch");
        assert_eq!(v.len(), 21);
        assert_eq!(names(&v[..10]), ["FL", "FR", "FC", "LFE", "BL", "BR", "SL", "SR", "TML", "TMR"]);
        assert!(v[10..].iter().all(Speaker::is_object));
        assert_eq!(v[10].name, "Obj 1");
        assert_eq!(v[20].name, "Obj 11");
        in_range(&v);
    }

    #[test]
    fn atmos_bed_and_objects() {
        let v = layout(22, "5.1 bed + 16 obj");
        assert_eq!(v.len(), 22);
        assert_eq!(names(&v[..6]), ["FL", "FR", "FC", "LFE", "BL", "BR"]);
        let objs = &v[6..];
        assert!(objs.iter().all(|s| s.is_object() && s.z > 0.2 && !s.is_height()));
        let mut n = names(objs);
        n.dedup();
        assert_eq!(n.len(), 16);
        // Spread out: no two objects on top of each other.
        for (i, a) in objs.iter().enumerate() {
            for b in &objs[i + 1..] {
                let d = ((a.x - b.x).powi(2) + (a.y - b.y).powi(2) + (a.z - b.z).powi(2)).sqrt();
                assert!(d > 0.15, "{a:?} {b:?}");
            }
        }
        in_range(&v);
        // The hint alone gives the count.
        assert_eq!(layout(0, "5.1 bed + 16 obj"), v);
    }

    #[test]
    fn odd_cases() {
        assert_eq!(names(&layout(1, "mono")), ["C"]);
        assert_eq!(names(&layout(2, "7.1.4")), ["FL", "FR"]);
        assert_eq!(names(&layout(10, "7.1.2")), ["FL", "FR", "FC", "LFE", "BL", "BR", "SL", "SR", "TML", "TMR"]);
        assert_eq!(names(&layout(10, "")), ["FL", "FR", "FC", "LFE", "BL", "BR", "TFL", "TFR", "TBL", "TBR"]);
        assert_eq!(names(&layout(3, "2.1")), ["FL", "FR", "LFE"]);
        assert_eq!(names(&layout(8, "5.1")[6..]), ["Obj 1", "Obj 2"]);
        assert_eq!(layout(16, "9.1.6").len(), 16);
        assert!(layout(16, "9.1.6").iter().all(|s| !s.is_object()));
        assert!(layout(0, "").is_empty());
    }

    #[test]
    fn smoothing_is_frame_rate_independent() {
        let run = |steps: usize| {
            let mut c = vec![1.0];
            for _ in 0..steps {
                smooth(&mut c, &[0.0], 0.25 / steps as f32);
            }
            c[0]
        };
        let (a, b) = (run(15), run(240));
        assert!((a - b).abs() < 1e-3, "{a} {b}");
        assert!(a < 0.06, "{a}");
        let mut c = vec![0.0];
        smooth(&mut c, &[1.0], 0.05);
        assert!(c[0] > 0.95);
    }
}
