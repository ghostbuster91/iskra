//! Built-in terminal color themes, hex color parsing, and derived GPU chrome palettes.

use iskra_proto::{WireRgb, WireTheme};

/// Terminal color theme (foreground, background, cursor, and 16 ANSI colors).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThemePalette {
    pub name: String,
    pub foreground: WireRgb,
    pub background: WireRgb,
    pub cursor: WireRgb,
    pub ansi_16: [WireRgb; 16],
    /// Selection highlight from an imported theme file (`None` derives one from the accent).
    /// `[theme.chrome] selection_bg` still takes precedence.
    pub selection: Option<WireRgb>,
}

/// Optional user overrides for native GPU chrome colors (`[theme.chrome]`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ChromeOverrides {
    pub tab_bar_bg: Option<WireRgb>,
    pub tab_bar_border: Option<WireRgb>,
    pub active_border: Option<WireRgb>,
    pub inactive_border: Option<WireRgb>,
    pub accent: Option<WireRgb>,
    pub leader_bg: Option<WireRgb>,
    pub selection_bg: Option<WireRgb>,
    pub inactive_dim_alpha: Option<f32>,
}

impl ChromeOverrides {
    /// These overrides with every color `top` sets replaced by `top`'s.
    pub fn layered_with(&self, top: &ChromeOverrides) -> ChromeOverrides {
        ChromeOverrides {
            tab_bar_bg: top.tab_bar_bg.or(self.tab_bar_bg),
            tab_bar_border: top.tab_bar_border.or(self.tab_bar_border),
            active_border: top.active_border.or(self.active_border),
            inactive_border: top.inactive_border.or(self.inactive_border),
            accent: top.accent.or(self.accent),
            leader_bg: top.leader_bg.or(self.leader_bg),
            selection_bg: top.selection_bg.or(self.selection_bg),
            inactive_dim_alpha: top.inactive_dim_alpha.or(self.inactive_dim_alpha),
        }
    }
}

/// Resolved RGBA (`0.0..=1.0`) palette for all native GPU chrome elements in `iskra-gui`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChromeColors {
    pub tab_bar_bg: [f32; 4],
    pub tab_bar_border: [f32; 4],
    pub active_border: [f32; 4],
    pub unfocused_border: [f32; 4],
    pub inactive_border: [f32; 4],
    pub session_bg: [f32; 4],
    pub session_fg: [f32; 4],
    pub leader_bg: [f32; 4],
    pub leader_fg: [f32; 4],
    pub tab_active_bg: [f32; 4],
    pub tab_active_fg: [f32; 4],
    pub tab_inactive_bg: [f32; 4],
    pub tab_inactive_fg: [f32; 4],
    pub tab_attention_bg: [f32; 4],
    pub tab_attention_fg: [f32; 4],
    pub status_fg: [f32; 4],
    pub link_fg: [f32; 4],
    pub selection_bg: [f32; 4],
    pub inactive_dim: [f32; 4],
    pub popup_backdrop: [f32; 4],
    pub toast_bg: [f32; 4],
    pub toast_accent: [f32; 4],
    pub toast_title_fg: [f32; 4],
    pub toast_body_fg: [f32; 4],
    pub overlay_backdrop: [f32; 4],
    pub overlay_bg: [f32; 4],
    pub overlay_title_fg: [f32; 4],
    pub overlay_body_fg: [f32; 4],
    pub overlay_muted_fg: [f32; 4],
    pub progress_set: [f32; 4],
    pub progress_error: [f32; 4],
    pub progress_pause: [f32; 4],
    pub progress_indeterminate: [f32; 4],
    pub search_match_bg: [f32; 4],
    pub search_current_bg: [f32; 4],
    pub flash_label_bg: [f32; 4],
    pub flash_label_fg: [f32; 4],
    pub flash_label_alt_bg: [f32; 4],
    pub flash_match_bg: [f32; 4],
    pub flash_dim_veil: [f32; 4],
    pub copy_cursor_bg: [f32; 4],
    pub copy_cursor_fg: [f32; 4],
    pub scrollbar_track: [f32; 4],
    pub scrollbar_thumb: [f32; 4],
    pub sidebar_bg: [f32; 4],
    pub sidebar_border: [f32; 4],
    pub sidebar_header_fg: [f32; 4],
    pub sidebar_item_active_bg: [f32; 4],
    pub sidebar_item_selected_bg: [f32; 4],
    pub status_working: [f32; 4],
    pub status_waiting: [f32; 4],
    pub status_done: [f32; 4],
    pub status_error: [f32; 4],
    /// A `working` agent with no status report for `[agents] stall_after`.
    pub status_stalled: [f32; 4],
    pub status_idle: [f32; 4],
}

