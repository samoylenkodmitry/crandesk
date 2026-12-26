//! CranDesk Liquid Glass theme tokens, material recipes, and reusable control primitives.

use cranpose::liquid::prelude::*;
use cranpose::prelude::*;
use cranpose::text::{FontWeight, TextUnit};
use cranpose_ui::{
    Alignment, BoxSpec, Color, LinearArrangement, Modifier, RoundedCornerShape, RowSpec, Size,
    VerticalAlignment,
};

use crate::icons::Glyph;

/// CranDesk color palette calibrated for high legibility over both dark UI and bright remote video.
pub struct DeskPalette;

impl DeskPalette {
    pub const CANVAS_BG: Color = Color::rgba(0.039, 0.047, 0.066, 1.0);
    pub const HEADER_BG: Color = Color::rgba(0.056, 0.068, 0.094, 0.92);
    pub const CARD_BG: Color = Color::rgba(0.082, 0.096, 0.129, 0.92);
    pub const CARD_OFFLINE_BG: Color = Color::rgba(0.062, 0.072, 0.098, 0.85);
    pub const WELL_BG: Color = Color::rgba(0.048, 0.058, 0.082, 0.95);
    pub const SURFACE_PILL: Color = Color::rgba(0.145, 0.172, 0.228, 0.88);
    pub const SURFACE_PILL_GLASS: Color = Color::rgba(1.0, 1.0, 1.0, 0.11);
    pub const SURFACE_PILL_ACTIVE: Color = Color::rgba(0.20, 0.56, 1.0, 0.92);

    pub const BORDER_SUBTLE: Color = Color::rgba(1.0, 1.0, 1.0, 0.09);
    pub const BORDER_CARD: Color = Color::rgba(0.24, 0.29, 0.39, 0.52);
    pub const BORDER_GLASS: Color = Color::rgba(1.0, 1.0, 1.0, 0.18);

    pub const ACCENT: Color = Color::rgba(0.22, 0.58, 1.0, 1.0);
    pub const ACCENT_SOFT: Color = Color::rgba(0.11, 0.22, 0.39, 0.92);
    pub const ACCENT_BORDER: Color = Color::rgba(0.28, 0.64, 1.0, 0.52);

    pub const GREEN: Color = Color::rgba(0.20, 0.84, 0.50, 1.0);
    pub const GREEN_SOFT: Color = Color::rgba(0.08, 0.24, 0.16, 0.92);
    pub const GREEN_BORDER: Color = Color::rgba(0.20, 0.74, 0.44, 0.50);

    pub const CYAN: Color = Color::rgba(0.30, 0.80, 0.98, 1.0);
    pub const CYAN_SOFT: Color = Color::rgba(0.09, 0.22, 0.32, 0.92);
    pub const CYAN_BORDER: Color = Color::rgba(0.28, 0.72, 0.94, 0.46);

    pub const PURPLE: Color = Color::rgba(0.76, 0.64, 1.0, 1.0);
    pub const PURPLE_SOFT: Color = Color::rgba(0.20, 0.15, 0.34, 0.92);
    pub const PURPLE_BORDER: Color = Color::rgba(0.58, 0.44, 0.90, 0.46);

    pub const AMBER: Color = Color::rgba(0.98, 0.72, 0.22, 1.0);
    pub const AMBER_SOFT: Color = Color::rgba(0.24, 0.17, 0.07, 0.92);
    pub const AMBER_BORDER: Color = Color::rgba(0.92, 0.66, 0.20, 0.52);

    pub const RED: Color = Color::rgba(0.96, 0.32, 0.34, 1.0);
    pub const RED_SOFT: Color = Color::rgba(0.36, 0.12, 0.14, 0.92);
    pub const RED_BORDER: Color = Color::rgba(0.84, 0.28, 0.30, 0.55);

    pub const TEXT_PRIMARY: Color = Color::rgba(0.965, 0.975, 1.0, 1.0);
    pub const TEXT_SECONDARY: Color = Color::rgba(0.64, 0.70, 0.80, 1.0);
    pub const TEXT_MUTED: Color = Color::rgba(0.45, 0.51, 0.62, 1.0);
}

pub fn text_style(size: f32, color: Color, bold: bool) -> TextStyle {
    TextStyle {
        span_style: SpanStyle {
            color: Some(color),
            font_size: TextUnit::Sp(size),
            font_weight: Some(if bold {
                FontWeight::BOLD
            } else {
                FontWeight::NORMAL
            }),
            ..Default::default()
        },
        ..Default::default()
    }
}

pub fn theme_spec() -> LiquidThemeSpec {
    LiquidThemeSpec::system_with_accent(SchemeMode::Dark, DeskPalette::ACCENT)
}

/// Frosted Liquid Glass material for floating viewer control docks & sheets.
/// Tuned for crisp white-text contrast over both bright white documents and dark terminals.
pub fn hud_dock_glass(shape: LiquidShape) -> Glass {
    Glass::regular()
        .shape(shape)
        .tint(Color::rgba(0.06, 0.08, 0.12, 0.66))
        .blur_radius(20.0)
        .surface_refraction(22.0)
        .refraction_depth_dp(12.0)
        .transmission_refraction(0.85)
        .saturation(1.22)
        .highlight(0.92)
        .adaptive_frost(Color::WHITE, 0.72)
        .adaptive_tone(Color::WHITE)
        .shadow_style(GlassShadow::new(
            Color::BLACK.with_alpha(0.44),
            24.0,
            10.0,
            0.0,
        ))
}

