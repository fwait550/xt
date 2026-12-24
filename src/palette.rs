//! Catppuccin theme defaults and per-session OSC color overrides.
use crate::config::ResolvedTheme;
use crate::config::Theme;
#[cfg(test)]
use crate::config::{ColorScheme, Config};
use crate::model::{Color, Colors};

/// Mocha fallback foreground, used when `Colors[256]` is unset.
pub const FOREGROUND: u32 = 0xcdd6f4;
/// Mocha fallback background, used when `Colors[257]` is unset.
pub const BACKGROUND: u32 = 0x1e1e2e;
/// Fallback cursor color, used when `Colors[258]` is unset.
pub const CURSOR: u32 = 0xffffff;

const ACCENT_NAMES: [&str; 14] = [
    "rosewater",
    "flamingo",
    "pink",
    "mauve",
    "red",
    "maroon",
    "peach",
    "yellow",
    "green",
    "teal",
    "sky",
    "sapphire",
    "blue",
    "lavender",
];

struct Swatches {
    fg: u32,
    bg: u32,
    cursor: u32,
    accents: [u32; 14],
    table: [u32; 256],
}

/// Builds the ANSI/xterm 256 table like `zoot/src/colors.zig`.
const fn make(fg: u32, bg: u32, cursor: u32, neutrals: [u32; 4], accents: [u32; 14]) -> Swatches {
    let mut table = [0u32; 256];
    let mut bank = 0usize;
    while bank < 2 {
        let start = bank * 8;
        table[start] = neutrals[bank];
        // Accent columns follow AccentName: red, green, yellow, blue, pink, teal.
        table[start + 1] = accents[4];
        table[start + 2] = accents[8];
        table[start + 3] = accents[7];
        table[start + 4] = accents[12];
        table[start + 5] = accents[2];
        table[start + 6] = accents[9];
        table[start + 7] = neutrals[bank + 2];
        bank += 1;
    }
    let cube = [0u32, 95, 135, 175, 215, 255];
    let mut index = 16usize;
    while index < 232 {
        let n = index - 16;
        table[index] = (cube[n / 36] << 16) | (cube[n / 6 % 6] << 8) | cube[n % 6];
        index += 1;
    }
    while index < 256 {
        let gray = 8 + (index - 232) as u32 * 10;
        table[index] = gray * 0x010101;
        index += 1;
    }
    Swatches {
        fg,
        bg,
        cursor,
        accents,
        table,
    }
}

/// Catppuccin flavors in `Theme` order: Mocha, Macchiato, Frappe, Latte.
const SWATCHES: [Swatches; 4] = [
    make(
        0xcdd6f4,
        0x1e1e2e,
        CURSOR,
        [0x45475a, 0x585b70, 0xbac2de, 0xa6adc8],
        [
            0xf5e0dc, 0xf2cdcd, 0xf5c2e7, 0xcba6f7, 0xf38ba8, 0xeba0ac, 0xfab387, 0xf9e2af,
            0xa6e3a1, 0x94e2d5, 0x89dceb, 0x74c7ec, 0x89b4fa, 0xb4befe,
        ],
    ),
    make(
        0xcad3f5,
        0x24273a,
        CURSOR,
        [0x494d64, 0x5b6078, 0xb8c0e0, 0xa5adcb],
        [
            0xf4dbd6, 0xf0c6c6, 0xf5bde6, 0xc6a0f6, 0xed8796, 0xee99a0, 0xf5a97f, 0xeed49f,
            0xa6da95, 0x8bd5ca, 0x91d7e3, 0x7dc4e4, 0x8aadf4, 0xb7bdf8,
        ],
    ),
    make(
        0xc6d0f5,
        0x303446,
        CURSOR,
        [0x51576d, 0x626880, 0xb5bfe2, 0xa5adce],
        [
            0xf2d5cf, 0xeebebe, 0xf4b8e4, 0xca9ee6, 0xe78284, 0xea999c, 0xef9f76, 0xe5c890,
            0xa6d189, 0x81c8be, 0x99d1db, 0x85c1dc, 0x8caaee, 0xbabbf1,
        ],
    ),
    make(
        0x4c4f69,
        0xeff1f5,
        0x4c4f69,
        [0x5c5f77, 0x6c6f85, 0xacb0be, 0xbcc0cc],
        [
            0xdc8a78, 0xdd7878, 0xea76cb, 0x8839ef, 0xd20f39, 0xe64553, 0xfe640b, 0xdf8e1d,
            0x40a02b, 0x179299, 0x04a5e5, 0x209fb5, 0x1e66f5, 0x7287fd,
        ],
    ),
];

