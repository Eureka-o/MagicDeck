use windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F;

#[derive(Debug, Clone, Copy)]
pub struct Rgba {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

impl Rgba {
    pub const fn new(r: u8, g: u8, b: u8, a: f32) -> Self {
        Self {
            r: r as f32 / 255.0,
            g: g as f32 / 255.0,
            b: b as f32 / 255.0,
            a,
        }
    }

    pub const fn to_d2d(self) -> D2D1_COLOR_F {
        D2D1_COLOR_F {
            r: self.r,
            g: self.g,
            b: self.b,
            a: self.a,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub is_dark: bool,
    pub window_bg: Rgba,
    pub card_bg: Rgba,
    pub card_hover: Rgba,
    pub card_border: Rgba,
    pub divider: Rgba,
    pub text: Rgba,
    pub text_secondary: Rgba,
    pub text_muted: Rgba,
    pub accent: Rgba,
    pub accent_text: Rgba,
    pub nav_active: Rgba,
    pub nav_hover: Rgba,
    pub toggle_off_border: Rgba,
    pub danger: Rgba,
    pub success: Rgba,
    pub warning: Rgba,
}

pub fn palette(dark: bool, backdrop: &str) -> Palette {
    let solid = backdrop == "none";
    if dark {
        Palette {
            is_dark: true,
            window_bg: if solid {
                Rgba::new(32, 32, 32, 1.0)
            } else {
                Rgba::new(26, 27, 32, 0.84)
            },
            card_bg: Rgba::new(45, 45, 51, 0.72),
            card_hover: Rgba::new(58, 58, 65, 0.78),
            card_border: Rgba::new(255, 255, 255, 0.08),
            divider: Rgba::new(255, 255, 255, 0.06),
            text: Rgba::new(255, 255, 255, 0.96),
            text_secondary: Rgba::new(255, 255, 255, 0.68),
            text_muted: Rgba::new(255, 255, 255, 0.48),
            accent: Rgba::new(76, 194, 255, 1.0),
            accent_text: Rgba::new(10, 14, 20, 1.0),
            nav_active: Rgba::new(255, 255, 255, 0.07),
            nav_hover: Rgba::new(255, 255, 255, 0.045),
            toggle_off_border: Rgba::new(255, 255, 255, 0.48),
            danger: Rgba::new(248, 113, 113, 1.0),
            success: Rgba::new(52, 211, 153, 1.0),
            warning: Rgba::new(251, 191, 36, 1.0),
        }
    } else {
        Palette {
            is_dark: false,
            window_bg: if solid {
                Rgba::new(243, 243, 243, 1.0)
            } else {
                Rgba::new(243, 244, 247, 0.82)
            },
            card_bg: Rgba::new(255, 255, 255, 0.76),
            card_hover: Rgba::new(255, 255, 255, 0.92),
            card_border: Rgba::new(0, 0, 0, 0.07),
            divider: Rgba::new(0, 0, 0, 0.06),
            text: Rgba::new(26, 26, 28, 0.96),
            text_secondary: Rgba::new(0, 0, 0, 0.62),
            text_muted: Rgba::new(0, 0, 0, 0.45),
            accent: Rgba::new(0, 103, 192, 1.0),
            accent_text: Rgba::new(255, 255, 255, 1.0),
            nav_active: Rgba::new(0, 0, 0, 0.055),
            nav_hover: Rgba::new(0, 0, 0, 0.035),
            toggle_off_border: Rgba::new(0, 0, 0, 0.48),
            danger: Rgba::new(196, 43, 28, 1.0),
            success: Rgba::new(16, 124, 16, 1.0),
            warning: Rgba::new(157, 93, 0, 1.0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgba_normalizes_channels_to_unit_range() {
        let white = Rgba::new(255, 255, 255, 0.96);
        assert!((white.r - 1.0).abs() < 1e-6);
        assert!((white.g - 1.0).abs() < 1e-6);
        assert!((white.b - 1.0).abs() < 1e-6);
        assert!((white.a - 0.96).abs() < 1e-6);

        let d2d = white.to_d2d();
        assert_eq!((d2d.r, d2d.g, d2d.b, d2d.a), (white.r, white.g, white.b, white.a));
    }

    #[test]
    fn dark_and_light_palettes_have_distinct_contrast_and_backdrop() {
        let dark_mica = palette(true, "mica");
        let dark_solid = palette(true, "none");
        let light_mica = palette(false, "mica");

        assert!(dark_mica.is_dark);
        assert!(!light_mica.is_dark);
        assert!(dark_mica.text.r > 0.9);
        assert!(light_mica.text.r < 0.2);
        assert!((dark_solid.window_bg.a - 1.0).abs() < 1e-6);
        assert!(dark_mica.window_bg.a < 1.0);
    }
}
