//! Room view: a full-window 3D picture of a spatial-audio layout that the user can orbit.
//!
//! The listener sits at the centre of a room drawn as a floor grid and faint far walls.
//! Ear-level speakers stand on the ear-level ring, height speakers hang from the ceiling
//! plane, objects float on a dome above, and the LFE sits on the floor. Each one is a small
//! shaded sphere whose size and glow follow its live level. Drag to look around (with a
//! little inertia), scroll or pinch to zoom, double-click to reset; when left alone the room
//! turns slowly. Esc or the close button in the top-right corner close it.

use std::f32::consts::{PI, TAU};

use eframe::egui::{self, pos2, vec2, Color32, CursorIcon, Mesh, Pos2, Rect, Sense, Shape, Stroke};

use crate::spatial::Speaker;

/// Colours for [`show`]. Everything is drawn in these, faded with distance.
#[derive(Clone, Copy, Debug)]
pub struct Style {
    /// Room lines, grid, stems and quiet speakers.
    pub line: Color32,
    /// Speakers at full level.
    pub dot: Color32,
    /// The halo around loud speakers.
    pub glow: Color32,
    /// Labels, the legend and the close button.
    pub text: Color32,
    /// Fill behind the room.
    pub background: Color32,
}

/// Camera and smoothing state for [`show`]; keep one per open view.
#[derive(Clone, Debug)]
pub struct View {
    /// Camera angle around the listener (radians; 0 is behind, looking to the front).
    yaw: f32,
    /// Camera elevation (radians above the ear-level plane).
    pitch: f32,
    /// Camera distance, easing towards `zoom`.
    distance: f32,
    zoom: f32,
    /// Orbit velocity after a drag (yaw, pitch; radians per second).
    spin: [f32; 2],
    /// Idle auto-rotation speed, ramped in and out.
    drift: f32,
    /// Easing back to the default camera after a double-click.
    resetting: bool,
    /// When the pointer last moved during a drag, and when the user last touched the view.
    moved_at: f64,
    touched_at: f64,
    /// Smoothed speaker levels.
    levels: Vec<f32>,
    time: Option<f64>,
}

impl Default for View {
    fn default() -> Self {
        View {
            yaw: YAW,
            pitch: PITCH,
            distance: DISTANCE,
            zoom: DISTANCE,
            spin: [0.0; 2],
            drift: 0.0,
            resetting: false,
            moved_at: 0.0,
            touched_at: 0.0,
            levels: Vec::new(),
            time: None,
        }
    }
}

impl View {
    /// Points the camera: `yaw` around the listener (0 = from behind, positive = from the
    /// right), `pitch` above the ear-level plane, both in radians. The pitch is clamped to
    /// the range the user can drag to.
    pub fn look(&mut self, yaw: f32, pitch: f32) {
        self.yaw = wrap(yaw);
        self.pitch = pitch.clamp(PITCH_MIN, PITCH_MAX);
        self.spin = [0.0; 2];
        self.resetting = false;
    }
}

// Room geometry, in units of the ear-level ring radius (x right, y front, z up; ear level is z = 0).
/// Half the width and depth of the room.
const ROOM: f32 = 1.25;
/// The floor, below ear level.
const FLOOR: f32 = -0.5;
/// The ceiling plane; height speakers (z = 1) sit on it and objects scale with it.
const CEILING: f32 = 0.95;
/// Radius of the height-speaker ring on the ceiling (matches the layout's).
const TOP_RING: f32 = 0.7;
/// What the camera orbits: a little above ear level so the room sits in the middle.
const TARGET: V3 = [0.0, 0.0, 0.1];

// Camera.
const YAW: f32 = -0.6;
const PITCH: f32 = 0.48;
const DISTANCE: f32 = 5.0;
const DISTANCE_MIN: f32 = 3.2;
const DISTANCE_MAX: f32 = 11.0;
const PITCH_MIN: f32 = 0.02;
const PITCH_MAX: f32 = 1.45;
/// Vertical field of view (radians), measured across the shorter side of the view.
const FOV: f32 = 0.78;
/// Radians per point dragged.
const DRAG_YAW: f32 = 0.008;
const DRAG_PITCH: f32 = 0.006;
/// Inertia: how fast a flick's spin dies away (1/s).
const SPIN_DECAY: f32 = 5.0;
/// Fastest spin a flick can start (rad/s).
const SPIN_MAX: f32 = 6.0;
/// Seconds without input before the room starts turning by itself, and its speed (rad/s).
const IDLE: f64 = 4.0;
const DRIFT: f32 = 0.07;

// Level smoothing, as in the small spatial view.
/// Attack time constant (seconds).
const ATTACK: f32 = 0.012;
/// Release time constant (seconds): a level falls to ~5% within 250 ms.
const RELEASE: f32 = 0.083;

/// Leave the macOS window buttons alone.
const TRAFFIC_LIGHTS: egui::Vec2 = vec2(78.0, 30.0);

