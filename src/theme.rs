//! Look and feel: two neutral greys, white/black overlays for hover and selection,
//! hairlines only where structure needs them, and an accent colour only if the user picks one.

use std::sync::atomic::{AtomicU32, Ordering};

use eframe::egui::{self, Color32, CornerRadius, Stroke, Style, Theme};

#[derive(Clone, Copy)]
pub struct Pal {
    pub dark: bool,
    /// Tab strip and status bar.
    pub chrome: Color32,
    /// Track list, active tab.
    pub doc: Color32,
    /// Menus, popups, inspector cards.
    pub raised: Color32,
    pub border: Color32,
    pub hair: Color32,
    pub text: Color32,
    pub muted: Color32,
    pub faint: Color32,
    pub hover: Color32,
    pub selected: Color32,
    /// Header well / subtle fills.
    pub well: Color32,
}

pub fn pal(dark: bool) -> Pal {
    if dark {
        Pal {
            dark,
            chrome: Color32::from_rgb(0x14, 0x14, 0x15),
            doc: Color32::from_rgb(0x0e, 0x0e, 0x0f),
            raised: Color32::from_rgb(0x1c, 0x1c, 0x1d),
            border: Color32::from_rgb(0x28, 0x28, 0x29),
            hair: Color32::from_white_alpha(14),
            text: Color32::from_rgb(0xdc, 0xdc, 0xdc),
            muted: Color32::from_rgb(0x9a, 0x9a, 0x9a),
            faint: Color32::from_rgb(0x66, 0x66, 0x66),
            hover: Color32::from_white_alpha(10),
            selected: Color32::from_white_alpha(22),
            well: Color32::from_white_alpha(5),
        }
    } else {
        Pal {
            dark,
            chrome: Color32::from_rgb(0xf4, 0xf4, 0xf4),
            doc: Color32::from_rgb(0xff, 0xff, 0xff),
            raised: Color32::from_rgb(0xff, 0xff, 0xff),
            border: Color32::from_rgb(0xe4, 0xe4, 0xe4),
            hair: Color32::from_black_alpha(16),
            text: Color32::from_rgb(0x1e, 0x1e, 0x1e),
            muted: Color32::from_rgb(0x60, 0x60, 0x60),
            faint: Color32::from_rgb(0xa0, 0xa0, 0xa0),
            hover: Color32::from_black_alpha(10),
            selected: Color32::from_black_alpha(20),
            well: Color32::from_black_alpha(6),
        }
    }
}

/// 0 = no accent (ink is used instead).
static ACCENT: AtomicU32 = AtomicU32::new(0);

pub fn set_accent(c: Option<[u8; 3]>) {
    let v = c.map_or(0, |[r, g, b]| 0xff00_0000 | (r as u32) << 16 | (g as u32) << 8 | b as u32);
    ACCENT.store(v, Ordering::Relaxed);
}

/// The user's accent colour, or plain ink when none is chosen.
pub fn accent(p: &Pal) -> Color32 {
    match ACCENT.load(Ordering::Relaxed) {
        0 => p.text,
        v => Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8),
    }
}

/// Muted status tints for the quality badge.
pub fn tier_color(tier: &str, p: &Pal) -> Color32 {
    let (dark, light) = match tier {
        "Atmos" => ((0x7a, 0xa6, 0xd0), (0x2b, 0x67, 0xa0)),
        "Atmos master" | "ADM" => ((0x9c, 0xc0, 0xe6), (0x1f, 0x55, 0x8c)),
        "Hi-Res" => ((0xd9, 0xa4, 0x6c), (0xa0, 0x5c, 0x22)),
        "DSD" => ((0xaa, 0x92, 0xd6), (0x6a, 0x4a, 0xa0)),
        "Lossless" => ((0x6f, 0xb0, 0x8e), (0x1e, 0x75, 0x4f)),
        _ => return p.faint,
    };
    let (r, g, b) = if p.dark { dark } else { light };
    Color32::from_rgb(r, g, b)
}

/// Compatible / good.
pub fn ok_color(p: &Pal) -> Color32 {
    if p.dark { Color32::from_rgb(0x6f, 0xb0, 0x8e) } else { Color32::from_rgb(0x1e, 0x75, 0x4f) }
}

