//! Nem palette and fonts.
use eframe::egui::{
    self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Stroke, TextStyle,
};
use std::sync::Arc;

/// Nem Obsidian main canvas.
pub const BG: Color32 = Color32::from_rgb(0x10, 0x13, 0x19);
pub const SURFACE: Color32 = Color32::from_rgb(0x16, 0x1B, 0x23);
pub const SURFACE2: Color32 = Color32::from_rgb(0x1D, 0x24, 0x30);
pub const WELL: Color32 = Color32::from_rgb(0x0B, 0x0D, 0x11);
/// Top bar and rails.
pub const RAIL: Color32 = Color32::from_rgb(0x0D, 0x10, 0x15);
pub const BORDER: Color32 = Color32::from_rgb(0x26, 0x2F, 0x3F);
pub const BORDER_HI: Color32 = Color32::from_rgb(0x34, 0x41, 0x56);
pub const ROW_LINE: Color32 = Color32::from_rgb(0x1F, 0x26, 0x32);
/// Subtle ±2σ noise band behind whisker zero lines (distinct on SURFACE without competing with data).
pub const GRID: Color32 = Color32::from_rgb(0x2B, 0x35, 0x48);
pub const INK: Color32 = Color32::from_rgb(0xF5, 0xF7, 0xFA);
pub const INK2: Color32 = Color32::from_rgb(0xA6, 0xB1, 0xC2);
/// Subdued secondary ink calibrated to >= 4.8:1 WCAG AA contrast on SURFACE, SURFACE2, and ORANGE_BG.
pub const MUTED: Color32 = Color32::from_rgb(0x83, 0x90, 0xA6);
/// Muted ink for small-sample rows.
pub const INK3: Color32 = Color32::from_rgb(0x96, 0xA0, 0xB2);
/// Nem Blaze Orange: only the active focal point.
pub const ORANGE: Color32 = Color32::from_rgb(0xFF, 0x6A, 0x00);
pub const ORANGE_HI: Color32 = Color32::from_rgb(0xFF, 0x85, 0x33);
/// Orange at 12% over a card.
pub const ORANGE_BG: Color32 = Color32::from_rgb(0x2A, 0x20, 0x1C);
pub const GOLD: Color32 = Color32::from_rgb(0xF5, 0xB8, 0x41);
pub const INFO: Color32 = Color32::from_rgb(0x52, 0xD0, 0xF0);
pub const WIN: Color32 = Color32::from_rgb(0x38, 0xD3, 0x99);
pub const WIN_BORDER: Color32 = Color32::from_rgb(0x23, 0x61, 0x4F);
pub const LOSS: Color32 = Color32::from_rgb(0xF2, 0x6B, 0x6B);

pub fn class_color(class: &str) -> Color32 {
    match class {
        "Hunter" => Color32::from_rgb(0xAA, 0xD3, 0x72),
        "Rogue" => Color32::from_rgb(0xF5, 0xDC, 0x56),
        "Shaman" => Color32::from_rgb(0x4B, 0xA3, 0xFF),
        "Druid" => Color32::from_rgb(0xFF, 0x8C, 0x2A),
        "Warlock" => Color32::from_rgb(0xA4, 0xA5, 0xF9),
        "Mage" => Color32::from_rgb(0x52, 0xD0, 0xF0),
        "Monk" => Color32::from_rgb(0x2C, 0xF5, 0xA5),
        "Priest" => Color32::from_rgb(0xF3, 0xEF, 0xE6),
        "Paladin" => Color32::from_rgb(0xF4, 0x8C, 0xBA),
        "Warrior" => Color32::from_rgb(0xD2, 0xAC, 0x82),
        "Death Knight" => Color32::from_rgb(0xE6, 0x52, 0x6A),
        "Demon Hunter" => Color32::from_rgb(0xC7, 0x63, 0xEB),
        "Evoker" => Color32::from_rgb(0x4D, 0xB8, 0x9E),
        _ => INK3,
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
    for (i, (family, file, weight, fallback, last)) in families.into_iter().enumerate() {
        let mut chain = vec![fallback.to_string(), last.to_string()];
        if let Some(data) = system_font(file, weight) {
            let name = format!("system-{i}");
            fonts.font_data.insert(name.clone(), Arc::new(data));
            chain.insert(0, name);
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
    visuals.selection.bg_fill = ORANGE;
    visuals.selection.stroke = Stroke::new(1.0, BG);
    for w in [
        &mut visuals.widgets.noninteractive,
        &mut visuals.widgets.inactive,
        &mut visuals.widgets.hovered,
        &mut visuals.widgets.active,
        &mut visuals.widgets.open,
    ] {
        w.corner_radius = CornerRadius::same(5);
    }
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, INK2);
    visuals.widgets.inactive.bg_fill = WELL;
    visuals.widgets.inactive.weak_bg_fill = WELL;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, INK2);
    visuals.widgets.hovered.bg_fill = SURFACE2;
    visuals.widgets.hovered.weak_bg_fill = SURFACE2;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, BORDER_HI);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, INK);
    visuals.widgets.active.bg_fill = ORANGE;
    visuals.widgets.active.weak_bg_fill = ORANGE;
    visuals.widgets.active.fg_stroke = Stroke::new(1.0, BG);
    visuals.widgets.open.bg_fill = SURFACE2;
    visuals.widgets.open.weak_bg_fill = SURFACE2;
    ctx.set_visuals(visuals);
    ctx.global_style_mut(|s| {
        s.text_styles.insert(TextStyle::Body, body(14.5));
        s.text_styles.insert(TextStyle::Button, semi(14.0));
        s.text_styles.insert(TextStyle::Small, body(13.0));
        s.text_styles.insert(TextStyle::Monospace, mono(13.5));
        s.text_styles.insert(TextStyle::Heading, display(20.0));
        s.spacing.item_spacing = egui::vec2(6.0, 4.0);
        s.spacing.button_padding = egui::vec2(9.0, 3.0);
        s.spacing.scroll.bar_width = 6.0;
        s.spacing.scroll.floating = false;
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
}