type V3 = [f32; 3];

fn sub(a: V3, b: V3) -> V3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn dot(a: V3, b: V3) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: V3, b: V3) -> V3 {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}

fn normalize(a: V3) -> V3 {
    let l = dot(a, a).sqrt().max(1e-6);
    [a[0] / l, a[1] / l, a[2] / l]
}

/// An angle in -π..π.
fn wrap(a: f32) -> f32 {
    (a + PI).rem_euclid(TAU) - PI
}

/// The fraction of the way an exponential ease with time constant `tau` covers in `dt`.
fn ease(dt: f32, tau: f32) -> f32 {
    1.0 - (-dt / tau).exp()
}

/// Where a speaker sits in the room.
fn place(s: &Speaker) -> V3 {
    if s.is_lfe() {
        [s.x, s.y, FLOOR]
    } else {
        [s.x, s.y, s.z * CEILING]
    }
}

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
        *c += (t - *c) * ease(dt, tau);
        if (t - *c).abs() > 1e-3 {
            moving = true;
        } else {
            *c = t;
        }
    }
    moving
}

/// A point on screen with its distance from the camera and pixels per room unit there.
#[derive(Clone, Copy)]
struct Proj {
    pos: Pos2,
    depth: f32,
    scale: f32,
}

/// A perspective camera orbiting `TARGET`.
struct Camera {
    eye: V3,
    forward: V3,
    right: V3,
    up: V3,
    focal: f32,
    centre: Pos2,
    distance: f32,
}

impl Camera {
    fn new(yaw: f32, pitch: f32, distance: f32, rect: Rect) -> Self {
        let back = [yaw.sin() * pitch.cos(), -yaw.cos() * pitch.cos(), pitch.sin()];
        let eye = [TARGET[0] + back[0] * distance, TARGET[1] + back[1] * distance, TARGET[2] + back[2] * distance];
        let forward = [-back[0], -back[1], -back[2]];
        let right = normalize(cross(forward, [0.0, 0.0, 1.0]));
        let up = cross(right, forward);
        let focal = 0.5 * rect.width().min(rect.height()) / (FOV / 2.0).tan();
        // A little above the middle, so the legend has room below.
        let centre = rect.center() - vec2(0.0, 10.0);
        Camera { eye, forward, right, up, focal, centre, distance }
    }

    /// Screen position of a room point; `None` when it is (nearly) behind the camera.
    fn project(&self, p: V3) -> Option<Proj> {
        let d = sub(p, self.eye);
        let depth = dot(d, self.forward);
        if depth < 0.1 {
            return None;
        }
        let scale = self.focal / depth;
        Some(Proj { pos: self.centre + vec2(dot(d, self.right) * scale, -dot(d, self.up) * scale), depth, scale })
    }

    /// Depth cue: 1 in front of the listener, falling to 0.4 at the back of the room.
    fn fade(&self, depth: f32) -> f32 {
        let t = ((depth - (self.distance - 1.6)) / 3.2).clamp(0.0, 1.0);
        1.0 - 0.6 * t
    }
}

/// A light colour: added to what is below in a dark theme (so overlapping halos brighten),
/// blended normally in a light one.
fn light(c: Color32, a: f32, additive: bool) -> Color32 {
    let a = a.clamp(0.0, 1.0);
    if additive {
        let [r, g, b, _] = c.to_array();
        let m = |v: u8| (v as f32 * a).round() as u8;
        Color32::from_rgba_premultiplied(m(r), m(g), m(b), 0)
    } else {
        c.gamma_multiply(a)
    }
}

/// A radial gradient as a triangle fan: `rings[0]` is the centre (its radius is ignored),
/// each further ring a circle around its own centre.
fn fan(rings: &[(Pos2, f32, Color32)]) -> Mesh {
    const N: u32 = 40;
    let mut mesh = Mesh::default();
    let (c, _, col) = rings[0];
    mesh.colored_vertex(c, col);
    for &(c, r, col) in &rings[1..] {
        for k in 0..N {
            let a = k as f32 / N as f32 * TAU;
            mesh.colored_vertex(c + vec2(a.cos(), a.sin()) * r, col);
        }
    }
    for k in 0..N {
        mesh.add_triangle(0, 1 + k, 1 + (k + 1) % N);
    }
    for ring in 1..rings.len() as u32 - 1 {
        let (inner, outer) = (1 + (ring - 1) * N, 1 + ring * N);
        for k in 0..N {
            let k2 = (k + 1) % N;
            mesh.add_triangle(inner + k, outer + k, outer + k2);
            mesh.add_triangle(inner + k, outer + k2, inner + k2);
        }
    }
    mesh
}

/// A soft halo around `c` reaching `r` points.
fn halo(c: Pos2, r: f32, colour: Color32, a: f32, additive: bool) -> Shape {
    Shape::mesh(fan(&[
        (c, 0.0, light(colour, a, additive)),
        (c, r * 0.3, light(colour, a * 0.55, additive)),
        (c, r * 0.62, light(colour, a * 0.16, additive)),
        (c, r, light(colour, 0.0, additive)),
    ]))
}