pub fn star_color(p: &Pal) -> Color32 {
    if p.dark { Color32::from_rgb(0xe0, 0xb8, 0x4a) } else { Color32::from_rgb(0xb7, 0x86, 0x10) }
}

fn style(s: &mut Style, p: &Pal) {
    use egui::{FontFamily, FontId, TextStyle};
    s.interaction.selectable_labels = false;
    s.spacing.item_spacing = egui::vec2(8.0, 6.0);
    s.spacing.button_padding = egui::vec2(10.0, 3.0);
    s.spacing.interact_size.y = 22.0;
    s.spacing.menu_margin = egui::Margin::same(6);
    // Type scale: body 13, small/meta 11, headings 15 (Inter).
    s.text_styles = [
        (TextStyle::Small, FontId::new(11.0, FontFamily::Proportional)),
        (TextStyle::Body, FontId::new(13.0, FontFamily::Proportional)),
        (TextStyle::Button, FontId::new(13.0, FontFamily::Proportional)),
        (TextStyle::Heading, FontId::new(15.0, FontFamily::Name("medium".into()))),
        (TextStyle::Monospace, FontId::new(12.5, FontFamily::Monospace)),
    ]
    .into();
    // Scroll bars stay out of sight until the pointer reaches them.
    let mut sc = egui::style::ScrollStyle::floating();
    // A thin, soft handle: hairline at rest while scrolling, a little wider and brighter under the pointer.
    sc.dormant_background_opacity = 0.0;
    sc.dormant_handle_opacity = 0.0;
    sc.active_background_opacity = 0.0;
    sc.interact_background_opacity = 0.0;
    sc.active_handle_opacity = 0.25;
    sc.interact_handle_opacity = 0.45;
    sc.foreground_color = true;
    sc.bar_width = 6.0;
    sc.floating_width = 3.0;
    sc.floating_allocated_width = 0.0;
    sc.handle_min_length = 24.0;
    sc.bar_inner_margin = 3.0;
    sc.bar_outer_margin = 2.0;
    s.spacing.scroll = sc;

    let v = &mut s.visuals;
    v.dark_mode = p.dark;
    v.panel_fill = p.doc;
    v.window_fill = p.raised;
    v.window_stroke = Stroke::new(1.0, p.border);
    v.window_corner_radius = CornerRadius::same(10);
    v.menu_corner_radius = CornerRadius::same(10);
    v.extreme_bg_color = if p.dark { Color32::from_rgb(0x1a, 0x1a, 0x1b) } else { Color32::from_rgb(0xf3, 0xf3, 0xf3) };
    v.text_edit_bg_color = Some(v.extreme_bg_color);
    v.faint_bg_color = p.well;
    v.code_bg_color = p.well;
    v.striped = false;
    v.hyperlink_color = p.muted;
    v.weak_text_color = Some(p.faint);
    v.selection.bg_fill = p.selected;
    // Focused text boxes get a quiet outline, not a white one.
    v.selection.stroke = Stroke::new(1.0, p.faint);
    v.text_cursor.stroke = Stroke::new(2.0, p.text);
    v.slider_trailing_fill = true;

    let r = CornerRadius::same(6);
    let w = &mut v.widgets;
    w.noninteractive.bg_fill = p.doc;
    w.noninteractive.weak_bg_fill = p.doc;
    w.noninteractive.bg_stroke = Stroke::new(1.0, p.border);
    w.noninteractive.fg_stroke = Stroke::new(1.0, p.text);
    w.noninteractive.corner_radius = r;

    let (base, hov, act) = if p.dark {
        (Color32::from_white_alpha(12), Color32::from_white_alpha(20), Color32::from_white_alpha(28))
    } else {
        (Color32::from_black_alpha(10), Color32::from_black_alpha(16), Color32::from_black_alpha(24))
    };
    for (wv, fill, fg) in [
        (&mut w.inactive, base, p.text),
        (&mut w.hovered, hov, p.text),
        (&mut w.active, act, p.text),
        (&mut w.open, hov, p.text),
    ] {
        wv.weak_bg_fill = fill;
        wv.bg_fill = fill;
        wv.bg_stroke = Stroke::NONE;
        wv.fg_stroke = Stroke::new(1.0, fg);
        wv.corner_radius = r;
        wv.expansion = 0.0;
    }
}

