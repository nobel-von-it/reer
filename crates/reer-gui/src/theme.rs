/// Melancholy-inspired dark minimal palette for the reer GUI.
/// Based on the color scheme from crates/reer/src/waybar.rs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Palette {
    /// Main background color
    pub bg: gpui::Rgba,
    /// Surface color for cards/panels
    pub surface: gpui::Rgba,
    /// Accent color for highlights/active elements
    pub accent: gpui::Rgba,
    /// Muted/dimmed text color
    pub muted_text: gpui::Rgba,
    /// Error color for error states
    pub error: gpui::Rgba,
}

/// Default spacing constants for the UI.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Spacing {
    /// Small spacing (e.g., between adjacent elements)
    pub small: f32,
    /// Medium spacing (e.g., between sections, inner padding)
    pub medium: f32,
    /// Large spacing (e.g., outer panel margins)
    pub large: f32,
}

impl Default for Spacing {
    fn default() -> Self {
        Self {
            small: 6.0,
            medium: 12.0,
            large: 16.0,
        }
    }
}

/// Default palette colors using gpui's `rgba()` helper.
/// Mapped from the Melancholy Palette CSS variables (@bg, @dark_grey, @cyan, etc.).
impl Default for Palette {
    fn default() -> Self {
        // Using dark, minimal colors inspired by the Melancholy Palette
        Self {
            bg: gpui::rgba(0x0f0f14ff),         // @bg - very dark near-black
            surface: gpui::rgba(0x1f1f29ff),    // @surface - slightly lighter dark grey
            accent: gpui::rgba(0x73c7ffff),     // @cyan - accent blue-cyan
            muted_text: gpui::rgba(0x9999b3ff), // muted text - dimmed
            error: gpui::rgba(0xff5959ff),      // error - soft red
        }
    }
}