/// A lit sphere: an antialiased rim with a gradient towards a highlight up and to the left.
fn sphere(painter: &egui::Painter, c: Pos2, r: f32, body: Color32, rim: Color32, highlight: Color32) {
    painter.circle_filled(c, r, rim);
    let hl = c + vec2(-0.32, -0.36) * r;
    painter.add(Shape::mesh(fan(&[(hl, 0.0, highlight), (c + (hl - c) * 0.5, r * 0.55, body), (c, r * 0.92, rim)])));
}

/// "21 ch · 7.1.2 bed + 11 objects", "12 ch · 7.1.4", "6 ch · 5.1": how many channels a
/// layout has and how they split into a bed and objects.
pub fn summary(speakers: &[Speaker]) -> String {
    let lfe = speakers.iter().filter(|s| s.is_lfe()).count();
    let objects = speakers.iter().filter(|s| s.is_object()).count();
    let tops = speakers.iter().filter(|s| s.is_height()).count();
    let mains = speakers.len() - lfe - objects - tops;
    let mut bed = format!("{mains}.{lfe}");
    if tops > 0 {
        bed += &format!(".{tops}");
    }
    let n = speakers.len();
    match objects {
        0 => format!("{n} ch · {bed}"),
        1 => format!("{n} ch · {bed} bed + 1 object"),
        o => format!("{n} ch · {bed} bed + {o} objects"),
    }
}

/// Draws the room into `ui`'s whole rect: `speakers` (from
/// [`crate::spatial::layout`]) lit by `levels` (0..=1 per speaker, missing = 0), with
/// `title` and the layout in a small legend at the bottom.
///
/// Levels are smoothed (fast attack, ~250 ms release) and the camera eases, both
/// independently of the frame rate; a repaint is requested only while something moves, so
/// the caller keeps repainting during playback. Returns true when the user closes the view
/// (Esc or the close button).
pub fn show(
    ui: &mut egui::Ui,
    view: &mut View,
    speakers: &[Speaker],
    levels: &[f32],
    title: &str,
    style: &Style,
) -> bool {
    let rect = ui.max_rect();
    let response = ui.allocate_rect(rect, Sense::click_and_drag());
    let (now, focused) = ui.input(|i| (i.time, i.focused));
    let dt = view.time.map_or(0.0, |t| (now - t) as f32).clamp(0.0, 0.1);
    view.time = Some(now);

    let mut closed = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
    let moving = view.step(Gesture::read(ui, &response), now, dt, focused);

    view.levels.truncate(speakers.len());
    let levels = crate::spatial::spread_to_objects(speakers, levels);
    let levels_moving = smooth(&mut view.levels, &levels[..levels.len().min(speakers.len())], dt);
    if moving || levels_moving {
        ui.ctx().request_repaint();
    } else if focused {
        // Wake up when the idle drift is due.
        let wait = (view.touched_at + IDLE - now).max(0.0);
        ui.ctx().request_repaint_after(std::time::Duration::from_secs_f64(wait + 0.01));
    }

    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 0.0, style.background);
    let cam = Camera::new(view.yaw, view.pitch, view.distance, rect);
    let additive = style.background.r() as u16 + style.background.g() as u16 + style.background.b() as u16 <= 3 * 128;
    draw_room(&painter, &cam, speakers, style);
    let hovered = draw_speakers(&painter, &cam, speakers, &view.levels, style, additive, response.hover_pos());

    if let Some((i, p, r)) = hovered {
        label(&painter, rect, p, r, speakers[i].name, style);
    }
    if response.dragged() {
        ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
    } else if response.hovered() && hovered.is_none() {
        ui.ctx().set_cursor_icon(CursorIcon::Grab);
    }

    legend(&painter, rect, title, speakers, style);
    closed |= close_button(ui, response.id.with("close"), rect, style);
    closed
}

/// One frame's worth of camera input.
#[derive(Clone, Copy, Debug)]
struct Gesture {
    /// Pointer movement this frame while dragging the view.
    drag: Option<egui::Vec2>,
    /// A drag ended this frame.
    released: bool,
    double_click: bool,
    /// Scroll (points, positive = away from the user) and pinch (multiplicative) over the view.
    scroll: f32,
    pinch: f32,
}

impl Gesture {
    fn read(ui: &egui::Ui, response: &egui::Response) -> Self {
        let (scroll, pinch) =
            if response.hovered() { ui.input(|i| (i.smooth_scroll_delta.y, i.zoom_delta())) } else { (0.0, 1.0) };
        Gesture {
            drag: response.dragged().then(|| response.drag_delta()),
            released: response.drag_stopped(),
            double_click: response.double_clicked(),
            scroll,
            pinch,
        }
    }
}