/// Inter for the interface (OFL; see assets/fonts/OFL.txt), with the system fonts behind it for
/// scripts Inter doesn't cover.
pub fn install_fonts(ctx: &egui::Context) {
    use egui::{FontData, FontDefinitions, FontFamily};
    use std::sync::Arc;
    let mut fonts = FontDefinitions::default();
    fonts.font_data.insert("inter".into(), Arc::new(FontData::from_static(include_bytes!("../assets/fonts/Inter-Regular.ttf"))));
    fonts.font_data.insert("inter-medium".into(), Arc::new(FontData::from_static(include_bytes!("../assets/fonts/Inter-Medium.ttf"))));
    fonts.families.entry(FontFamily::Proportional).or_default().insert(0, "inter".into());
    let mut medium = vec!["inter-medium".to_string()];
    medium.extend(fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default());
    fonts.families.insert(FontFamily::Name("medium".into()), medium.clone());
    // Lyrics: Apple's own faces, bold, as Apple Music and AMLL use them, with Inter Medium behind.
    let mut lyrics = system_lyric_faces(&mut fonts);
    lyrics.extend(medium);
    fonts.families.insert(FontFamily::Name("lyrics".into()), lyrics);
    ctx.set_fonts(fonts);
}

/// SF Pro at weight 700 and PingFang Semibold (Traditional, then Simplified) on macOS, mapped from
/// the system's own files rather than copied (PingFang is ~80 MB). Elsewhere: none.
fn system_lyric_faces(fonts: &mut egui::FontDefinitions) -> Vec<String> {
    let mut names = Vec::new();
    #[cfg(target_os = "macos")]
    {
        use egui::FontData;
        use std::sync::Arc;
        let map = |p: &std::path::Path| -> Option<egui::epaint::text::Blob> {
            let f = std::fs::File::open(p).ok()?;
            // Safety: system font files are read-only and not rewritten while the app runs.
            let m = unsafe { memmap2::Mmap::map(&f) }.ok()?;
            Some(Arc::new(m))
        };
        if let Some(b) = map(std::path::Path::new("/System/Library/Fonts/SFNS.ttf")) {
            let mut d = FontData::from_blob(b, 0);
            d.tweak.coords = egui::epaint::text::VariationCoords::new([(b"wght", 700.0)]);
            fonts.font_data.insert("sf-bold".into(), Arc::new(d));
            names.push("sf-bold".to_string());
        }
        // PingFang ships as a downloaded font asset whose folder name changes between releases.
        let pingfang = std::fs::read_dir("/System/Library/AssetsV2")
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains("Font"))
            .flat_map(|e| std::fs::read_dir(e.path()).into_iter().flatten().flatten())
            .map(|e| e.path().join("AssetData/PingFang.ttc"))
            .find(|p| p.exists());
        if let Some(b) = pingfang.as_deref().and_then(map) {
            // Faces 10 and 11 in PingFang.ttc are TC and SC Semibold.
            for (name, index) in [("pingfang-tc-semibold", 10), ("pingfang-sc-semibold", 11)] {
                fonts.font_data.insert(name.into(), Arc::new(FontData::from_blob(b.clone(), index)));
                names.push(name.to_string());
            }
        }
    }
    names
}

/// The lyrics face (bold system fonts where available).
pub fn lyrics(size: f32) -> egui::FontId {
    egui::FontId::new(size, egui::FontFamily::Name("lyrics".into()))
}

pub fn medium(size: f32) -> egui::FontId {
    egui::FontId::new(size, egui::FontFamily::Name("medium".into()))
}

/// Installs the dark and light styles; egui switches between them with the theme setting.
pub fn install(ctx: &egui::Context) {
    install_fonts(ctx);
    ctx.style_mut_of(Theme::Dark, |s| style(s, &pal(true)));
    ctx.style_mut_of(Theme::Light, |s| style(s, &pal(false)));
}
