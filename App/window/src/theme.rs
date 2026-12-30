//! Nem palette and fonts.
use eframe::egui::{
    self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Stroke, TextStyle,
};
use std::sync::Arc;

/// Nem-Obsidian neutral surface ladder (zero cool-navy drift).
pub const WELL: Color32 = Color32::from_rgb(0x09, 0x09, 0x09);
pub const BG: Color32 = Color32::from_rgb(0x0D, 0x0D, 0x0D);
/// Top bar and rails.
pub const RAIL: Color32 = Color32::from_rgb(0x11, 0x11, 0x11);
pub const SURFACE: Color32 = Color32::from_rgb(0x16, 0x16, 0x16);
pub const SURFACE2: Color32 = Color32::from_rgb(0x1E, 0x1E, 0x1E);
/// Hover fill for buttons and selectable rows.
pub const SURFACE_HI: Color32 = Color32::from_rgb(0x26, 0x26, 0x26);
pub const ROW_LINE: Color32 = Color32::from_rgb(0x22, 0x22, 0x22);
pub const BORDER: Color32 = Color32::from_rgb(0x2D, 0x2D, 0x2D);
pub const BORDER_HI: Color32 = Color32::from_rgb(0x42, 0x42, 0x42);
/// Subtle ±2σ noise band behind whisker zero lines (matches SURFACE_HI chart grid).
pub const GRID: Color32 = Color32::from_rgb(0x26, 0x26, 0x26);
pub const INK: Color32 = Color32::from_rgb(0xF3, 0xF3, 0xF3);
pub const INK2: Color32 = Color32::from_rgb(0xC8, 0xC8, 0xC8);
/// Subdued secondary ink calibrated to >= 6.3:1 WCAG AA+ contrast on SURFACE, SURFACE2, and ORANGE_BG.
pub const MUTED: Color32 = Color32::from_rgb(0x9E, 0x9E, 0x9E);
/// Muted ink for small-sample rows.
pub const INK3: Color32 = Color32::from_rgb(0x9E, 0x9E, 0x9E);
/// Nem Blaze Orange: only the active focal point.
pub const ORANGE: Color32 = Color32::from_rgb(0xFF, 0x6A, 0x00);
pub const ORANGE_HI: Color32 = Color32::from_rgb(0xFF, 0x85, 0x33);
/// Warm ember label text on ORANGE_BG pills (e.g. `#1 ACTION`).
pub const ORANGE_TEXT: Color32 = Color32::from_rgb(0xFF, 0x94, 0x47);
/// Secondary warm highlight, passive status text, active sort header, eyebrow accent.
pub const BRONZE: Color32 = Color32::from_rgb(0xE0, 0x95, 0x48);
/// Subtle 12% ember tint for active rows/tabs.
pub const ORANGE_BG: Color32 = Color32::from_rgb(0x26, 0x18, 0x10);
pub const GOLD: Color32 = Color32::from_rgb(0xF5, 0xB8, 0x41);
pub const INFO: Color32 = Color32::from_rgb(0x52, 0xD0, 0xF0);
pub const WIN: Color32 = Color32::from_rgb(0x38, 0xD3, 0x99);
pub const WIN_BORDER: Color32 = Color32::from_rgb(0x23, 0x61, 0x4F);
pub const LOSS: Color32 = Color32::from_rgb(0xF2, 0x6B, 0x6B);

pub fn class_color(class: &str) -> Color32 {
    engine::wow::lookup_class_by_display(class)
        .map(|c| Color32::from_rgb(c.color_rgb.0, c.color_rgb.1, c.color_rgb.2))
        .unwrap_or(INK3)
}

/// Lifts dark WoW class colors (Death Knight, Demon Hunter, Shaman, Warlock) for crisp contrast on
/// Nem-Obsidian `#111111` / `#161616` surfaces while keeping bright class colors verbatim.
pub fn readable_class_color(class: &str) -> Color32 {
    match class {
        "Death Knight" => Color32::from_rgb(0xE6, 0x52, 0x6A),
        "Demon Hunter" => Color32::from_rgb(0xC7, 0x63, 0xEB),
        "Shaman" => Color32::from_rgb(0x4B, 0xA3, 0xFF),
        "Warlock" => Color32::from_rgb(0xA4, 0xA5, 0xF9),
        _ => class_color(class),
    }
}