impl View {
    /// Applies drag, inertia, zoom, reset and idle drift for a frame `dt` seconds long ending
    /// at `now`. Returns whether the camera is (or is about to be) moving.
    fn step(&mut self, g: Gesture, now: f64, dt: f32, focused: bool) -> bool {
        let mut touched = g.drag.is_some();
        if g.double_click {
            self.resetting = true;
            self.spin = [0.0; 2];
            touched = true;
        }
        if let Some(d) = g.drag {
            let step = [-d.x * DRAG_YAW, d.y * DRAG_PITCH];
            self.yaw = wrap(self.yaw + step[0]);
            self.pitch = (self.pitch + step[1]).clamp(PITCH_MIN, PITCH_MAX);
            if dt > 0.0 {
                // Follow the pointer's speed over the last few frames, for the flick.
                let k = ease(dt, 0.04);
                for (s, d) in self.spin.iter_mut().zip(step) {
                    *s = (*s + (d / dt - *s) * k).clamp(-SPIN_MAX, SPIN_MAX);
                }
            }
            if d != egui::Vec2::ZERO {
                self.moved_at = now;
                self.resetting = false;
            }
        } else {
            if g.released && now - self.moved_at > 0.08 {
                // Held still before letting go: no flick.
                self.spin = [0.0; 2];
            }
            self.yaw = wrap(self.yaw + self.spin[0] * dt);
            self.pitch = (self.pitch + self.spin[1] * dt).clamp(PITCH_MIN, PITCH_MAX);
            let decay = (-SPIN_DECAY * dt).exp();
            for s in &mut self.spin {
                *s *= decay;
                if s.abs() < 1e-3 {
                    *s = 0.0;
                }
            }
        }

        if g.scroll != 0.0 || g.pinch != 1.0 {
            self.zoom = (self.zoom * (-g.scroll * 0.0025).exp() / g.pinch).clamp(DISTANCE_MIN, DISTANCE_MAX);
            self.resetting = false;
            touched = true;
        }

        if self.resetting {
            let k = ease(dt, 0.12);
            self.yaw = wrap(self.yaw + wrap(YAW - self.yaw) * k);
            self.pitch += (PITCH - self.pitch) * k;
            self.zoom = DISTANCE;
            if wrap(YAW - self.yaw).abs() < 1e-3
                && (PITCH - self.pitch).abs() < 1e-3
                && (DISTANCE - self.distance).abs() < 1e-3
            {
                self.look(YAW, PITCH);
                self.distance = DISTANCE;
            }
        }
        if (self.zoom - self.distance).abs() > 1e-3 {
            self.distance += (self.zoom - self.distance) * ease(dt, 0.08);
        } else {
            self.distance = self.zoom;
        }

        // Left alone (and in front), the room starts turning slowly; any input stops it at once.
        let idle = focused && now - self.touched_at > IDLE;
        if touched {
            self.touched_at = now;
            self.drift = 0.0;
        } else if idle {
            self.drift += (DRIFT - self.drift) * ease(dt, 1.5);
        } else {
            self.drift *= (-dt / 0.3).exp();
            if self.drift < 1e-4 {
                self.drift = 0.0;
            }
        }
        self.yaw = wrap(self.yaw + self.drift * dt);

        g.drag.is_some()
            || self.spin != [0.0; 2]
            || self.resetting
            || self.distance != self.zoom
            || self.drift > 0.0
            || idle
    }
}

/// A room line from `a` to `b`, cut into pieces so it fades with depth.
fn line(painter: &egui::Painter, cam: &Camera, a: V3, b: V3, colour: Color32, alpha: f32) {
    const PIECES: usize = 8;
    let at = |t: f32| [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t, a[2] + (b[2] - a[2]) * t];
    let mut prev = cam.project(a);
    for k in 1..=PIECES {
        let next = cam.project(at(k as f32 / PIECES as f32));
        if let (Some(p), Some(q)) = (prev, next) {
            let f = cam.fade((p.depth + q.depth) / 2.0);
            painter.line_segment([p.pos, q.pos], Stroke::new(1.0, colour.gamma_multiply(alpha * f)));
        }
        prev = next;
    }
}

/// A horizontal circle around the room's vertical axis.
fn ring(painter: &egui::Painter, cam: &Camera, r: f32, z: f32, colour: Color32, alpha: f32) {
    const N: usize = 96;
    let pts: Vec<Option<Proj>> =
        (0..=N).map(|k| k as f32 / N as f32 * TAU).map(|a| cam.project([r * a.sin(), r * a.cos(), z])).collect();
    for w in pts.windows(2) {
        if let (Some(p), Some(q)) = (w[0], w[1]) {
            let f = cam.fade((p.depth + q.depth) / 2.0);
            painter.line_segment([p.pos, q.pos], Stroke::new(1.0, colour.gamma_multiply(alpha * f)));
        }
    }
}

