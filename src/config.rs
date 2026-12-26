use std::env;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use winit::keyboard::{Key, ModifiersState, NamedKey};

use crate::model::CursorShape;
use crate::palette::{accent, cursor_color};

const MAX_CONFIG_BYTES: usize = 64 * 1024;

const FUNCTION_KEYS: [NamedKey; 35] = [
    NamedKey::F1,
    NamedKey::F2,
    NamedKey::F3,
    NamedKey::F4,
    NamedKey::F5,
    NamedKey::F6,
    NamedKey::F7,
    NamedKey::F8,
    NamedKey::F9,
    NamedKey::F10,
    NamedKey::F11,
    NamedKey::F12,
    NamedKey::F13,
    NamedKey::F14,
    NamedKey::F15,
    NamedKey::F16,
    NamedKey::F17,
    NamedKey::F18,
    NamedKey::F19,
    NamedKey::F20,
    NamedKey::F21,
    NamedKey::F22,
    NamedKey::F23,
    NamedKey::F24,
    NamedKey::F25,
    NamedKey::F26,
    NamedKey::F27,
    NamedKey::F28,
    NamedKey::F29,
    NamedKey::F30,
    NamedKey::F31,
    NamedKey::F32,
    NamedKey::F33,
    NamedKey::F34,
    NamedKey::F35,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ColorScheme {
    #[default]
    Dark,
    Light,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Theme {
    #[default]
    Mocha,
    Macchiato,
    Frappe,
    Latte,
}

impl Theme {
    pub fn is_light(self) -> bool {
        matches!(self, Self::Latte)
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "catppuccin-mocha" => Some(Self::Mocha),
            "catppuccin-macchiato" => Some(Self::Macchiato),
            "catppuccin-frappe" => Some(Self::Frappe),
            "catppuccin-latte" => Some(Self::Latte),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ThemeMode {
    #[default]
    Auto,
    Dark,
    Light,
    Fixed(Theme),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Accent {
    Named(String),
    Rgb(u32),
}

impl Default for Accent {
    fn default() -> Self {
        Self::Named("blue".to_owned())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedTheme {
    pub theme: Theme,
    pub accent: u32,
    pub cursor_color: u32,
}

impl ResolvedTheme {
    pub fn is_light(self) -> bool {
        self.theme.is_light()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Padding {
    pub x: u16,
    pub y: u16,
}

impl Default for Padding {
    fn default() -> Self {
        Self { x: 8, y: 8 }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CursorConfig {
    pub shape: CursorShape,
    /// Explicit `#RRGGBB` cursor color, or `None` for automatic per-theme contrast.
    pub color: Option<u32>,
    pub blink: bool,
    pub blink_rate: u16,
    pub beam_width: u16,
    pub beam_height_percent: u8,
    pub unfocused_blink: bool,
    pub unfocused_shape: Option<CursorShape>,
    pub trail_threshold: u16,
    pub trail_duration: u16,
}

impl Default for CursorConfig {
    fn default() -> Self {
        Self {
            shape: CursorShape::Beam,
            color: None,
            blink: true,
            blink_rate: 550,
            beam_width: 2,
            beam_height_percent: 95,
            unfocused_blink: false,
            unfocused_shape: Some(CursorShape::Hollow),
            trail_threshold: 2,
            trail_duration: 180,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shortcut {
    Copy,
    Paste,
    PastePrimary,
    ScrollUp,
    ScrollDown,
    Zoom(i32),
    UrlMode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Copy,
    Paste,
    PastePrimary,
    ScrollUp,
    ScrollDown,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    UrlMode,
}

impl Action {
    const COUNT: usize = 9;
    const ALL: [Self; Self::COUNT] = [
        Self::Copy,
        Self::Paste,
        Self::PastePrimary,
        Self::ScrollUp,
        Self::ScrollDown,
        Self::ZoomIn,
        Self::ZoomOut,
        Self::ZoomReset,
        Self::UrlMode,
    ];

    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "copy" => Self::Copy,
            "paste" => Self::Paste,
            "paste-primary" => Self::PastePrimary,
            "scroll-up" => Self::ScrollUp,
            "scroll-down" => Self::ScrollDown,
            "zoom-in" => Self::ZoomIn,
            "zoom-out" => Self::ZoomOut,
            "zoom-reset" => Self::ZoomReset,
            "url-mode" => Self::UrlMode,
            _ => return None,
        })
    }

    fn index(self) -> usize {
        self as usize
    }

    fn from_index(index: usize) -> Self {
        Self::ALL[index]
    }

    fn shortcut(self) -> Shortcut {
        match self {
            Self::Copy => Shortcut::Copy,
            Self::Paste => Shortcut::Paste,
            Self::PastePrimary => Shortcut::PastePrimary,
            Self::ScrollUp => Shortcut::ScrollUp,
            Self::ScrollDown => Shortcut::ScrollDown,
            Self::ZoomIn => Shortcut::Zoom(1),
            Self::ZoomOut => Shortcut::Zoom(-1),
            Self::ZoomReset => Shortcut::Zoom(0),
            Self::UrlMode => Shortcut::UrlMode,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeySpec {
    Character(char),
    Named(NamedKey),
}

impl KeySpec {
    fn matches(self, key: &Key) -> bool {
        match (self, key) {
            (Self::Character(expected), Key::Character(actual)) => {
                let mut chars = actual.chars();
                match (chars.next(), chars.next()) {
                    (Some(ch), None) if expected.is_ascii_alphabetic() => {
                        ch.eq_ignore_ascii_case(&expected)
                    }
                    (Some(ch), None) => ch == expected,
                    _ => false,
                }
            }
            (Self::Named(expected), Key::Named(actual)) => *actual == expected,
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
struct Mods {
    shift: bool,
    alt: bool,
    ctrl: bool,
    super_key: bool,
}

impl Mods {
    fn from_state(mods: ModifiersState) -> Self {
        Self {
            shift: mods.shift_key(),
            alt: mods.alt_key(),
            ctrl: mods.control_key(),
            super_key: mods.super_key(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
enum Binding {
    #[default]
    Default,
    None,
    Custom {
        key: KeySpec,
        mods: Mods,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shortcuts {
    bindings: [Binding; Action::COUNT],
}

impl Default for Shortcuts {
    fn default() -> Self {
        Self {
            bindings: [Binding::Default; Action::COUNT],
        }
    }
}

impl Shortcuts {
    fn set(&mut self, name: &str, value: &str) -> Result<(), String> {
        let action = Action::parse(name).ok_or_else(|| format!("unknown shortcut: {name}"))?;
        let binding = if value.eq_ignore_ascii_case("none") {
            Binding::None
        } else {
            let (mods, key) = parse_shortcut(value)?;
            Binding::Custom { key, mods }
        };
        self.bindings[action.index()] = binding;
        Ok(())
    }

    fn default_paste(&self) -> bool {
        self.bindings[Action::Paste.index()] == Binding::Default
    }

    fn match_key(&self, key: &Key, mods: ModifiersState) -> Option<Shortcut> {
        let mods = Mods::from_state(mods);
        for (index, binding) in self.bindings.iter().enumerate() {
            if let Binding::Custom {
                key: expected,
                mods: expected_mods,
            } = binding
                && *expected_mods == mods
                && expected.matches(key)
            {
                return Some(Action::from_index(index).shortcut());
            }
        }
        let action = default_action(key, mods)?;
        (self.bindings[action.index()] == Binding::Default).then_some(action.shortcut())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub font: String,
    pub padding: Padding,
    pub theme_mode: ThemeMode,
    pub dark_theme: Theme,
    pub light_theme: Theme,
    pub accent: Accent,
    pub cursor: CursorConfig,
    pub shortcuts: Shortcuts,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            font: "Monospace 12".to_owned(),
            padding: Padding::default(),
            theme_mode: ThemeMode::Auto,
            dark_theme: Theme::Mocha,
            light_theme: Theme::Latte,
            accent: Accent::default(),
            cursor: CursorConfig::default(),
            shortcuts: Shortcuts::default(),
        }
    }
}

impl Config {
    pub fn load(explicit: Option<&Path>) -> Result<Self, String> {
        load_with_env(
            explicit,
            env::var_os("XDG_CONFIG_HOME").as_deref(),
            env::var_os("HOME").as_deref(),
        )
    }

    pub fn follows_system_theme(&self) -> bool {
        self.theme_mode == ThemeMode::Auto
    }

    pub fn resolve_theme(&self, scheme: ColorScheme) -> ResolvedTheme {
        let theme = match self.theme_mode {
            ThemeMode::Auto => match scheme {
                ColorScheme::Dark => self.dark_theme,
                ColorScheme::Light => self.light_theme,
            },
            ThemeMode::Dark => self.dark_theme,
            ThemeMode::Light => self.light_theme,
            ThemeMode::Fixed(theme) => theme,
        };
        let accent = match &self.accent {
            Accent::Named(name) => accent(theme, name).unwrap_or(0x89b4fa),
            Accent::Rgb(rgb) => *rgb,
        };
        let cursor_color = self.cursor.color.unwrap_or_else(|| cursor_color(theme));
        ResolvedTheme {
            theme,
            accent,
            cursor_color,
        }
    }

    pub fn shortcut(&self, key: &Key, mods: ModifiersState) -> Option<Shortcut> {
        self.shortcuts.match_key(key, mods)
    }

    pub fn default_paste(&self) -> bool {
        self.shortcuts.default_paste()
    }
}

fn default_path(xdg_config_home: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    if let Some(dir) = xdg_config_home {
        let dir = Path::new(dir);
        if dir.is_absolute() {
            return Some(dir.join("xt").join("xt.ini"));
        }
    }
    let home = Path::new(home?);
    home.is_absolute()
        .then(|| home.join(".config").join("xt").join("xt.ini"))
}

fn load_with_env(
    explicit: Option<&Path>,
    xdg_config_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Result<Config, String> {
    let (path, optional) = match explicit {
        Some(path) => (Some(path.to_path_buf()), false),
        None => (default_path(xdg_config_home, home), true),
    };
    let Some(path) = path else {
        return Ok(Config::default());
    };
    let file = match File::open(&path) {
        Ok(file) => file,
        Err(err) if optional && err.kind() == io::ErrorKind::NotFound => {
            return Ok(Config::default());
        }
        Err(err) => return Err(format!("{}: {err}", path.display())),
    };
    let mut bytes = Vec::new();
    if let Err(err) = file
        .take(MAX_CONFIG_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
    {
        return Err(format!("{}: {err}", path.display()));
    }
    if bytes.len() > MAX_CONFIG_BYTES {
        return Err(format!(
            "{}: config exceeds {MAX_CONFIG_BYTES} bytes",
            path.display()
        ));
    }
    let text = match std::str::from_utf8(&bytes) {
        Ok(text) => text,
        Err(err) => {
            let line = 1 + bytes[..err.valid_up_to()]
                .iter()
                .filter(|&&byte| byte == b'\n')
                .count();
            return Err(format!("{}:{line}: invalid UTF-8", path.display()));
        }
    };
    parse(text).map_err(|err| format!("{}:{}: {}", path.display(), err.line, err.message))
}

#[derive(Debug, PartialEq, Eq)]
struct ParseError {
    line: usize,
    message: String,
}

impl ParseError {
    fn new(line: usize, message: impl Into<String>) -> Self {
        Self {
            line,
            message: message.into(),
        }
    }
}

#[derive(Clone, Copy)]
enum Section {
    Main,
    Cursor,
    KeyBindings,
}

fn parse(text: &str) -> Result<Config, ParseError> {
    let mut config = Config::default();
    let mut section = Section::Main;

    for (index, raw) in text.split('\n').enumerate() {
        let line_no = index + 1;
        let line = raw.trim_matches([' ', '\t', '\r']);
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(section_name) = line.strip_prefix('[') {
            let Some(section_name) = section_name.strip_suffix(']') else {
                return Err(ParseError::new(line_no, "unknown section"));
            };
            section = match section_name {
                "main" => Section::Main,
                "cursor" => Section::Cursor,
                "key-bindings" => Section::KeyBindings,
                _ => return Err(ParseError::new(line_no, "unknown section")),
            };
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(ParseError::new(line_no, "expected key=value"));
        };
        let key = key.trim_end_matches([' ', '\t']);
        let value = value.trim_start_matches([' ', '\t']);
        if value.is_empty() || value.as_bytes().contains(&0) {
            return Err(ParseError::new(line_no, "invalid value"));
        }
        match section {
            Section::Main => match key {
                "font" => config.font = value.to_owned(),
                "padding" => {
                    config.padding = parse_padding(value)
                        .map_err(|message| ParseError::new(line_no, message))?;
                }
                "theme" => {
                    config.theme_mode = match value {
                        "auto" => ThemeMode::Auto,
                        "dark" => ThemeMode::Dark,
                        "light" => ThemeMode::Light,
                        _ => Theme::parse(value).map(ThemeMode::Fixed).ok_or_else(|| {
                            ParseError::new(line_no, format!("unknown theme: {value}"))
                        })?,
                    };
                }
                "dark-theme" => {
                    config.dark_theme = Theme::parse(value).ok_or_else(|| {
                        ParseError::new(line_no, format!("unknown dark-theme: {value}"))
                    })?;
                }
                "light-theme" => {
                    config.light_theme = Theme::parse(value).ok_or_else(|| {
                        ParseError::new(line_no, format!("unknown light-theme: {value}"))
                    })?;
                }
                "accent" => {
                    config.accent = if value.starts_with('#') {
                        Accent::Rgb(parse_hex(value).ok_or_else(|| {
                            ParseError::new(line_no, format!("invalid accent: {value}"))
                        })?)
                    } else {
                        if accent(Theme::Mocha, value).is_none() {
                            return Err(ParseError::new(
                                line_no,
                                format!("invalid accent: {value}"),
                            ));
                        }
                        Accent::Named(value.to_owned())
                    };
                }
                _ => {
                    return Err(ParseError::new(
                        line_no,
                        format!("unknown main option: {key}"),
                    ));
                }
            },
            Section::Cursor => {
                parse_cursor_option(&mut config.cursor, key, value)
                    .map_err(|message| ParseError::new(line_no, message))?;
            }
            Section::KeyBindings => {
                config
                    .shortcuts
                    .set(key, value)
                    .map_err(|message| ParseError::new(line_no, message))?;
            }
        }
    }

    Ok(config)
}

fn parse_cursor_option(cursor: &mut CursorConfig, key: &str, value: &str) -> Result<(), String> {
    match key {
        "style" => cursor.shape = parse_cursor_shape(value)?,
        "color" => {
            cursor.color = if value == "auto" {
                None
            } else {
                Some(parse_hex(value).ok_or_else(|| format!("invalid cursor color: {value}"))?)
            };
        }
        "blink" => {
            cursor.blink = match value {
                "yes" => true,
                "no" => false,
                _ => return Err(format!("expected yes or no: {value}")),
            };
        }
        "blink-rate" => {
            let rate = parse_number(value)?;
            if rate == 0 {
                return Err("blink rate must be greater than zero".to_owned());
            }
            cursor.blink_rate = rate;
        }
        "beam-width" => {
            let width = parse_number(value)?;
            if width == 0 {
                return Err("beam width must be greater than zero".to_owned());
            }
            cursor.beam_width = width;
        }
        "beam-height" => {
            let Some(percent) = value.strip_suffix('%') else {
                return Err("expected beam height percent".to_owned());
            };
            if percent.is_empty() {
                return Err("expected beam height percent".to_owned());
            }
            let percent = parse_number(percent)?;
            if percent == 0 || percent > 100 {
                return Err(format!("invalid beam height: {value}"));
            }
            cursor.beam_height_percent = percent as u8;
        }
        "unfocused" => {
            cursor.unfocused_blink = match value {
                "steady" => false,
                "blink" => true,
                _ => return Err(format!("expected steady or blink: {value}")),
            };
        }
        "unfocused-style" => {
            cursor.unfocused_shape = if value == "same" {
                None
            } else {
                Some(parse_cursor_shape(value)?)
            };
        }
        "trail-threshold" => cursor.trail_threshold = parse_number(value)?,
        "trail-duration" => cursor.trail_duration = parse_number(value)?,
        _ => return Err(format!("unknown cursor option: {key}")),
    }
    Ok(())
}

fn parse_cursor_shape(value: &str) -> Result<CursorShape, String> {
    match value {
        "block" => Ok(CursorShape::Block),
        "beam" => Ok(CursorShape::Beam),
        "underline" => Ok(CursorShape::Underline),
        "hollow" => Ok(CursorShape::Hollow),
        _ => Err(format!("invalid cursor style: {value}")),
    }
}

fn parse_padding(value: &str) -> Result<Padding, String> {
    if let Some((x, y)) = value.split_once('x') {
        let x = parse_number(x).map_err(|_| format!("invalid padding: {value}"))?;
        let y = parse_number(y).map_err(|_| format!("invalid padding: {value}"))?;
        Ok(Padding { x, y })
    } else {
        let n = parse_number(value).map_err(|_| format!("invalid padding: {value}"))?;
        Ok(Padding { x: n, y: n })
    }
}

fn parse_number(value: &str) -> Result<u16, String> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!("expected non-negative integer: {value}"));
    }
    value
        .parse::<u16>()
        .map_err(|_| format!("value out of range: {value}"))
}

fn parse_hex(value: &str) -> Option<u32> {
    let digits = value.strip_prefix('#')?;
    if digits.len() != 6 || !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(digits, 16).ok()
}

fn parse_shortcut(value: &str) -> Result<(Mods, KeySpec), String> {
    let mut parts = value.split('+');
    let key_name = parts.next_back().unwrap_or("");
    let mut mods = Mods::default();
    for part in parts {
        match part.to_ascii_lowercase().as_str() {
            "shift" if !mods.shift => mods.shift = true,
            "alt" if !mods.alt => mods.alt = true,
            "ctrl" if !mods.ctrl => mods.ctrl = true,
            "super" if !mods.super_key => mods.super_key = true,
            _ => return Err(format!("invalid shortcut: {value}")),
        }
    }
    if mods == Mods::default() {
        return Err(format!("invalid shortcut: {value} (expected a modifier)"));
    }
    let key = parse_key(key_name).ok_or_else(|| format!("invalid shortcut: {value}"))?;
    Ok((mods, key))
}

fn parse_key(name: &str) -> Option<KeySpec> {
    if name.is_empty() {
        return None;
    }
    let mut chars = name.chars();
    if let (Some(ch), None) = (chars.next(), chars.next()) {
        return Some(KeySpec::Character(ch));
    }
    let lower = name.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix('f')
        && let Ok(number) = rest.parse::<usize>()
        && let Some(key) = number
            .checked_sub(1)
            .and_then(|index| FUNCTION_KEYS.get(index))
    {
        return Some(KeySpec::Named(*key));
    }
    let named = match lower.as_str() {
        "page_up" | "pageup" | "kp_page_up" => NamedKey::PageUp,
        "page_down" | "pagedown" | "kp_page_down" => NamedKey::PageDown,
        "insert" | "kp_insert" => NamedKey::Insert,
        "delete" | "kp_delete" => NamedKey::Delete,
        "home" | "kp_home" => NamedKey::Home,
        "end" | "kp_end" => NamedKey::End,
        "backspace" | "back_space" => NamedKey::Backspace,
        "tab" => NamedKey::Tab,
        "return" | "enter" | "kp_enter" => NamedKey::Enter,
        "escape" | "esc" => NamedKey::Escape,
        "space" => NamedKey::Space,
        "up" | "kp_up" => NamedKey::ArrowUp,
        "down" | "kp_down" => NamedKey::ArrowDown,
        "left" | "kp_left" => NamedKey::ArrowLeft,
        "right" | "kp_right" => NamedKey::ArrowRight,
        "plus" | "kp_add" => return Some(KeySpec::Character('+')),
        "minus" | "kp_subtract" => return Some(KeySpec::Character('-')),
        "underscore" => return Some(KeySpec::Character('_')),
        "equal" | "kp_equal" => return Some(KeySpec::Character('=')),
        "parenright" => return Some(KeySpec::Character(')')),
        "parenleft" => return Some(KeySpec::Character('(')),
        "comma" => return Some(KeySpec::Character(',')),
        "period" | "kp_decimal" => return Some(KeySpec::Character('.')),
        "slash" | "kp_divide" => return Some(KeySpec::Character('/')),
        "backslash" => return Some(KeySpec::Character('\\')),
        "semicolon" => return Some(KeySpec::Character(';')),
        "apostrophe" => return Some(KeySpec::Character('\'')),
        "grave" => return Some(KeySpec::Character('`')),
        "asciitilde" => return Some(KeySpec::Character('~')),
        "exclam" => return Some(KeySpec::Character('!')),
        "at" => return Some(KeySpec::Character('@')),
        "numbersign" => return Some(KeySpec::Character('#')),
        "dollar" => return Some(KeySpec::Character('$')),
        "percent" => return Some(KeySpec::Character('%')),
        "asciicircum" => return Some(KeySpec::Character('^')),
        "ampersand" => return Some(KeySpec::Character('&')),
        "asterisk" | "kp_multiply" => return Some(KeySpec::Character('*')),
        "quotedbl" => return Some(KeySpec::Character('"')),
        "less" => return Some(KeySpec::Character('<')),
        "greater" => return Some(KeySpec::Character('>')),
        "question" => return Some(KeySpec::Character('?')),
        "colon" => return Some(KeySpec::Character(':')),
        "bar" => return Some(KeySpec::Character('|')),
        "braceleft" => return Some(KeySpec::Character('{')),
        "braceright" => return Some(KeySpec::Character('}')),
        "bracketleft" => return Some(KeySpec::Character('[')),
        "bracketright" => return Some(KeySpec::Character(']')),
        _ => {
            if let Some(digit) = lower.strip_prefix("kp_")
                && digit.len() == 1
                && let Some(ch) = digit.chars().next()
                && ch.is_ascii_digit()
            {
                return Some(KeySpec::Character(ch));
            }
            return None;
        }
    };
    Some(KeySpec::Named(named))
}

fn default_action(key: &Key, mods: Mods) -> Option<Action> {
    if mods.alt || mods.super_key {
        return None;
    }
    if mods.ctrl {
        let Key::Character(chars) = key else {
            return None;
        };
        let text = chars.as_str();
        if text == "0" || (mods.shift && text == ")") {
            return Some(Action::ZoomReset);
        }
        if !mods.shift {
            return None;
        }
        match text {
            "-" | "_" => Some(Action::ZoomOut),
            "+" | "=" => Some(Action::ZoomIn),
            _ if text.eq_ignore_ascii_case("c") => Some(Action::Copy),
            _ if text.eq_ignore_ascii_case("v") => Some(Action::Paste),
            _ if text.eq_ignore_ascii_case("o") => Some(Action::UrlMode),
            _ => None,
        }
    } else if mods.shift {
        match key {
            Key::Named(NamedKey::Insert) => Some(Action::PastePrimary),
            Key::Named(NamedKey::PageUp) => Some(Action::ScrollUp),
            Key::Named(NamedKey::PageDown) => Some(Action::ScrollDown),
            _ => None,
        }
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const CTRL: ModifiersState = ModifiersState::CONTROL;
    const SHIFT: ModifiersState = ModifiersState::SHIFT;
    const ALT: ModifiersState = ModifiersState::ALT;
    const SUPER: ModifiersState = ModifiersState::SUPER;

    fn character(text: &str) -> Key {
        Key::Character(text.into())
    }

    fn named(key: NamedKey) -> Key {
        Key::Named(key)
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = env::temp_dir().join(format!(
                "xt-config-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).expect("create temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn defaults_and_full_parse_match_zoot() {
        let config = Config::default();
        assert_eq!(config.font, "Monospace 12");
        assert_eq!(config.padding, Padding { x: 8, y: 8 });
        assert_eq!(config.theme_mode, ThemeMode::Auto);
        assert_eq!(config.dark_theme, Theme::Mocha);
        assert_eq!(config.light_theme, Theme::Latte);
        assert!(config.follows_system_theme());
        assert_eq!(
            config.resolve_theme(ColorScheme::Dark),
            ResolvedTheme {
                theme: Theme::Mocha,
                accent: 0x89b4fa,
                cursor_color: 0xffffff,
            }
        );
        assert_eq!(
            config.resolve_theme(ColorScheme::Light),
            ResolvedTheme {
                theme: Theme::Latte,
                accent: 0x1e66f5,
                cursor_color: 0x4c4f69,
            }
        );
        assert_eq!(
            config.cursor,
            CursorConfig {
                shape: CursorShape::Beam,
                color: None,
                blink: true,
                blink_rate: 550,
                beam_width: 2,
                beam_height_percent: 95,
                unfocused_blink: false,
                unfocused_shape: Some(CursorShape::Hollow),
                trail_threshold: 2,
                trail_duration: 180,
            }
        );

        let config = parse(
            "[main]\r\nfont = Iosevka Term 14\r\naccent=blue\ntheme=catppuccin-latte\n[cursor]\nunfocused-style=same\nunfocused=blink\ntrail-duration=0",
        )
        .unwrap();
        assert_eq!(config.font, "Iosevka Term 14");
        assert_eq!(config.theme_mode, ThemeMode::Fixed(Theme::Latte));
        assert!(!config.follows_system_theme());
        assert_eq!(
            config.resolve_theme(ColorScheme::Dark),
            ResolvedTheme {
                theme: Theme::Latte,
                accent: 0x1e66f5,
                cursor_color: 0x4c4f69,
            }
        );
        assert_eq!(config.cursor.unfocused_shape, None);
        assert!(config.cursor.unfocused_blink);
        assert_eq!(config.cursor.trail_duration, 0);

        let config = parse(
            "[cursor]\nstyle=block\ncolor=#ABCDEF\nblink=no\nblink-rate=100\nbeam-width=3\nbeam-height=80%\nunfocused=blink\nunfocused-style=underline\ntrail-threshold=4\ntrail-duration=250",
        )
        .unwrap();
        assert_eq!(config.cursor.shape, CursorShape::Block);
        assert_eq!(config.cursor.color, Some(0xabcdef));
        assert!(!config.cursor.blink);
        assert_eq!(config.cursor.blink_rate, 100);
        assert_eq!(config.cursor.beam_width, 3);
        assert_eq!(config.cursor.beam_height_percent, 80);
        assert!(config.cursor.unfocused_blink);
        assert_eq!(config.cursor.unfocused_shape, Some(CursorShape::Underline));
        assert_eq!(config.cursor.trail_threshold, 4);
        assert_eq!(config.cursor.trail_duration, 250);

        let auto_cursor = parse("[cursor]\ncolor=#123456\ncolor=auto\n").unwrap();
        assert_eq!(auto_cursor.cursor.color, None);

        assert_eq!(
            parse("[main]\naccent=#123aBc\n")
                .unwrap()
                .resolve_theme(ColorScheme::Dark)
                .accent,
            0x123abc
        );

        assert_eq!(
            parse("[main]\npadding=0x0\n").unwrap().padding,
            Padding { x: 0, y: 0 }
        );
        assert_eq!(
            parse("[main]\npadding=12x4\n").unwrap().padding,
            Padding { x: 12, y: 4 }
        );
        assert_eq!(
            parse("[main]\npadding=4\n").unwrap().padding,
            Padding { x: 4, y: 4 }
        );
    }

    #[test]
    fn theme_modes_and_dark_light_variants_resolve_properly() {
        let config = parse(
            "[main]\ntheme=auto\ndark-theme=catppuccin-macchiato\nlight-theme=catppuccin-frappe\naccent=red\n",
        )
        .unwrap();
        assert!(config.follows_system_theme());
        assert_eq!(
            config.resolve_theme(ColorScheme::Dark),
            ResolvedTheme {
                theme: Theme::Macchiato,
                accent: 0xed8796,
                cursor_color: 0xffffff,
            }
        );
        assert_eq!(
            config.resolve_theme(ColorScheme::Light),
            ResolvedTheme {
                theme: Theme::Frappe,
                accent: 0xe78284,
                cursor_color: 0xffffff,
            }
        );

        let forced_dark = parse(
            "[main]\ntheme=dark\ndark-theme=catppuccin-frappe\nlight-theme=catppuccin-latte\n",
        )
        .unwrap();
        assert!(!forced_dark.follows_system_theme());
        assert_eq!(
            forced_dark.resolve_theme(ColorScheme::Light).theme,
            Theme::Frappe
        );

        let forced_light = parse(
            "[main]\ntheme=light\ndark-theme=catppuccin-mocha\nlight-theme=catppuccin-latte\n",
        )
        .unwrap();
        assert!(!forced_light.follows_system_theme());
        assert_eq!(
            forced_light.resolve_theme(ColorScheme::Dark).theme,
            Theme::Latte
        );
        assert!(forced_light.resolve_theme(ColorScheme::Dark).is_light());

        let fixed_rgb_cursor =
            parse("[main]\ntheme=auto\naccent=#112233\n[cursor]\ncolor=#445566\n").unwrap();
        assert_eq!(
            fixed_rgb_cursor.resolve_theme(ColorScheme::Light),
            ResolvedTheme {
                theme: Theme::Latte,
                accent: 0x112233,
                cursor_color: 0x445566,
            }
        );
    }

    #[test]
    fn default_shortcuts_match_app_behavior() {
        let config = Config::default();
        assert_eq!(
            config.shortcut(&character("c"), CTRL | SHIFT),
            Some(Shortcut::Copy)
        );
        assert_eq!(
            config.shortcut(&character("C"), CTRL | SHIFT),
            Some(Shortcut::Copy)
        );
        assert_eq!(
            config.shortcut(&character("v"), CTRL | SHIFT),
            Some(Shortcut::Paste)
        );
        assert_eq!(
            config.shortcut(&named(NamedKey::Insert), SHIFT),
            Some(Shortcut::PastePrimary)
        );
        assert_eq!(
            config.shortcut(&named(NamedKey::PageUp), SHIFT),
            Some(Shortcut::ScrollUp)
        );
        assert_eq!(
            config.shortcut(&named(NamedKey::PageDown), SHIFT),
            Some(Shortcut::ScrollDown)
        );
        assert_eq!(
            config.shortcut(&character("0"), CTRL),
            Some(Shortcut::Zoom(0))
        );
        assert_eq!(
            config.shortcut(&character(")"), CTRL | SHIFT),
            Some(Shortcut::Zoom(0))
        );
        assert_eq!(
            config.shortcut(&character("+"), CTRL | SHIFT),
            Some(Shortcut::Zoom(1))
        );
        assert_eq!(
            config.shortcut(&character("="), CTRL | SHIFT),
            Some(Shortcut::Zoom(1))
        );
        assert_eq!(
            config.shortcut(&character("-"), CTRL | SHIFT),
            Some(Shortcut::Zoom(-1))
        );
        assert_eq!(
            config.shortcut(&character("_"), CTRL | SHIFT),
            Some(Shortcut::Zoom(-1))
        );
        assert_eq!(config.shortcut(&character("c"), CTRL), None);
        assert_eq!(config.shortcut(&character("c"), SHIFT), None);
        assert_eq!(config.shortcut(&character("c"), CTRL | SHIFT | ALT), None);
        assert_eq!(
            config.shortcut(&character("o"), CTRL | SHIFT),
            Some(Shortcut::UrlMode)
        );
        assert_eq!(
            config.shortcut(&character("O"), CTRL | SHIFT),
            Some(Shortcut::UrlMode)
        );
        assert_eq!(config.shortcut(&character("o"), CTRL), None);
        assert_eq!(config.shortcut(&character("o"), SHIFT), None);
        assert_eq!(
            config.shortcut(&named(NamedKey::PageUp), CTRL | SHIFT),
            None
        );
        assert!(config.default_paste());
    }

    #[test]
    fn shortcuts_rebind_disable_and_keep_explicit_precedence() {
        let config = parse(
            "[key-bindings]\ncopy=Super+Shift+X\npaste=Ctrl+F8\nzoom-in=none\nzoom-out=Ctrl+Shift+underscore\n",
        )
        .unwrap();
        assert_eq!(
            config.shortcut(&character("X"), SUPER | SHIFT),
            Some(Shortcut::Copy)
        );
        assert_eq!(config.shortcut(&character("c"), CTRL | SHIFT), None);
        assert_eq!(
            config.shortcut(&named(NamedKey::F8), CTRL),
            Some(Shortcut::Paste)
        );
        assert_eq!(config.shortcut(&character("v"), CTRL | SHIFT), None);
        assert!(!config.default_paste());
        assert_eq!(config.shortcut(&character("+"), CTRL | SHIFT), None);
        assert_eq!(config.shortcut(&character("="), CTRL | SHIFT), None);
        assert_eq!(
            config.shortcut(&character("_"), CTRL | SHIFT),
            Some(Shortcut::Zoom(-1))
        );
        assert_eq!(config.shortcut(&character("-"), CTRL | SHIFT), None);

        let disabled = parse("[key-bindings]\npaste=none\n").unwrap();
        assert_eq!(disabled.shortcut(&character("v"), CTRL | SHIFT), None);
        assert!(!disabled.default_paste());

        let url = parse("[key-bindings]\nurl-mode=Ctrl+Shift+U\n").unwrap();
        assert_eq!(
            url.shortcut(&character("u"), CTRL | SHIFT),
            Some(Shortcut::UrlMode)
        );
        assert_eq!(url.shortcut(&character("o"), CTRL | SHIFT), None);
        let url_disabled = parse("[key-bindings]\nurl-mode=none\n").unwrap();
        assert_eq!(url_disabled.shortcut(&character("o"), CTRL | SHIFT), None);

        let precedence = parse("[key-bindings]\ncopy=Ctrl+Shift+V\n").unwrap();
        assert_eq!(
            precedence.shortcut(&character("v"), CTRL | SHIFT),
            Some(Shortcut::Copy)
        );
    }

    #[test]
    fn invalid_options_and_shortcuts_report_lines() {
        let cases = [
            ("[key-bindings]\noops=none", "unknown shortcut"),
            ("[key-bindings]\nshow-links=none", "unknown shortcut"),
            ("[key-bindings]\ncopy=Ctrl+NoSuchKeysym", "invalid shortcut"),
            ("[key-bindings]\ncopy=Ctrl+Ctrl+C", "invalid shortcut"),
            ("[key-bindings]\ncopy=Ctrl+", "invalid shortcut"),
            ("[key-bindings]\nurl-mode=o", "invalid shortcut"),
            ("[key-bindings]\ncopy=F8", "invalid shortcut"),
            ("[key-bindings]\npaste=space", "invalid shortcut"),
            ("[main]\ntheme=bad", "unknown theme"),
            ("[main]\ndark-theme=auto", "unknown dark-theme"),
            ("[main]\nlight-theme=dark", "unknown light-theme"),
            ("[main]\npadding=4X2", "invalid padding"),
            ("[main]\npadding=4x", "invalid padding"),
            ("[main]\npadding=x4", "invalid padding"),
            ("[main]\npadding=1x2x3", "invalid padding"),
            ("[main]\npadding=65536x0", "invalid padding"),
            ("[main]\npadding=-1x2", "invalid padding"),
            ("[main]\naccent=bad", "invalid accent"),
            ("[main]\naccent=#fffffg", "invalid accent"),
            ("[main]\nunknown=yes", "unknown main option"),
            ("[cursor]\nstyle=bad", "invalid cursor style"),
            ("[cursor]\ncolor=#fffffg", "invalid cursor color"),
            ("[cursor]\nblink=maybe", "expected yes or no"),
            ("[cursor]\nblink-rate=0", "blink rate"),
            ("[cursor]\nblink-rate=65536", "out of range"),
            ("[cursor]\nbeam-width=0", "beam width"),
            ("[cursor]\nbeam-height=95", "beam height percent"),
            ("[cursor]\nbeam-height=0%", "invalid beam height"),
            ("[cursor]\nbeam-height=101%", "invalid beam height"),
            ("[cursor]\nunfocused=maybe", "steady or blink"),
            ("[cursor]\ntrail-time=125", "unknown cursor option"),
            ("\n[other]\nfont=x", "unknown section"),
            ("[main]\nfont", "expected key=value"),
            ("[main]\nfont=", "invalid value"),
        ];
        for (text, expected) in cases {
            let err = parse(text).unwrap_err();
            assert_eq!(err.line, 2, "{text}: {err:?}");
            assert!(err.message.contains(expected), "{text}: {err:?}");
        }
    }

    #[test]
    fn paths_and_loading_do_not_depend_on_real_home() {
        assert_eq!(
            default_path(Some(OsStr::new("/xdg")), Some(OsStr::new("/home/user"))),
            Some(PathBuf::from("/xdg/xt/xt.ini"))
        );
        assert_eq!(
            default_path(Some(OsStr::new("relative")), Some(OsStr::new("/home/user"))),
            Some(PathBuf::from("/home/user/.config/xt/xt.ini"))
        );
        assert_eq!(
            default_path(Some(OsStr::new("relative")), Some(OsStr::new("home"))),
            None
        );
        assert_eq!(default_path(None, None), None);

        let dir = TempDir::new();
        let xdg = dir.path().join("xdg");
        std::fs::create_dir(&xdg).unwrap();
        let config_dir = xdg.join("xt");
        std::fs::create_dir(&config_dir).unwrap();
        let config_path = config_dir.join("xt.ini");
        std::fs::write(&config_path, "[main]\nfont = Test 10\n").unwrap();
        let loaded = load_with_env(None, Some(xdg.as_os_str()), None).unwrap();
        assert_eq!(loaded.font, "Test 10");
        let missing_xdg = dir.path().join("missing");
        assert_eq!(
            load_with_env(None, Some(missing_xdg.as_os_str()), None).unwrap(),
            Config::default()
        );

        let missing = dir.path().join("missing.ini");
        let err = load_with_env(Some(&missing), None, None).unwrap_err();
        assert!(err.contains(&missing.display().to_string()), "{err}");

        std::fs::write(&config_path, "[main]\ntheme=bad\n").unwrap();
        let err = load_with_env(Some(&config_path), None, None).unwrap_err();
        let expected = format!("{}:2:", config_path.display());
        assert!(err.starts_with(&expected), "{err}");

        std::fs::write(&config_path, vec![b'#'; MAX_CONFIG_BYTES + 1]).unwrap();
        let err = load_with_env(Some(&config_path), None, None).unwrap_err();
        assert!(err.contains("exceeds"), "{err}");

        std::fs::write(&config_path, [b'[', 0xff, b']']).unwrap();
        let err = load_with_env(Some(&config_path), None, None).unwrap_err();
        assert!(err.contains(":1: invalid UTF-8"), "{err}");
    }

    #[test]
    fn bundled_sample_config_parses_and_matches_defaults() {
        let sample = parse(include_str!("../xt.ini")).expect("parse bundled xt.ini");
        assert_eq!(sample, Config::default());
    }
}