/// Liquid Glass material for the mobile movable floating control circle (orb).
pub fn control_orb_glass(pressed: bool) -> Glass {
    let mut glass = Glass::regular()
        .shape(LiquidShape::Circle)
        .tint(Color::rgba(
            0.07,
            0.095,
            0.14,
            if pressed { 0.56 } else { 0.46 },
        ))
        .blur_radius(16.0)
        .edge_refraction(if pressed { 14.0 } else { 11.0 })
        .refraction_depth_dp(14.0)
        .transmission_refraction(1.0)
        .saturation(1.30)
        .highlight(if pressed { 1.15 } else { 0.98 })
        .adaptive_frost(Color::WHITE, 0.68)
        .adaptive_tone(Color::WHITE)
        .shadow_style(GlassShadow::new(
            Color::BLACK.with_alpha(if pressed { 0.48 } else { 0.36 }),
            if pressed { 22.0 } else { 16.0 },
            if pressed { 8.0 } else { 5.0 },
            0.0,
        ));
    glass.specular_highlight = Some(GlassSpecularHighlight {
        height_dp: 1.2,
        angle_radians: std::f32::consts::FRAC_PI_4,
        spread_radians: 82.0_f32.to_radians(),
        curvature: 0.72,
        diffuse_amount: 0.30,
        diffuse_height_dp: 9.0,
        diffuse_spread_radians: 54.0_f32.to_radians(),
        saturation: 1.18,
        luma_gain: 0.92,
        color_bias: 0.16,
    });
    glass
}

/// Subtle translucent Liquid Glass for desktop/mobile hidden peek handles.
pub fn peek_handle_glass() -> Glass {
    Glass::clear()
        .shape(LiquidShape::Capsule)
        .tint(Color::rgba(0.08, 0.10, 0.14, 0.44))
        .blur_radius(12.0)
        .surface_refraction(12.0)
        .refraction_depth_dp(6.0)
        .highlight(0.75)
        .adaptive_frost(Color::WHITE, 0.45)
        .shadow_style(GlassShadow::new(
            Color::BLACK.with_alpha(0.28),
            10.0,
            3.0,
            0.0,
        ))
}

/// Color corresponding to live end-to-end latency in milliseconds.
pub fn latency_color(e2e_ms: f32) -> Color {
    if e2e_ms <= 0.05 {
        DeskPalette::TEXT_PRIMARY
    } else if e2e_ms <= 8.0 {
        DeskPalette::GREEN
    } else if e2e_ms <= 18.0 {
        DeskPalette::CYAN
    } else {
        DeskPalette::AMBER
    }
}

/// Compact pill button used inside floating glass HUD docks and toolbars.
#[composable]
pub fn HudChip(
    label: String,
    icon: Option<&'static str>,
    active: bool,
    accent_color: Option<Color>,
    on_click: impl Fn() + 'static,
) {
    let fill = if let Some(c) = accent_color {
        c
    } else if active {
        DeskPalette::SURFACE_PILL_ACTIVE
    } else {
        DeskPalette::SURFACE_PILL_GLASS
    };
    let border = if accent_color.is_some() || active {
        Color::rgba(1.0, 1.0, 1.0, 0.24)
    } else {
        Color::rgba(1.0, 1.0, 1.0, 0.10)
    };
    let fg = if active || accent_color.is_some() {
        Color::WHITE
    } else {
        DeskPalette::TEXT_PRIMARY
    };
    Row(
        Modifier::empty()
            .background(fill)
            .border(1.0, border, RoundedCornerShape::uniform(10.0))
            .rounded_corners(10.0)
            .padding_symmetric(if icon.is_some() && !label.is_empty() { 8.0 } else { 7.0 }, 5.0)
            .clickable(move |_pt| on_click()),
        RowSpec::new()
            .horizontal_arrangement(LinearArrangement::spaced_by(4.0))
            .vertical_alignment(VerticalAlignment::CenterVertically),
        move || {
            if let Some(ic) = icon {
                Glyph(ic, 13.0, fg);
            }
            if !label.is_empty() {
                Text(label.clone(), Modifier::empty(), text_style(11.0, fg, active));
            }
        },
    );
}

/// Circular icon button used inside floating docks & panels.
#[composable]
pub fn HudCircleButton(
    icon: &'static str,
    diameter: f32,
    fill: Color,
    border: Color,
    icon_color: Color,
    on_click: impl Fn() + 'static,
) {
    let r = diameter * 0.5;
    Box(
        Modifier::empty()
            .size(Size::new(diameter, diameter))
            .background(fill)
            .border(1.0, border, RoundedCornerShape::uniform(r))
            .rounded_corners(r)
            .clickable(move |_pt| on_click()),
        BoxSpec::new().content_alignment(Alignment::CENTER),
        move || {
            Glyph(icon, (diameter * 0.50).clamp(12.0, 18.0), icon_color);
        },
    );
}

/// Crisp status dot indicator.
#[composable]
pub fn StatusDot(size: f32, color: Color) {
    Box(
        Modifier::empty()
            .size(Size::new(size, size))
            .background(color)
            .rounded_corners(size * 0.5),
        BoxSpec::new().content_alignment(Alignment::CENTER),
        || {},
    );
}