pub const BUILTIN_THEME_NAMES: &[&str] = &[
    "kanagawa",
    "kanagawa-dragon",
    "kanagawa-lotus",
    "tokyo-night",
    "catppuccin-mocha",
    "catppuccin-latte",
    "gruvbox-dark",
    "gruvbox-light",
    "rose-pine",
    "nord",
];

const fn rgb(r: u8, g: u8, b: u8) -> WireRgb {
    WireRgb { r, g, b }
}

/// Parse a `#RRGGBB` or `RRGGBB` hex color string.
pub fn parse_hex_rgb(s: &str) -> Result<WireRgb, String> {
    let hex = s.trim().strip_prefix('#').unwrap_or(s.trim());
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("invalid hex color `{s}` (expected `#RRGGBB`)"));
    }
    let r = u8::from_str_radix(&hex[0..2], 16).map_err(|_| format!("invalid hex color `{s}`"))?;
    let g = u8::from_str_radix(&hex[2..4], 16).map_err(|_| format!("invalid hex color `{s}`"))?;
    let b = u8::from_str_radix(&hex[4..6], 16).map_err(|_| format!("invalid hex color `{s}`"))?;
    Ok(WireRgb { r, g, b })
}

pub fn format_hex_rgb(c: WireRgb) -> String {
    format!("#{:02x}{:02x}{:02x}", c.r, c.g, c.b)
}

/// Perceived luminance in `0.0..=1.0` (Rec. 709 luma).
pub fn luma(c: WireRgb) -> f32 {
    (0.2126 * c.r as f32 + 0.7152 * c.g as f32 + 0.0722 * c.b as f32) / 255.0
}

fn to_rgba(c: WireRgb, alpha: f32) -> [f32; 4] {
    [
        c.r as f32 / 255.0,
        c.g as f32 / 255.0,
        c.b as f32 / 255.0,
        alpha,
    ]
}