/// Floor, grid, the walls behind the listener as seen from the camera, ceiling outline and rings.
fn draw_room(painter: &egui::Painter, cam: &Camera, speakers: &[Speaker], style: &Style) {
    let c = style.line;
    let corner = |sx: f32, sy: f32, z: f32| [sx * ROOM, sy * ROOM, z];

    // Walls the camera looks at from inside the room; the near ones are left open.
    let walls: [(V3, [(f32, f32); 2]); 4] = [
        ([0.0, 1.0, 0.0], [(-1.0, 1.0), (1.0, 1.0)]),
        ([0.0, -1.0, 0.0], [(1.0, -1.0), (-1.0, -1.0)]),
        ([-1.0, 0.0, 0.0], [(-1.0, -1.0), (-1.0, 1.0)]),
        ([1.0, 0.0, 0.0], [(1.0, 1.0), (1.0, -1.0)]),
    ];
    let mut far_corners: Vec<(f32, f32)> = Vec::new();
    for (normal, [(ax, ay), (bx, by)]) in walls {
        if dot(normal, cam.eye) >= ROOM {
            continue;
        }
        let quad = [corner(ax, ay, FLOOR), corner(bx, by, FLOOR), corner(bx, by, CEILING), corner(ax, ay, CEILING)];
        let pts: Option<Vec<Pos2>> = quad.iter().map(|&p| cam.project(p).map(|p| p.pos)).collect();
        if let Some(pts) = pts {
            let depth =
                cam.project([(ax + bx) / 2.0 * ROOM, (ay + by) / 2.0 * ROOM, 0.0]).map_or(1.0, |p| cam.fade(p.depth));
            painter.add(Shape::convex_polygon(pts, c.gamma_multiply(0.035 * depth), Stroke::NONE));
        }
        line(painter, cam, quad[2], quad[3], c, 0.22);
        for p in [(ax, ay), (bx, by)] {
            if !far_corners.contains(&p) {
                far_corners.push(p);
            }
        }
    }
    for (x, y) in far_corners {
        line(painter, cam, corner(x, y, FLOOR), corner(x, y, CEILING), c, 0.18);
    }

    // Floor: a faint fill, a grid and the outline.
    let floor =
        [corner(-1.0, -1.0, FLOOR), corner(1.0, -1.0, FLOOR), corner(1.0, 1.0, FLOOR), corner(-1.0, 1.0, FLOOR)];
    if let Some(pts) = floor.iter().map(|&p| cam.project(p).map(|p| p.pos)).collect::<Option<Vec<_>>>() {
        painter.add(Shape::convex_polygon(pts, c.gamma_multiply(0.05), Stroke::NONE));
    }
    const CELLS: i32 = 10;
    for k in 1..CELLS {
        let t = -1.0 + 2.0 * k as f32 / CELLS as f32;
        line(painter, cam, corner(t, -1.0, FLOOR), corner(t, 1.0, FLOOR), c, 0.13);
        line(painter, cam, corner(-1.0, t, FLOOR), corner(1.0, t, FLOOR), c, 0.13);
    }
    for k in 0..4 {
        line(painter, cam, floor[k], floor[(k + 1) % 4], c, 0.4);
    }
    // Ceiling outline.
    let ceiling = floor.map(|p| [p[0], p[1], CEILING]);
    for k in 0..4 {
        line(painter, cam, ceiling[k], ceiling[(k + 1) % 4], c, 0.1);
    }

    // The ear-level ring the bed stands on, and the ring the height speakers hang from.
    ring(painter, cam, 1.0, 0.0, c, 0.3);
    if speakers.iter().any(Speaker::is_height) {
        ring(painter, cam, TOP_RING, CEILING, c, 0.2);
    }
    if speakers.iter().any(Speaker::is_object) {
        // A hint of the dome the objects sit on.
        for h in [0.35, 0.65f32] {
            ring(painter, cam, (1.0 - h * h).sqrt() * 0.9, h * CEILING, c, 0.08);
        }
    }

    // Each speaker's (and the listener's) spot on the floor, with a stem up to it.
    // Objects get the faintest stems so a full dome doesn't turn into a forest.
    let mut stems: Vec<(V3, f32)> = speakers
        .iter()
        .filter(|s| !s.is_lfe())
        .map(|s| {
            (
                place(s),
                if s.is_object() {
                    0.1
                } else if s.is_height() {
                    0.16
                } else {
                    0.24
                },
            )
        })
        .collect();
    stems.push(([0.0, 0.0, 0.0], 0.24));
    for (p, alpha) in stems {
        let foot = [p[0], p[1], FLOOR];
        line(painter, cam, foot, p, c, alpha);
        if let Some(f) = cam.project(foot) {
            spot(painter, cam, foot, 0.028, c.gamma_multiply(alpha * 1.3 * cam.fade(f.depth)));
        }
    }
}