fn swatches(theme: &Theme) -> &'static Swatches {
    match theme {
        Theme::Mocha => &SWATCHES[0],
        Theme::Macchiato => &SWATCHES[1],
        Theme::Frappe => &SWATCHES[2],
        Theme::Latte => &SWATCHES[3],
    }
}

/// Looks up a named Catppuccin accent for the selected theme.
pub fn accent(theme: Theme, name: &str) -> Option<u32> {
    let index = ACCENT_NAMES
        .iter()
        .position(|&candidate| candidate == name)?;
    Some(swatches(&theme).accents[index])
}

/// Looks up the default high-contrast cursor color for `theme`.
pub fn cursor_color(theme: Theme) -> u32 {
    swatches(&theme).cursor
}

/// Builds the complete default color array for a resolved theme.
///
/// Indices `0..=255` hold the theme palette, while `256`, `257`, and `258`
/// hold foreground, background, and cursor colors.
pub fn defaults_for(resolved: ResolvedTheme) -> Colors {
    let swatches = swatches(&resolved.theme);
    let mut colors = [None; 259];
    for (slot, &rgb) in colors[..256].iter_mut().zip(swatches.table.iter()) {
        *slot = Some(rgb);
    }
    colors[256] = Some(swatches.fg);
    colors[257] = Some(swatches.bg);
    colors[258] = Some(resolved.cursor_color);
    colors
}

/// Builds the complete default color array for the configured theme under `scheme`.
#[cfg(test)]
pub fn defaults(config: &Config, scheme: ColorScheme) -> Colors {
    defaults_for(config.resolve_theme(scheme))
}