fn mix(a: WireRgb, b: WireRgb, t: f32) -> WireRgb {
    let t = t.clamp(0.0, 1.0);
    let lerp = |x: u8, y: u8| -> u8 {
        ((x as f32) * (1.0 - t) + (y as f32) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    WireRgb {
        r: lerp(a.r, b.r),
        g: lerp(a.g, b.g),
        b: lerp(a.b, b.b),
    }
}

fn contrast_fg(bg: WireRgb, dark: WireRgb, light: WireRgb) -> WireRgb {
    if luma(bg) > 0.52 { dark } else { light }
}

impl ThemePalette {
    /// The colors a daemon gives its panes.
    pub fn to_wire(&self) -> WireTheme {
        WireTheme {
            foreground: self.foreground,
            background: self.background,
            cursor: self.cursor,
            ansi_16: self.ansi_16,
        }
    }

    pub fn is_light(&self) -> bool {
        luma(self.background) > 0.5
    }

    pub fn by_name(name: &str) -> Option<Self> {
        let key = name.trim().to_ascii_lowercase().replace('_', "-");
        match key.as_str() {
            "kanagawa" | "kanagawa-wave" => Some(Self::kanagawa()),
            "kanagawa-dragon" => Some(Self::kanagawa_dragon()),
            "kanagawa-lotus" => Some(Self::kanagawa_lotus()),
            "tokyo-night" | "tokyonight" => Some(Self::tokyo_night()),
            "catppuccin-mocha" | "catppuccin" => Some(Self::catppuccin_mocha()),
            "catppuccin-latte" => Some(Self::catppuccin_latte()),
            "gruvbox-dark" | "gruvbox" => Some(Self::gruvbox_dark()),
            "gruvbox-light" => Some(Self::gruvbox_light()),
            "rose-pine" | "rosepine" => Some(Self::rose_pine()),
            "nord" => Some(Self::nord()),
            _ => None,
        }
    }

    pub fn kanagawa() -> Self {
        Self {
            name: "kanagawa".to_string(),
            foreground: rgb(0xdc, 0xd7, 0xba),
            background: rgb(0x1f, 0x1f, 0x28),
            cursor: rgb(0xc8, 0xc0, 0x93),
            selection: None,
            ansi_16: [
                rgb(0x09, 0x06, 0x18),
                rgb(0xc3, 0x40, 0x43),
                rgb(0x76, 0x94, 0x6a),
                rgb(0xc0, 0xa3, 0x6e),
                rgb(0x7e, 0x9c, 0xd8),
                rgb(0x95, 0x7f, 0xb8),
                rgb(0x6a, 0x95, 0x89),
                rgb(0xc8, 0xc0, 0x93),
                rgb(0x72, 0x71, 0x69),
                rgb(0xe8, 0x24, 0x24),
                rgb(0x98, 0xbb, 0x6c),
                rgb(0xe6, 0xc3, 0x84),
                rgb(0x7f, 0xb4, 0xca),
                rgb(0x93, 0x8a, 0xa9),
                rgb(0x7a, 0xa8, 0x9f),
                rgb(0xdc, 0xd7, 0xba),
            ],
        }
    }

    pub fn kanagawa_dragon() -> Self {
        Self {
            name: "kanagawa-dragon".to_string(),
            foreground: rgb(0xc5, 0xc9, 0xc5),
            background: rgb(0x18, 0x16, 0x16),
            cursor: rgb(0xc8, 0xc0, 0x93),
            selection: None,
            ansi_16: [
                rgb(0x0d, 0x0c, 0x0c),
                rgb(0xc4, 0x74, 0x6e),
                rgb(0x8a, 0x9a, 0x7b),
                rgb(0xc4, 0xb2, 0x8a),
                rgb(0x8b, 0xa4, 0xb0),
                rgb(0xa2, 0x92, 0xa3),
                rgb(0x8e, 0xa4, 0xa2),
                rgb(0xc8, 0xc0, 0x93),
                rgb(0xa6, 0xa6, 0x9c),
                rgb(0xe4, 0x68, 0x76),
                rgb(0x87, 0xa9, 0x87),
                rgb(0xe6, 0xc3, 0x84),
                rgb(0x7f, 0xb4, 0xca),
                rgb(0x93, 0x8a, 0xa9),
                rgb(0x7a, 0xa8, 0x9f),
                rgb(0xc5, 0xc9, 0xc5),
            ],
        }
    }

    pub fn kanagawa_lotus() -> Self {
        Self {
            name: "kanagawa-lotus".to_string(),
            foreground: rgb(0x54, 0x54, 0x64),
            background: rgb(0xf2, 0xec, 0xbc),
            cursor: rgb(0x43, 0x43, 0x6c),
            selection: None,
            ansi_16: [
                rgb(0x1f, 0x1f, 0x28),
                rgb(0xc8, 0x40, 0x53),
                rgb(0x6f, 0x89, 0x4e),
                rgb(0x77, 0x71, 0x3f),
                rgb(0x4d, 0x69, 0x9b),
                rgb(0xb3, 0x5b, 0x79),
                rgb(0x59, 0x7b, 0x75),
                rgb(0x54, 0x54, 0x64),
                rgb(0x8a, 0x89, 0x80),
                rgb(0xd7, 0x47, 0x4b),
                rgb(0x6e, 0x91, 0x5f),
                rgb(0x83, 0x6f, 0x4a),
                rgb(0x66, 0x93, 0xbf),
                rgb(0x62, 0x4c, 0x83),
                rgb(0x5e, 0x85, 0x7a),
                rgb(0x43, 0x43, 0x6c),
            ],
        }
    }

    pub fn tokyo_night() -> Self {
        Self {
            name: "tokyo-night".to_string(),
            foreground: rgb(0xc0, 0xca, 0xf5),
            background: rgb(0x1a, 0x1b, 0x26),
            cursor: rgb(0xc0, 0xca, 0xf5),
            selection: None,
            ansi_16: [
                rgb(0x15, 0x16, 0x1e),
                rgb(0xf7, 0x76, 0x8e),
                rgb(0x9e, 0xce, 0x6a),
                rgb(0xe0, 0xaf, 0x68),
                rgb(0x7a, 0xa2, 0xf7),
                rgb(0xbb, 0x9a, 0xf7),
                rgb(0x7d, 0xcf, 0xff),
                rgb(0xa9, 0xb1, 0xd6),
                rgb(0x41, 0x48, 0x68),
                rgb(0xf7, 0x76, 0x8e),
                rgb(0x9e, 0xce, 0x6a),
                rgb(0xe0, 0xaf, 0x68),
                rgb(0x7a, 0xa2, 0xf7),
                rgb(0xbb, 0x9a, 0xf7),
                rgb(0x7d, 0xcf, 0xff),
                rgb(0xc0, 0xca, 0xf5),
            ],
        }
    }

    pub fn catppuccin_mocha() -> Self {
        Self {
            name: "catppuccin-mocha".to_string(),
            foreground: rgb(0xcd, 0xd6, 0xf4),
            background: rgb(0x1e, 0x1e, 0x2e),
            cursor: rgb(0xf5, 0xe0, 0xdc),
            selection: None,
            ansi_16: [
                rgb(0x45, 0x47, 0x5a),
                rgb(0xf3, 0x8b, 0xa8),
                rgb(0xa6, 0xe3, 0xa1),
                rgb(0xf9, 0xe2, 0xaf),
                rgb(0x89, 0xb4, 0xfa),
                rgb(0xf5, 0xc2, 0xe7),
                rgb(0x94, 0xe2, 0xd5),
                rgb(0xba, 0xc2, 0xde),
                rgb(0x58, 0x5b, 0x70),
                rgb(0xf3, 0x8b, 0xa8),
                rgb(0xa6, 0xe3, 0xa1),
                rgb(0xf9, 0xe2, 0xaf),
                rgb(0x89, 0xb4, 0xfa),
                rgb(0xf5, 0xc2, 0xe7),
                rgb(0x94, 0xe2, 0xd5),
                rgb(0xa6, 0xad, 0xc8),
            ],
        }
    }

    pub fn catppuccin_latte() -> Self {
        Self {
            name: "catppuccin-latte".to_string(),
            foreground: rgb(0x4c, 0x4f, 0x69),
            background: rgb(0xef, 0xf1, 0xf5),
            cursor: rgb(0xdc, 0x8a, 0x78),
            selection: None,
            ansi_16: [
                rgb(0x5c, 0x5f, 0x77),
                rgb(0xd2, 0x0f, 0x39),
                rgb(0x40, 0xa0, 0x2b),
                rgb(0xdf, 0x8e, 0x1d),
                rgb(0x1e, 0x66, 0xf5),
                rgb(0xea, 0x76, 0xcb),
                rgb(0x17, 0x92, 0x99),
                rgb(0xac, 0xb0, 0xbe),
                rgb(0x6c, 0x6f, 0x85),
                rgb(0xd2, 0x0f, 0x39),
                rgb(0x40, 0xa0, 0x2b),
                rgb(0xdf, 0x8e, 0x1d),
                rgb(0x1e, 0x66, 0xf5),
                rgb(0xea, 0x76, 0xcb),
                rgb(0x17, 0x92, 0x99),
                rgb(0xbc, 0xc0, 0xcc),
            ],
        }
    }

    pub fn gruvbox_dark() -> Self {
        Self {
            name: "gruvbox-dark".to_string(),
            foreground: rgb(0xeb, 0xdb, 0xb2),
            background: rgb(0x28, 0x28, 0x28),
            cursor: rgb(0xeb, 0xdb, 0xb2),
            selection: None,
            ansi_16: [
                rgb(0x28, 0x28, 0x28),
                rgb(0xcc, 0x24, 0x1d),
                rgb(0x98, 0x97, 0x1a),
                rgb(0xd7, 0x99, 0x21),
                rgb(0x45, 0x85, 0x88),
                rgb(0xb1, 0x62, 0x86),
                rgb(0x68, 0x9d, 0x6a),
                rgb(0xa8, 0x99, 0x84),
                rgb(0x92, 0x83, 0x74),
                rgb(0xfb, 0x49, 0x34),
                rgb(0xb8, 0xbb, 0x26),
                rgb(0xfa, 0xbd, 0x2f),
                rgb(0x83, 0xa5, 0x98),
                rgb(0xd3, 0x86, 0x9b),
                rgb(0x8e, 0xc0, 0x7c),
                rgb(0xeb, 0xdb, 0xb2),
            ],
        }
    }

    pub fn gruvbox_light() -> Self {
        Self {
            name: "gruvbox-light".to_string(),
            foreground: rgb(0x3c, 0x38, 0x36),
            background: rgb(0xfb, 0xf1, 0xc7),
            cursor: rgb(0x3c, 0x38, 0x36),
            selection: None,
            ansi_16: [
                rgb(0xfb, 0xf1, 0xc7),
                rgb(0xcc, 0x24, 0x1d),
                rgb(0x98, 0x97, 0x1a),
                rgb(0xd7, 0x99, 0x21),
                rgb(0x45, 0x85, 0x88),
                rgb(0xb1, 0x62, 0x86),
                rgb(0x68, 0x9d, 0x6a),
                rgb(0x7c, 0x6f, 0x64),
                rgb(0x92, 0x83, 0x74),
                rgb(0x9d, 0x00, 0x06),
                rgb(0x79, 0x74, 0x0e),
                rgb(0xb5, 0x76, 0x14),
                rgb(0x07, 0x66, 0x78),
                rgb(0x8f, 0x3f, 0x71),
                rgb(0x42, 0x7b, 0x58),
                rgb(0x3c, 0x38, 0x36),
            ],
        }
    }

    pub fn rose_pine() -> Self {
        Self {
            name: "rose-pine".to_string(),
            foreground: rgb(0xe0, 0xde, 0xf4),
            background: rgb(0x19, 0x17, 0x24),
            cursor: rgb(0x52, 0x4f, 0x67),
            selection: None,
            ansi_16: [
                rgb(0x26, 0x23, 0x3a),
                rgb(0xeb, 0x6f, 0x92),
                rgb(0x31, 0x74, 0x8f),
                rgb(0xf6, 0xc1, 0x77),
                rgb(0x9c, 0xcf, 0xd8),
                rgb(0xc4, 0xa7, 0xe7),
                rgb(0xeb, 0xbc, 0xba),
                rgb(0xe0, 0xde, 0xf4),
                rgb(0x6e, 0x6a, 0x86),
                rgb(0xeb, 0x6f, 0x92),
                rgb(0x31, 0x74, 0x8f),
                rgb(0xf6, 0xc1, 0x77),
                rgb(0x9c, 0xcf, 0xd8),
                rgb(0xc4, 0xa7, 0xe7),
                rgb(0xeb, 0xbc, 0xba),
                rgb(0xe0, 0xde, 0xf4),
            ],
        }
    }

    pub fn nord() -> Self {
        Self {
            name: "nord".to_string(),
            foreground: rgb(0xd8, 0xde, 0xe9),
            background: rgb(0x2e, 0x34, 0x40),
            cursor: rgb(0xd8, 0xde, 0xe9),
            selection: None,
            ansi_16: [
                rgb(0x3b, 0x42, 0x52),
                rgb(0xbf, 0x61, 0x6a),
                rgb(0xa3, 0xbe, 0x8c),
                rgb(0xeb, 0xcb, 0x8b),
                rgb(0x81, 0xa1, 0xc1),
                rgb(0xb4, 0x8e, 0xad),
                rgb(0x88, 0xc0, 0xd0),
                rgb(0xe5, 0xe9, 0xf0),
                rgb(0x4c, 0x56, 0x6a),
                rgb(0xbf, 0x61, 0x6a),
                rgb(0xa3, 0xbe, 0x8c),
                rgb(0xeb, 0xcb, 0x8b),
                rgb(0x81, 0xa1, 0xc1),
                rgb(0xb4, 0x8e, 0xad),
                rgb(0x8f, 0xbc, 0xbb),
                rgb(0xec, 0xef, 0xf4),
            ],
        }
    }

    /// Derive a cohesive GPU chrome palette from this terminal theme plus optional overrides.
    pub fn derive_chrome(&self, ov: &ChromeOverrides) -> ChromeColors {
        let is_light = self.is_light();
        let bg = self.background;
        let fg = self.foreground;
        let black = rgb(0x09, 0x09, 0x0d);
        let white = rgb(0xf8, 0xf8, 0xfa);

        let accent = ov.accent.unwrap_or(self.ansi_16[4]);
        let leader = ov.leader_bg.unwrap_or(self.ansi_16[11]);
        let red = self.ansi_16[9];
        let green = self.ansi_16[10];
        let magenta = self.ansi_16[13];
        let cyan = self.ansi_16[14];

        let tab_bar_bg_rgb = ov.tab_bar_bg.unwrap_or_else(|| {
            if is_light {
                mix(bg, fg, 0.08)
            } else {
                mix(bg, black, 0.34)
            }
        });
        let tab_bar_border_rgb = ov
            .tab_bar_border
            .unwrap_or_else(|| mix(bg, fg, if is_light { 0.22 } else { 0.18 }));
        let active_border_rgb = ov.active_border.unwrap_or(accent);
        let inactive_border_rgb = ov
            .inactive_border
            .unwrap_or_else(|| mix(bg, fg, if is_light { 0.24 } else { 0.22 }));
        let unfocused_border_rgb = mix(inactive_border_rgb, active_border_rgb, 0.4);

        let dark_text = rgb(0x16, 0x16, 0x1e);
        let session_fg_rgb = contrast_fg(accent, dark_text, white);
        let leader_fg_rgb = contrast_fg(leader, dark_text, white);

        let tab_active_bg_rgb = mix(bg, accent, if is_light { 0.24 } else { 0.32 });
        let tab_inactive_bg_rgb = mix(tab_bar_bg_rgb, fg, if is_light { 0.05 } else { 0.06 });
        let tab_inactive_fg_rgb = mix(fg, bg, 0.35);
        let tab_attention_bg_rgb = mix(tab_bar_bg_rgb, leader, if is_light { 0.22 } else { 0.20 });

        let selection_rgb = ov
            .selection_bg
            .or(self.selection)
            .unwrap_or_else(|| mix(bg, accent, if is_light { 0.30 } else { 0.38 }));

        let dim_alpha = ov
            .inactive_dim_alpha
            .unwrap_or(if is_light { 0.08 } else { 0.22 })
            .clamp(0.0, 0.65);
        let dim_rgb = if is_light { fg } else { black };

        let toast_bg_rgb = if is_light {
            mix(bg, white, 0.35)
        } else {
            mix(bg, black, 0.16)
        };
        let overlay_bg_rgb = if is_light {
            mix(bg, white, 0.45)
        } else {
            mix(bg, black, 0.32)
        };

        let flash_bg_rgb = magenta;
        let flash_fg_rgb = contrast_fg(flash_bg_rgb, dark_text, white);
        let copy_cursor_bg_rgb = green;
        let copy_cursor_fg_rgb = contrast_fg(copy_cursor_bg_rgb, dark_text, white);
        let scrollbar_track_rgb = mix(bg, fg, 0.10);
        let scrollbar_thumb_rgb = mix(fg, accent, 0.45);
        let sidebar_bg_rgb = if is_light {
            mix(bg, fg, 0.06)
        } else {
            mix(bg, black, 0.28)
        };
        let sidebar_item_active_rgb =
            mix(sidebar_bg_rgb, accent, if is_light { 0.22 } else { 0.26 });
        let sidebar_item_selected_rgb =
            mix(sidebar_bg_rgb, leader, if is_light { 0.28 } else { 0.24 });

        ChromeColors {
            tab_bar_bg: to_rgba(tab_bar_bg_rgb, 1.0),
            tab_bar_border: to_rgba(tab_bar_border_rgb, 1.0),
            active_border: to_rgba(active_border_rgb, 0.95),
            unfocused_border: to_rgba(unfocused_border_rgb, 0.8),
            inactive_border: to_rgba(inactive_border_rgb, 0.95),
            session_bg: to_rgba(accent, 1.0),
            session_fg: to_rgba(session_fg_rgb, 1.0),
            leader_bg: to_rgba(leader, 1.0),
            leader_fg: to_rgba(leader_fg_rgb, 1.0),
            tab_active_bg: to_rgba(tab_active_bg_rgb, 1.0),
            tab_active_fg: to_rgba(fg, 1.0),
            tab_inactive_bg: to_rgba(tab_inactive_bg_rgb, 1.0),
            tab_inactive_fg: to_rgba(tab_inactive_fg_rgb, 1.0),
            tab_attention_bg: to_rgba(tab_attention_bg_rgb, 1.0),
            tab_attention_fg: to_rgba(leader, 1.0),
            status_fg: to_rgba(tab_inactive_fg_rgb, 0.95),
            link_fg: to_rgba(accent, 1.0),
            selection_bg: to_rgba(selection_rgb, if is_light { 0.45 } else { 0.65 }),
            inactive_dim: to_rgba(dim_rgb, dim_alpha),
            popup_backdrop: if is_light {
                [0.10, 0.10, 0.12, 0.30]
            } else {
                [0.03, 0.03, 0.05, 0.55]
            },
            toast_bg: to_rgba(toast_bg_rgb, 0.96),
            toast_accent: to_rgba(accent, 1.0),
            toast_title_fg: to_rgba(leader, 1.0),
            toast_body_fg: to_rgba(fg, 1.0),
            overlay_backdrop: if is_light {
                [0.10, 0.10, 0.12, 0.25]
            } else {
                [0.04, 0.04, 0.06, 0.45]
            },
            overlay_bg: to_rgba(overlay_bg_rgb, 0.96),
            overlay_title_fg: to_rgba(accent, 1.0),
            overlay_body_fg: to_rgba(fg, 1.0),
            overlay_muted_fg: to_rgba(tab_inactive_fg_rgb, 1.0),
            progress_set: to_rgba(accent, 1.0),
            progress_error: to_rgba(red, 1.0),
            progress_pause: to_rgba(leader, 1.0),
            progress_indeterminate: to_rgba(cyan, 1.0),
            search_match_bg: to_rgba(leader, if is_light { 0.32 } else { 0.30 }),
            search_current_bg: to_rgba(leader, if is_light { 0.72 } else { 0.78 }),
            flash_label_bg: to_rgba(flash_bg_rgb, 0.98),
            flash_label_fg: to_rgba(flash_fg_rgb, 1.0),
            flash_label_alt_bg: to_rgba(cyan, 0.95),
            flash_match_bg: to_rgba(accent, if is_light { 0.36 } else { 0.42 }),
            flash_dim_veil: to_rgba(dim_rgb, if is_light { 0.18 } else { 0.42 }),
            copy_cursor_bg: to_rgba(copy_cursor_bg_rgb, 0.92),
            copy_cursor_fg: to_rgba(copy_cursor_fg_rgb, 1.0),
            scrollbar_track: to_rgba(scrollbar_track_rgb, 0.35),
            scrollbar_thumb: to_rgba(scrollbar_thumb_rgb, 0.75),
            sidebar_bg: to_rgba(sidebar_bg_rgb, 1.0),
            sidebar_border: to_rgba(tab_bar_border_rgb, 1.0),
            sidebar_header_fg: to_rgba(accent, 1.0),
            sidebar_item_active_bg: to_rgba(sidebar_item_active_rgb, 1.0),
            sidebar_item_selected_bg: to_rgba(sidebar_item_selected_rgb, 1.0),
            status_working: to_rgba(cyan, 1.0),
            status_waiting: to_rgba(leader, 1.0),
            status_done: to_rgba(green, 1.0),
            status_error: to_rgba(red, 1.0),
            status_stalled: to_rgba(magenta, 1.0),
            status_idle: to_rgba(tab_inactive_fg_rgb, 0.65),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_builtin_themes_resolve_and_classify_luminance() {
        for name in BUILTIN_THEME_NAMES {
            let t = ThemePalette::by_name(name).expect(name);
            let _ = t.derive_chrome(&ChromeOverrides::default());
        }
        assert!(!ThemePalette::kanagawa().is_light());
        assert!(ThemePalette::kanagawa_lotus().is_light());
        assert!(ThemePalette::catppuccin_latte().is_light());
        assert!(ThemePalette::gruvbox_light().is_light());
    }

    #[test]
    fn parses_and_formats_hex_colors() {
        let c = parse_hex_rgb("#7e9cd8").unwrap();
        assert_eq!(
            c,
            WireRgb {
                r: 0x7e,
                g: 0x9c,
                b: 0xd8
            }
        );
        assert_eq!(format_hex_rgb(c), "#7e9cd8");
        assert!(parse_hex_rgb("#xyz").is_err());
    }
}