/// A flat disc lying on the floor.
fn spot(painter: &egui::Painter, cam: &Camera, at: V3, r: f32, colour: Color32) {
    let pts: Option<Vec<Pos2>> = (0..20)
        .map(|k| k as f32 / 20.0 * TAU)
        .map(|a| cam.project([at[0] + r * a.cos(), at[1] + r * a.sin(), at[2]]).map(|p| p.pos))
        .collect();
    if let Some(pts) = pts {
        painter.add(Shape::convex_polygon(pts, colour, Stroke::NONE));
    }
}

enum Item {
    Speaker(usize),
    Head,
}

/// Speakers and the listener, far to near. Returns the hovered speaker, its screen position
/// and radius.
fn draw_speakers(
    painter: &egui::Painter,
    cam: &Camera,
    speakers: &[Speaker],
    levels: &[f32],
    style: &Style,
    additive: bool,
    hover: Option<Pos2>,
) -> Option<(usize, Pos2, f32)> {
    let mut items: Vec<(f32, Item, Proj)> = speakers
        .iter()
        .enumerate()
        .filter_map(|(i, s)| Some((0.0, Item::Speaker(i), cam.project(place(s))?)))
        .collect();
    if let Some(p) = cam.project([0.0, 0.0, 0.0]) {
        items.push((0.0, Item::Head, p));
    }
    for it in &mut items {
        it.0 = it.2.depth;
    }
    items.sort_by(|a, b| b.0.total_cmp(&a.0));

    let mut hovered: Option<(usize, Pos2, f32, f32)> = None;
    for (_, item, p) in items {
        let fade = cam.fade(p.depth);
        let i = match item {
            Item::Head => {
                draw_head(painter, cam, style);
                continue;
            }
            Item::Speaker(i) => i,
        };
        let s = &speakers[i];
        let l = levels.get(i).copied().unwrap_or(0.0);
        let r = if s.is_lfe() {
            draw_lfe(painter, cam, place(s), l, fade, style, additive)
        } else {
            let base = if s.is_object() {
                0.036
            } else if s.is_height() {
                0.048
            } else {
                0.054
            };
            let r = (base * (0.85 + 0.6 * l) * p.scale).max(2.0);
            if l > 0.002 {
                painter.add(halo(p.pos, (r * (2.2 + 4.5 * l)).min(r + 70.0), style.glow, 0.75 * l * fade, additive));
            }
            let lit = (0.08 + 0.92 * l) * if s.is_object() { 0.85 } else { 1.0 };
            let body = style.line.lerp_to_gamma(style.dot, lit).gamma_multiply(fade);
            let rim = body.lerp_to_gamma(style.background, 0.35);
            let highlight = body.lerp_to_gamma(style.glow, 0.3 + 0.5 * l);
            sphere(painter, p.pos, r, body, rim, highlight);
            r
        };
        if let Some(h) = hover {
            let d = h.distance(p.pos);
            if d < r + 6.0 && hovered.is_none_or(|(_, _, _, depth)| p.depth < depth) {
                hovered = Some((i, p.pos, r, p.depth));
            }
        }
    }
    hovered.map(|(i, p, r, _)| {
        painter.circle_stroke(p, r + 4.0, Stroke::new(1.0, style.text.gamma_multiply(0.6)));
        (i, p, r)
    })
}

/// The LFE: a square pad lying on the floor, brightening and swelling with its level.
/// Returns its screen radius (for hovering).
fn draw_lfe(painter: &egui::Painter, cam: &Camera, at: V3, l: f32, fade: f32, style: &Style, additive: bool) -> f32 {
    let Some(c) = cam.project(at) else { return 0.0 };
    let half = 0.075 * (1.0 + 0.35 * l);
    let quad: Option<Vec<Pos2>> = [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)]
        .iter()
        .map(|&(sx, sy)| cam.project([at[0] + sx * half, at[1] + sy * half, at[2]]).map(|p| p.pos))
        .collect();
    let r = half * c.scale;
    if l > 0.002 {
        painter.add(halo(c.pos, r * (2.2 + 3.0 * l), style.glow, 0.4 * l * fade, additive));
    }
    if let Some(quad) = quad {
        let fill = style.line.lerp_to_gamma(style.dot, 0.22 + 0.78 * l).gamma_multiply(fade);
        painter.add(Shape::convex_polygon(quad, fill, Stroke::new(1.0, fill.lerp_to_gamma(style.glow, 0.3 * l))));
    }
    r
}