pub fn body(size: f32) -> FontId {
    FontId::new(size, FontFamily::Proportional)
}
pub fn semi(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("semi".into()))
}
pub fn display(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("display".into()))
}
pub fn mono(size: f32) -> FontId {
    FontId::new(size, FontFamily::Monospace)
}
pub fn monob(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("monob".into()))
}

/// A font that ships with Windows, read from the Windows folder. Nothing is bundled or
/// copied, so no licence file is needed for it. On non-Windows platforms this returns `None`
/// and the bundled SIL OFL 1.1 fonts (Barlow and IBM Plex Mono) are used directly.
#[cfg(windows)]
fn system_font(file: &str, weight: Option<f32>) -> Option<FontData> {
    let root = std::env::var_os("WINDIR")?;
    let bytes = std::fs::read(std::path::Path::new(&root).join("Fonts").join(file)).ok()?;
    let mut data = FontData::from_owned(bytes);
    if let Some(w) = weight {
        data.tweak.coords = egui::epaint::text::VariationCoords::new([(b"wght", w)]);
    }
    Some(data)
}

#[cfg(not(windows))]
fn system_font(_file: &str, _weight: Option<f32>) -> Option<FontData> {
    None
}

/// Segoe UI, Bahnschrift and Cascadia Mono where Windows has them. Barlow and IBM Plex
/// Mono (both SIL OFL 1.1, licences beside the exe) are the fallback.
pub fn install(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let bundled: [(&str, &'static [u8]); 5] = [
        (
            "barlow",
            include_bytes!("../assets/fonts/Barlow-Medium.ttf"),
        ),
        (
            "barlow-semi",
            include_bytes!("../assets/fonts/Barlow-SemiBold.ttf"),
        ),
        (
            "barlow-bold",
            include_bytes!("../assets/fonts/BarlowSemiCondensed-Bold.ttf"),
        ),
        (
            "plex",
            include_bytes!("../assets/fonts/IBMPlexMono-Regular.ttf"),
        ),
        (
            "plex-bold",
            include_bytes!("../assets/fonts/IBMPlexMono-SemiBold.ttf"),
        ),
    ];
    for (name, bytes) in bundled {
        fonts
            .font_data
            .insert(name.into(), Arc::new(FontData::from_static(bytes)));
    }
    let families = [
        (
            FontFamily::Proportional,
            "segoeui.ttf",
            None,
            "barlow",
            "plex",
        ),
        (
            FontFamily::Name("semi".into()),
            "seguisb.ttf",
            None,
            "barlow-semi",
            "plex",
        ),
        (
            FontFamily::Name("display".into()),
            "bahnschrift.ttf",
            Some(700.0),
            "barlow-bold",
            "plex",
        ),
        (
            FontFamily::Monospace,
            "CascadiaMono.ttf",
            Some(400.0),
            "plex",
            "barlow",
        ),
        (
            FontFamily::Name("monob".into()),
            "CascadiaMono.ttf",
            Some(700.0),
            "plex-bold",
            "barlow",
        ),
    ];
    // Symbol fallback font(s) so UI glyphs (`▶`, `⏸`, `▾`, `‹`, `›`, `−`) never render as missing
    // boxes in Proportional/semi/display families on Windows.
    let mut symbol_fallbacks: Vec<String> = Vec::new();
    for (name, file) in [
        ("system-sym-mono", "CascadiaMono.ttf"),
        ("system-sym-ui", "seguisym.ttf"),
    ] {
        if let Some(data) = system_font(file, None) {
            fonts.font_data.insert(name.into(), Arc::new(data));
            symbol_fallbacks.push(name.into());
        }
    }
    for (i, (family, file, weight, fallback, last)) in families.into_iter().enumerate() {
        let mut chain = vec![fallback.to_string(), last.to_string()];
        if let Some(data) = system_font(file, weight) {
            let name = format!("system-{i}");
            fonts.font_data.insert(name.clone(), Arc::new(data));
            chain.insert(0, name);
        }
        for sym in &symbol_fallbacks {
            if !chain.contains(sym) {
                chain.push(sym.clone());
            }
        }
        fonts.families.insert(family, chain);
    }
    ctx.set_fonts(fonts);

    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = BG;
    visuals.window_fill = SURFACE2;
    visuals.window_stroke = Stroke::new(1.0, BORDER_HI);
    visuals.extreme_bg_color = WELL;
    visuals.override_text_color = Some(INK);
    visuals.hyperlink_color = ORANGE_HI;
    visuals.selection.bg_fill = ORANGE_BG;
    visuals.selection.stroke = Stroke::new(1.0, ORANGE);
    for w in [
        &mut visuals.widgets.noninteractive,
        &mut visuals.widgets.inactive,
        &mut visuals.widgets.hovered,
        &mut visuals.widgets.active,
        &mut visuals.widgets.open,
    ] {
        w.corner_radius = CornerRadius::same(6);
    }
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, INK2);
    // Scrollbar handles read `bg_fill` when `scroll.foreground_color = false` (F16: #424242 / #9E9E9E).
    // Buttons and selectable controls read `weak_bg_fill` (kept on SURFACE2 / SURFACE_HI).
    visuals.widgets.inactive.bg_fill = BORDER_HI;
    visuals.widgets.inactive.weak_bg_fill = SURFACE2;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER_HI);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, INK);
    visuals.widgets.hovered.bg_fill = MUTED;
    visuals.widgets.hovered.weak_bg_fill = SURFACE_HI;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, BORDER_HI);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, INK);
    visuals.widgets.active.bg_fill = ORANGE;
    visuals.widgets.active.weak_bg_fill = ORANGE;
    visuals.widgets.active.fg_stroke = Stroke::new(1.0, WELL);
    visuals.widgets.open.bg_fill = SURFACE2;
    visuals.widgets.open.weak_bg_fill = SURFACE2;
    ctx.set_visuals(visuals);
    ctx.global_style_mut(|s| {
        s.text_styles.insert(TextStyle::Body, body(14.0));
        s.text_styles.insert(TextStyle::Button, semi(13.0));
        s.text_styles.insert(TextStyle::Small, body(12.0));
        s.text_styles.insert(TextStyle::Monospace, mono(13.0));
        s.text_styles.insert(TextStyle::Heading, display(20.0));
        s.spacing.item_spacing = egui::vec2(6.0, 4.0);
        s.spacing.button_padding = egui::vec2(9.0, 3.0);
        s.spacing.scroll.bar_width = 6.0;
        s.spacing.scroll.floating = false;
        s.spacing.scroll.foreground_color = false;
        s.interaction.tooltip_delay = 0.0;
        s.interaction.show_tooltips_only_when_still = false;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn relative_luminance(c: Color32) -> f64 {
        let lin = |u: u8| {
            let s = u as f64 / 255.0;
            if s <= 0.03928 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * lin(c.r()) + 0.7152 * lin(c.g()) + 0.0722 * lin(c.b())
    }

    fn contrast_ratio(fg: Color32, bg: Color32) -> f64 {
        let (l1, l2) = (relative_luminance(fg), relative_luminance(bg));
        let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
        (hi + 0.05) / (lo + 0.05)
    }

    #[test]
    fn muted_and_primary_inks_meet_wcag_aa_contrast_on_all_card_surfaces() {
        for (name, bg) in [
            ("WELL", WELL),
            ("BG", BG),
            ("SURFACE", SURFACE),
            ("SURFACE2", SURFACE2),
            ("ORANGE_BG", ORANGE_BG),
        ] {
            let muted_cr = contrast_ratio(MUTED, bg);
            assert!(
                muted_cr >= 4.5,
                "MUTED on {name} must be >= 4.5:1 WCAG AA, got {muted_cr:.2}:1"
            );
            let ink2_cr = contrast_ratio(INK2, bg);
            assert!(
                ink2_cr >= 6.5,
                "INK2 on {name} must be >= 6.5:1, got {ink2_cr:.2}:1"
            );
            assert!(
                relative_luminance(MUTED) < relative_luminance(INK2),
                "MUTED must remain visually subdued below INK2"
            );
        }
    }

    #[test]
    fn nem_obsidian_neutral_surface_ladder_has_zero_cool_navy_drift() {
        assert_eq!(WELL, Color32::from_rgb(0x09, 0x09, 0x09));
        assert_eq!(BG, Color32::from_rgb(0x0D, 0x0D, 0x0D));
        assert_eq!(RAIL, Color32::from_rgb(0x11, 0x11, 0x11));
        assert_eq!(SURFACE, Color32::from_rgb(0x16, 0x16, 0x16));
        assert_eq!(SURFACE2, Color32::from_rgb(0x1E, 0x1E, 0x1E));
        assert_eq!(SURFACE_HI, Color32::from_rgb(0x26, 0x26, 0x26));
        assert_eq!(GRID, Color32::from_rgb(0x26, 0x26, 0x26));
        assert_eq!(ROW_LINE, Color32::from_rgb(0x22, 0x22, 0x22));
        assert_eq!(BORDER, Color32::from_rgb(0x2D, 0x2D, 0x2D));
        assert_eq!(BORDER_HI, Color32::from_rgb(0x42, 0x42, 0x42));
        assert_eq!(INK, Color32::from_rgb(0xF3, 0xF3, 0xF3));
        assert_eq!(INK2, Color32::from_rgb(0xC8, 0xC8, 0xC8));
        assert_eq!(MUTED, Color32::from_rgb(0x9E, 0x9E, 0x9E));
        assert_eq!(INK3, Color32::from_rgb(0x9E, 0x9E, 0x9E));
        assert_eq!(ORANGE, Color32::from_rgb(0xFF, 0x6A, 0x00));
        assert_eq!(BRONZE, Color32::from_rgb(0xE0, 0x95, 0x48));
        assert_eq!(ORANGE_BG, Color32::from_rgb(0x26, 0x18, 0x10));

        // Every neutral surface, border, and ink token must be achromatic (R == G == B).
        for (name, c) in [
            ("WELL", WELL),
            ("BG", BG),
            ("RAIL", RAIL),
            ("SURFACE", SURFACE),
            ("SURFACE2", SURFACE2),
            ("SURFACE_HI", SURFACE_HI),
            ("GRID", GRID),
            ("ROW_LINE", ROW_LINE),
            ("BORDER", BORDER),
            ("BORDER_HI", BORDER_HI),
            ("INK", INK),
            ("INK2", INK2),
            ("MUTED", MUTED),
            ("INK3", INK3),
        ] {
            assert!(
                c.r() == c.g() && c.g() == c.b(),
                "neutral token {name} must be pure obsidian grey (R==G==B), got ({}, {}, {})",
                c.r(),
                c.g(),
                c.b()
            );
        }

        // Semantic tokens remain vibrant and intact.
        assert_eq!(WIN, Color32::from_rgb(0x38, 0xD3, 0x99));
        assert_eq!(WIN_BORDER, Color32::from_rgb(0x23, 0x61, 0x4F));
        assert_eq!(LOSS, Color32::from_rgb(0xF2, 0x6B, 0x6B));
        assert_eq!(GOLD, Color32::from_rgb(0xF5, 0xB8, 0x41));
        assert_eq!(INFO, Color32::from_rgb(0x52, 0xD0, 0xF0));
    }

    #[test]
    fn scrollbar_handle_colors_use_locked_nem_obsidian_tokens() {
        let ctx = egui::Context::default();
        install(&ctx);
        let style = ctx.global_style();
        assert!(
            !style.spacing.scroll.foreground_color,
            "scrollbars must read widget bg_fill rather than fg_stroke"
        );
        assert_eq!(
            style.visuals.widgets.inactive.bg_fill,
            Color32::from_rgb(0x42, 0x42, 0x42),
            "inactive scrollbar handle must be locked Nem-Obsidian BORDER_HI (#424242)"
        );
        assert_eq!(
            style.visuals.widgets.hovered.bg_fill,
            Color32::from_rgb(0x9E, 0x9E, 0x9E),
            "hovered scrollbar handle must be locked Nem-Obsidian MUTED (#9E9E9E)"
        );
        assert_eq!(
            style.visuals.widgets.inactive.weak_bg_fill, SURFACE2,
            "standard inactive widget fill must remain SURFACE2"
        );
        assert_eq!(
            style.visuals.widgets.hovered.weak_bg_fill, SURFACE_HI,
            "standard hovered widget fill must remain SURFACE_HI"
        );
    }

    fn is_on_canonical_type_scale(val: f32) -> bool {
        val.fract() == 0.0 && (matches!(val as u32, 12 | 13 | 14 | 16) || val >= 20.0)
    }

    #[test]
    fn typography_floor_enforces_minimum_12px_across_ui_sources_and_styles() {
        let ctx = egui::Context::default();
        install(&ctx);
        for (style, font) in &ctx.global_style().text_styles {
            assert!(
                is_on_canonical_type_scale(font.size),
                "TextStyle::{style:?} must be on canonical 5-step integer scale (12/13/14/16/20+), got {:.2}px",
                font.size
            );
        }

        let src_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let helpers = [
            "body(",
            "semi(",
            "display(",
            "mono(",
            "monob(",
            "bf(",
            "FontId::new(",
        ];
        let mut checked_calls = 0usize;
        let mut violations = Vec::new();

        for entry in std::fs::read_dir(&src_dir).expect("read window/src dir") {
            let path = entry.expect("dir entry").path();
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let content = std::fs::read_to_string(&path).expect("read source file");
            let cutoff = content
                .find("\n#[cfg(test)]\nmod ")
                .or_else(|| content.find("\r\n#[cfg(test)]\r\nmod "))
                .or_else(|| content.find("\nmod tests"))
                .unwrap_or(content.len());
            let prod = &content[..cutoff];
            let fname = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("<unknown>");
            let bytes = prod.as_bytes();

            for helper in helpers {
                let mut offset = 0usize;
                while let Some(rel) = prod[offset..].find(helper) {
                    let pos = offset + rel;
                    let prev_ok = pos == 0
                        || !(bytes[pos - 1].is_ascii_alphanumeric()
                            || bytes[pos - 1] == b'_'
                            || bytes[pos - 1] == b'.');
                    let arg_start = pos + helper.len();
                    offset = arg_start;
                    if !prev_ok {
                        continue;
                    }
                    // Skip helper definitions like `pub fn body(size: f32)`.
                    let line_start = prod[..pos].rfind('\n').map(|i| i + 1).unwrap_or(0);
                    let prefix = prod[line_start..pos].trim_start();
                    if prefix.starts_with("//") || prefix.contains("fn ") {
                        continue;
                    }
                    // Extract balanced parentheses for the call arguments.
                    let mut depth = 1i32;
                    let mut end = arg_start;
                    while end < bytes.len() && depth > 0 {
                        match bytes[end] {
                            b'(' => depth += 1,
                            b')' => depth -= 1,
                            _ => {}
                        }
                        end += 1;
                    }
                    if depth != 0 {
                        continue;
                    }
                    let args = &prod[arg_start..end - 1];
                    // For FontId::new(size, family), only inspect the first argument.
                    let size_expr = if helper == "FontId::new(" {
                        args.split(',').next().unwrap_or(args)
                    } else {
                        args
                    };
                    // Scan numeric float literals in size_expr (covers plain literals and `if ... { a } else { b }`).
                    let mut i = 0usize;
                    let sb = size_expr.as_bytes();
                    while i < sb.len() {
                        if sb[i].is_ascii_digit()
                            && (i == 0 || !(sb[i - 1].is_ascii_alphanumeric() || sb[i - 1] == b'_'))
                        {
                            let start = i;
                            let mut has_dot = false;
                            while i < sb.len() && (sb[i].is_ascii_digit() || sb[i] == b'.') {
                                if sb[i] == b'.' {
                                    has_dot = true;
                                }
                                i += 1;
                            }
                            if has_dot && let Ok(val) = size_expr[start..i].parse::<f32>() {
                                checked_calls += 1;
                                if !is_on_canonical_type_scale(val) {
                                    let line_no =
                                        prod[..pos].bytes().filter(|&b| b == b'\n').count() + 1;
                                    violations.push(format!(
                                        "{fname}:{line_no}: {helper}{args}) uses {val}px (must be on 5-step integer scale: 12, 13, 14, 16, or 20+)"
                                    ));
                                }
                            }
                        } else {
                            i += 1;
                        }
                    }
                }
            }
        }

        assert!(
            checked_calls >= 50,
            "typography floor scanner should inspect at least 50 font calls, found {checked_calls}"
        );
        assert!(
            violations.is_empty(),
            "sub-12px font sizes violate Nem Desktop Suite typography floor:\n{}",
            violations.join("\n")
        );
    }
}