/// Resolves a model color to `0xRRGGBB`, honoring OSC overrides in `colors`.
///
/// Indices `0..=255` are the ANSI/xterm 256 palette, while `256`, `257`, and
/// `258` override the foreground, background, and cursor defaults. Missing
/// entries fall back to the Mocha palette, so `[None; 259]` resolves as Mocha.
pub fn resolve(color: Color, colors: &Colors) -> u32 {
    match color {
        Color::Foreground => colors[256].unwrap_or(FOREGROUND),
        Color::Background => colors[257].unwrap_or(BACKGROUND),
        Color::Cursor => colors[258].unwrap_or(CURSOR),
        Color::Indexed(index) => {
            colors[usize::from(index)].unwrap_or_else(|| SWATCHES[0].table[usize::from(index)])
        }
        Color::Rgb(r, g, b) => (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Theme;

    fn colors() -> Colors {
        [None; 259]
    }

    #[test]
    fn mocha_and_xterm_256_defaults() {
        let colors = colors();
        let expected = [
            (0, 0x45475a),
            (1, 0xf38ba8),
            (2, 0xa6e3a1),
            (3, 0xf9e2af),
            (4, 0x89b4fa),
            (5, 0xf5c2e7),
            (6, 0x94e2d5),
            (7, 0xbac2de),
            (8, 0x585b70),
            (9, 0xf38ba8),
            (10, 0xa6e3a1),
            (11, 0xf9e2af),
            (12, 0x89b4fa),
            (13, 0xf5c2e7),
            (14, 0x94e2d5),
            (15, 0xa6adc8),
            (16, 0x000000),
            (21, 0x0000ff),
            (46, 0x00ff00),
            (196, 0xff0000),
            (226, 0xffff00),
            (231, 0xffffff),
            (232, 0x080808),
            (244, 0x808080),
            (255, 0xeeeeee),
        ];
        for (index, rgb) in expected {
            assert_eq!(
                resolve(Color::Indexed(index), &colors),
                rgb,
                "index {index}"
            );
        }
    }

    #[test]
    fn named_direct_and_overrides() {
        let mut colors = colors();
        assert_eq!(resolve(Color::Foreground, &colors), FOREGROUND);
        assert_eq!(resolve(Color::Background, &colors), BACKGROUND);
        assert_eq!(resolve(Color::Cursor, &colors), CURSOR);
        assert_eq!(resolve(Color::Rgb(0, 0, 0), &colors), 0x000000);
        assert_eq!(resolve(Color::Rgb(0x12, 0x34, 0x56), &colors), 0x123456);
        assert_eq!(resolve(Color::Rgb(0xff, 0xff, 0xff), &colors), 0xffffff);

        colors[1] = Some(0x123456);
        assert_eq!(resolve(Color::Indexed(1), &colors), 0x123456);
        assert_eq!(resolve(Color::Indexed(0), &colors), 0x45475a);

        colors[256] = Some(0x111111);
        colors[257] = Some(0x222222);
        colors[258] = Some(0x333333);
        assert_eq!(resolve(Color::Foreground, &colors), 0x111111);
        assert_eq!(resolve(Color::Background, &colors), 0x222222);
        assert_eq!(resolve(Color::Cursor, &colors), 0x333333);
    }

    #[test]
    fn accent_names_resolve_per_theme() {
        assert_eq!(accent(Theme::Mocha, "red"), Some(0xf38ba8));
        assert_eq!(accent(Theme::Mocha, "blue"), Some(0x89b4fa));
        assert_eq!(accent(Theme::Macchiato, "red"), Some(0xed8796));
        assert_eq!(accent(Theme::Macchiato, "blue"), Some(0x8aadf4));
        assert_eq!(accent(Theme::Frappe, "red"), Some(0xe78284));
        assert_eq!(accent(Theme::Frappe, "blue"), Some(0x8caaee));
        assert_eq!(accent(Theme::Latte, "red"), Some(0xd20f39));
        assert_eq!(accent(Theme::Latte, "blue"), Some(0x1e66f5));
        assert_eq!(accent(Theme::Latte, "pink"), Some(0xea76cb));
        assert_eq!(accent(Theme::Mocha, "unknown"), None);
    }

    #[test]
    fn defaults_follow_theme_and_cursor_config() {
        let themes = [
            (
                Theme::Mocha,
                0xcdd6f4,
                0x1e1e2e,
                0x45475a,
                0xf38ba8,
                0xa6adc8,
            ),
            (
                Theme::Macchiato,
                0xcad3f5,
                0x24273a,
                0x494d64,
                0xed8796,
                0xa5adcb,
            ),
            (
                Theme::Frappe,
                0xc6d0f5,
                0x303446,
                0x51576d,
                0xe78284,
                0xa5adce,
            ),
            (
                Theme::Latte,
                0x4c4f69,
                0xeff1f5,
                0x5c5f77,
                0xd20f39,
                0xbcc0cc,
            ),
        ];
        for (theme, fg, bg, black, red, bright_white) in themes {
            let config = Config {
                theme_mode: crate::config::ThemeMode::Fixed(theme),
                cursor: crate::config::CursorConfig {
                    color: Some(0x123456),
                    ..crate::config::CursorConfig::default()
                },
                ..Config::default()
            };
            let defaults = defaults(&config, ColorScheme::Dark);
            assert!(defaults.iter().all(Option::is_some));
            assert_eq!(resolve(Color::Foreground, &defaults), fg);
            assert_eq!(resolve(Color::Background, &defaults), bg);
            assert_eq!(resolve(Color::Cursor, &defaults), 0x123456);
            assert_eq!(resolve(Color::Indexed(0), &defaults), black);
            assert_eq!(resolve(Color::Indexed(1), &defaults), red);
            assert_eq!(resolve(Color::Indexed(15), &defaults), bright_white);
            assert_eq!(resolve(Color::Indexed(196), &defaults), 0xff0000);
            assert_eq!(resolve(Color::Indexed(232), &defaults), 0x080808);
        }

        let auto = Config::default();
        assert_eq!(
            resolve(Color::Cursor, &defaults(&auto, ColorScheme::Dark)),
            0xffffff
        );
        assert_eq!(
            resolve(Color::Cursor, &defaults(&auto, ColorScheme::Light)),
            0x4c4f69
        );
    }
}