/// The listener: a neutral head with ears and a nose pointing to the front.
fn draw_head(painter: &egui::Painter, cam: &Camera, style: &Style) {
    const R: f32 = 0.075;
    let Some(c) = cam.project([0.0, 0.0, 0.0]) else { return };
    let fade = cam.fade(c.depth);
    let body = style.line.lerp_to_gamma(style.dot, 0.3).gamma_multiply(fade);
    let rim = body.lerp_to_gamma(style.background, 0.4);
    let highlight = body.lerp_to_gamma(style.glow, 0.35);
    let parts: Vec<(Proj, f32)> =
        [([0.0, R * 1.05, -0.01], 0.022), ([-R * 1.0, 0.0, 0.0], 0.018), ([R * 1.0, 0.0, 0.0], 0.018)]
            .iter()
            .filter_map(|&(p, r)| Some((cam.project(p)?, r)))
            .collect();
    let part = |(p, r): &(Proj, f32)| {
        painter.circle_filled(p.pos, r * p.scale, rim.lerp_to_gamma(body, 0.5));
    };
    parts.iter().filter(|(p, _)| p.depth > c.depth).for_each(part);
    sphere(painter, c.pos, R * c.scale, body, rim, highlight);
    parts.iter().filter(|(p, _)| p.depth <= c.depth).for_each(part);
}

/// The hovered speaker's name, just above it.
fn label(painter: &egui::Painter, rect: Rect, p: Pos2, r: f32, name: &str, style: &Style) {
    let galley = painter.layout_no_wrap(name.to_owned(), egui::FontId::proportional(12.0), style.text);
    let size = galley.size();
    let pad = vec2(7.0, 3.0);
    let mut at = p - vec2(size.x / 2.0, r + 10.0 + size.y + pad.y);
    at.x = at.x.clamp(rect.left() + 8.0, rect.right() - size.x - 8.0);
    at.y = at.y.max(rect.top() + 8.0);
    let bg = Rect::from_min_size(at - pad, size + 2.0 * pad);
    painter.rect_filled(bg, bg.height() / 2.0, style.background.gamma_multiply(0.85));
    painter.galley(at, galley, style.text);
}

/// "Title · 21 ch · 7.1.2 bed + 11 objects", centred along the bottom.
fn legend(painter: &egui::Painter, rect: Rect, title: &str, speakers: &[Speaker], style: &Style) {
    use egui::text::{LayoutJob, TextFormat};
    let mut job = LayoutJob::default();
    let font = egui::FontId::proportional(12.0);
    let quiet = style.text.gamma_multiply(0.5);
    if !title.is_empty() {
        job.append(title, 0.0, TextFormat::simple(crate::theme::medium(12.0), style.text.gamma_multiply(0.85)));
        job.append("  ·  ", 0.0, TextFormat::simple(font.clone(), quiet));
    }
    job.append(&summary(speakers), 0.0, TextFormat::simple(font, quiet));
    job.wrap.max_width = rect.width() - 2.0 * TRAFFIC_LIGHTS.x;
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    let galley = painter.layout_job(job);
    let at = pos2(rect.center().x - galley.size().x / 2.0, rect.bottom() - 22.0 - galley.size().y);
    painter.galley(at, galley, style.text);
}

/// The × in the top-right corner. Returns true when clicked.
fn close_button(ui: &mut egui::Ui, id: egui::Id, rect: Rect, style: &Style) -> bool {
    let size = 28.0;
    let r = Rect::from_min_size(
        pos2(rect.right() - 14.0 - size, rect.top() + (TRAFFIC_LIGHTS.y - size) / 2.0 + 8.0),
        vec2(size, size),
    );
    let response = ui.interact(r, id, Sense::click());
    let painter = ui.painter();
    let hot = response.hovered();
    if hot {
        painter.circle_filled(r.center(), size / 2.0, style.text.gamma_multiply(0.08));
    }
    let colour = style.text.gamma_multiply(if hot { 0.9 } else { 0.55 });
    let d = 5.0;
    let c = r.center();
    let stroke = Stroke::new(1.4, colour);
    painter.line_segment([c - vec2(d, d), c + vec2(d, d)], stroke);
    painter.line_segment([c + vec2(-d, d), c + vec2(d, -d)], stroke);
    response.clicked()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spatial::layout;

    #[test]
    fn summaries() {
        assert_eq!(summary(&layout(21, "21 ch")), "21 ch · 7.1.2 bed + 11 objects");
        assert_eq!(summary(&layout(12, "7.1.4")), "12 ch · 7.1.4");
        assert_eq!(summary(&layout(6, "5.1")), "6 ch · 5.1");
        assert_eq!(summary(&layout(7, "5.1 bed + 1 obj")), "7 ch · 5.1 bed + 1 object");
    }

    #[test]
    fn camera_looks_at_the_target() {
        let rect = Rect::from_min_size(Pos2::ZERO, vec2(800.0, 600.0));
        for (yaw, pitch) in [(0.0, 0.4), (YAW, PITCH), (2.5, 1.4)] {
            let cam = Camera::new(yaw, pitch, DISTANCE, rect);
            let p = cam.project(TARGET).unwrap();
            assert!(p.pos.distance(cam.centre) < 1e-3);
            assert!((p.depth - DISTANCE).abs() < 1e-3);
        }
        // From behind, the front is farther away and right is right.
        let cam = Camera::new(0.0, 0.3, DISTANCE, rect);
        let (front, back) = (cam.project([0.0, 1.0, 0.0]).unwrap(), cam.project([0.0, -1.0, 0.0]).unwrap());
        assert!(front.depth > back.depth && front.scale < back.scale);
        assert!(cam.project([1.0, 0.0, 0.0]).unwrap().pos.x > cam.centre.x);
        // The camera never ends up inside the room.
        for (yaw, pitch) in [(0.0, PITCH_MIN), (0.8, PITCH_MAX)] {
            let eye = Camera::new(yaw, pitch, DISTANCE_MIN, rect).eye;
            assert!(eye[0].abs() > ROOM || eye[1].abs() > ROOM || eye[2] > CEILING, "{eye:?}");
        }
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
    }

    const STILL: Gesture = Gesture { drag: None, released: false, double_click: false, scroll: 0.0, pinch: 1.0 };

    /// Runs the camera for `secs` at `fps` with no input, starting at `t0`.
    fn coast(v: &mut View, t0: f64, secs: f32, fps: f32) -> f64 {
        let dt = 1.0 / fps;
        let mut t = t0;
        for _ in 0..(secs * fps).round() as usize {
            t += dt as f64;
            v.step(STILL, t, dt, false);
        }
        t
    }

    fn flick(v: &mut View, fps: f32, hold: bool) -> f64 {
        let dt = 1.0 / fps;
        let mut t = 0.0;
        // 200 points to the left in 0.2 s.
        for _ in 0..(0.2 * fps) as usize {
            t += dt as f64;
            v.step(Gesture { drag: Some(vec2(-200.0 * dt / 0.2, 0.0)), ..STILL }, t, dt, true);
        }
        if hold {
            t += 0.2;
        }
        t += dt as f64;
        v.step(Gesture { released: true, ..STILL }, t, dt, true);
        t
    }

    #[test]
    fn a_flick_coasts_and_stops_the_same_at_any_frame_rate() {
        let run = |fps: f32| {
            let mut v = View::default();
            let t = flick(&mut v, fps, false);
            let after_drag = v.yaw;
            coast(&mut v, t, 3.0, fps);
            assert_eq!(v.spin, [0.0; 2]);
            (after_drag, v.yaw)
        };
        let (a60, b60) = run(60.0);
        let (a120, b120) = run(120.0);
        // The release frame already coasts one step.
        assert!((a60 - (YAW + 200.0 * DRAG_YAW)).abs() < 0.15, "{a60}");
        assert!(b60 - a60 > 0.3, "coasts on: {a60} -> {b60}");
        assert!((b60 - b120).abs() < 0.08, "{b60} {b120}");
        let _ = a120;
    }

    #[test]
    fn holding_still_before_release_does_not_coast() {
        let mut v = View::default();
        let t = flick(&mut v, 60.0, true);
        let yaw = v.yaw;
        coast(&mut v, t, 1.0, 60.0);
        assert!((v.yaw - yaw).abs() < 1e-4);
    }

    #[test]
    fn double_click_resets_and_zoom_clamps() {
        let mut v = View::default();
        v.look(2.5, 1.2);
        v.step(Gesture { scroll: -5000.0, ..STILL }, 0.0, 1.0 / 60.0, true);
        assert_eq!(v.zoom, DISTANCE_MAX);
        v.step(Gesture { double_click: true, ..STILL }, 0.1, 1.0 / 60.0, true);
        coast(&mut v, 0.1, 2.0, 60.0);
        assert!(!v.resetting);
        assert!(
            wrap(v.yaw - YAW).abs() < 1e-3 && (v.pitch - PITCH).abs() < 1e-3 && (v.distance - DISTANCE).abs() < 1e-3
        );
    }

    #[test]
    fn drifts_only_when_idle_and_focused() {
        let mut v = View::default();
        let dt = 1.0 / 60.0;
        let mut t = 0.0;
        for _ in 0..(IDLE as f32 * 0.9 / dt) as usize {
            t += dt as f64;
            assert!(!v.step(STILL, t, dt, true) || v.drift == 0.0);
        }
        assert!((v.yaw - YAW).abs() < 1e-5);
        let mut moving = false;
        for _ in 0..(3.0 / dt) as usize {
            t += dt as f64;
            moving = v.step(STILL, t, dt, true);
        }
        assert!(moving);
        assert!(v.drift > 0.5 * DRIFT && v.yaw > YAW);
        // Unfocused: it winds down and stops asking for frames.
        for _ in 0..(3.0 / dt) as usize {
            t += dt as f64;
            v.step(STILL, t, dt, false);
        }
        assert_eq!(v.drift, 0.0);
        assert!(!v.step(STILL, t + dt as f64, dt, false));
    }

    #[test]
    fn angles_wrap() {
        assert!((wrap(3.0 * PI) - PI).abs() < 1e-4 || (wrap(3.0 * PI) + PI).abs() < 1e-4);
        assert!((wrap(0.5) - 0.5).abs() < 1e-6);
        assert!((wrap(-0.5 - TAU) + 0.5).abs() < 1e-5);
    }
}
