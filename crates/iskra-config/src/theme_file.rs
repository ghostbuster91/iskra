//! Terminal themes loaded from files: Ghostty theme files and iTerm2 `.itermcolors`, plus the
//! on-disk theme catalog.
//!
//! Theme names resolve in this order, first match wins:
//! 1. built-in presets ([`BUILTIN_THEME_NAMES`]),
//! 2. the user theme directory (`$XDG_CONFIG_HOME/iskra/themes`, where `iskra theme import` writes),
//! 3. Ghostty's user theme directory (`$XDG_CONFIG_HOME/ghostty/themes`),
//! 4. Ghostty's bundled themes (`<dir>/ghostty/themes` for each `$XDG_DATA_DIRS` entry).
//!
//! Every file in those directories may be either format; the format is detected from the content.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use iskra_proto::WireRgb;

use crate::theme::{BUILTIN_THEME_NAMES, ThemePalette};

/// File extension of iTerm2 color presets; stripped from catalog names.
const ITERM_EXT: &str = "itermcolors";

/// Where a catalog theme comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeSource {
    Builtin,
    /// The iskra user theme directory.
    User,
    /// A Ghostty theme directory (user or bundled).
    Ghostty,
}

impl ThemeSource {
    pub fn label(self) -> &'static str {
        match self {
            ThemeSource::Builtin => "built-in",
            ThemeSource::User => "user",
            ThemeSource::Ghostty => "ghostty",
        }
    }
}

/// One selectable theme. `path` is `None` for built-ins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThemeEntry {
    pub name: String,
    pub source: ThemeSource,
    pub path: Option<PathBuf>,
}

impl ThemeEntry {
    /// Load the palette (reads the file for non-built-in themes).
    pub fn load(&self) -> Result<ThemePalette, String> {
        match &self.path {
            None => ThemePalette::by_name(&self.name)
                .ok_or_else(|| format!("unknown built-in theme `{}`", self.name)),
            Some(path) => load_theme_file_named(path, &self.name),
        }
    }
}

fn process_env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

fn config_home(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    env("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| env("HOME").map(|h| PathBuf::from(h).join(".config")))
}

/// The iskra user theme directory (`$XDG_CONFIG_HOME/iskra/themes`, else `~/.config/iskra/themes`).
pub fn user_themes_dir() -> Option<PathBuf> {
    config_home(&process_env).map(|c| c.join("iskra").join("themes"))
}

/// Theme directories in lookup order.
fn theme_dirs(env: &dyn Fn(&str) -> Option<String>) -> Vec<(ThemeSource, PathBuf)> {
    let mut dirs = Vec::new();
    if let Some(config) = config_home(env) {
        dirs.push((ThemeSource::User, config.join("iskra").join("themes")));
        dirs.push((ThemeSource::Ghostty, config.join("ghostty").join("themes")));
    }
    let data_dirs = env("XDG_DATA_DIRS").unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    for dir in data_dirs.split(':').filter(|d| !d.is_empty()) {
        let path = Path::new(dir).join("ghostty").join("themes");
        if !dirs.iter().any(|(_, d)| *d == path) {
            dirs.push((ThemeSource::Ghostty, path));
        }
    }
    dirs
}

/// Catalog name for a theme file: the file name, minus a `.itermcolors` extension.
fn catalog_name(path: &Path) -> Option<String> {
    let file = path.file_name()?.to_str()?;
    if file.starts_with('.') {
        return None;
    }
    let name = file
        .strip_suffix(ITERM_EXT)
        .and_then(|s| s.strip_suffix('.'))
        .unwrap_or(file);
    Some(name.to_string())
}

fn catalog_in(dirs: &[(ThemeSource, PathBuf)]) -> Vec<ThemeEntry> {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut out: Vec<ThemeEntry> = BUILTIN_THEME_NAMES
        .iter()
        .map(|&name| ThemeEntry {
            name: name.to_string(),
            source: ThemeSource::Builtin,
            path: None,
        })
        .collect();
    for (source, dir) in dirs {
        let Ok(read) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut found: Vec<(String, PathBuf)> = read
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.is_file())
            .filter_map(|p| catalog_name(&p).map(|n| (n, p)))
            .collect();
        found.sort();
        for (name, path) in found {
            // The same question as `resolve_in` asks, which would never get to this file.
            if ThemePalette::by_name(&name).is_none() && seen.insert(name.clone()) {
                out.push(ThemeEntry {
                    name,
                    source: *source,
                    path: Some(path),
                });
            }
        }
    }
    out
}

/// Every selectable theme: built-ins first, then each theme directory in lookup order
/// (sorted by name within a directory). Names shadowed by an earlier entry are skipped.
pub fn theme_catalog() -> Vec<ThemeEntry> {
    catalog_in(&theme_dirs(&process_env))
}

fn resolve_in(name: &str, dirs: &[(ThemeSource, PathBuf)]) -> Result<ThemePalette, String> {
    if let Some(builtin) = ThemePalette::by_name(name) {
        return Ok(builtin);
    }
    let name = name.trim();
    let unknown = || {
        format!(
            "unknown theme `{name}` (built-in: {}; or add a Ghostty / iTerm2 theme with \
             `iskra theme import`, see `iskra theme list`)",
            BUILTIN_THEME_NAMES.join(", ")
        )
    };
    // A theme name is a file name, never a path.
    if name.is_empty() || name.starts_with('.') || name.contains(['/', '\\', '\0']) {
        return Err(unknown());
    }
    for (_, dir) in dirs {
        for file in [name.to_string(), format!("{name}.{ITERM_EXT}")] {
            let path = dir.join(&file);
            if path.is_file() {
                return load_theme_file_named(&path, &name_on_disk(dir, &file, name));
            }
        }
    }
    // Ghostty theme names are capitalised ("Catppuccin Frappe"); accept any case.
    catalog_in(dirs)
        .into_iter()
        .find(|e| e.path.is_some() && e.name.eq_ignore_ascii_case(name))
        .ok_or_else(unknown)?
        .load()
}

/// What the theme in `dir/file` is called, when it was found by asking for `asked`. On a
/// case-insensitive filesystem (macOS) asking for `warm` finds the file `Warm`; the theme is named
/// after the file, as it is in the catalog.
fn name_on_disk(dir: &Path, file: &str, asked: &str) -> String {
    let names: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    if names.iter().any(|n| n == file) {
        return asked.to_string();
    }
    names
        .iter()
        .find(|n| n.eq_ignore_ascii_case(file))
        .and_then(|n| catalog_name(Path::new(n)))
        .unwrap_or_else(|| asked.to_string())
}

/// Resolve a theme name: built-in presets first, then the theme directories (see module docs).
pub fn resolve_theme(name: &str) -> Result<ThemePalette, String> {
    resolve_in(name, &theme_dirs(&process_env))
}

/// Load a Ghostty or iTerm2 theme file; the theme is named after the file.
pub fn load_theme_file(path: &Path) -> Result<ThemePalette, String> {
    let name = catalog_name(path).unwrap_or_else(|| "custom".to_string());
    load_theme_file_named(path, &name)
}

/// Maximum size of a Ghostty or iTerm2 theme file accepted by [`load_theme_file`].
const MAX_THEME_FILE_BYTES: u64 = 1024 * 1024;

fn load_theme_file_named(path: &Path, name: &str) -> Result<ThemePalette, String> {
    use std::io::Read;

    let meta = std::fs::metadata(path)
        .map_err(|e| format!("cannot read theme file {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "cannot read theme file {}: not a regular file",
            path.display()
        ));
    }
    let file = std::fs::File::open(path)
        .map_err(|e| format!("cannot read theme file {}: {e}", path.display()))?;
    let mut buf = Vec::new();
    file.take(MAX_THEME_FILE_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("cannot read theme file {}: {e}", path.display()))?;
    if buf.len() as u64 > MAX_THEME_FILE_BYTES {
        return Err(format!(
            "theme file {} exceeds {} KiB limit",
            path.display(),
            MAX_THEME_FILE_BYTES / 1024
        ));
    }
    let text = String::from_utf8(buf)
        .map_err(|e| format!("cannot read theme file {}: {e}", path.display()))?;
    parse_theme_text(&text, name).map_err(|e| format!("{}: {e}", path.display()))
}

/// Parse theme file contents, detecting iTerm2 plist XML vs Ghostty `key = value` syntax.
pub fn parse_theme_text(text: &str, name: &str) -> Result<ThemePalette, String> {
    if text.trim_start().starts_with('<') {
        parse_itermcolors(text, name)
    } else {
        parse_ghostty_theme(text, name)
    }
}

/// Neutral fallback colors (Tomorrow Night palette) for anything a theme file leaves out.
fn fallback_palette(name: &str) -> ThemePalette {
    let hex = |v: u32| WireRgb {
        r: (v >> 16) as u8,
        g: (v >> 8) as u8,
        b: v as u8,
    };
    let ansi = [
        0x1d1f21, 0xcc6666, 0xb5bd68, 0xf0c674, 0x81a2be, 0xb294bb, 0x8abeb7, 0xc5c8c6, 0x666666,
        0xd54e53, 0xb9ca4a, 0xe7c547, 0x7aa6da, 0xc397d8, 0x70c0b1, 0xeaeaea,
    ];
    ThemePalette {
        name: name.to_string(),
        foreground: hex(0xffffff),
        background: hex(0x282c34),
        cursor: hex(0xffffff),
        ansi_16: ansi.map(hex),
        selection: None,
    }
}

/// `#rrggbb`, `rrggbb`, `#rgb` or `rgb`.
fn parse_color(raw: &str) -> Option<WireRgb> {
    let hex = raw.strip_prefix('#').unwrap_or(raw);
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let byte = |s: &str| u8::from_str_radix(s, 16).ok();
    match hex.len() {
        6 => Some(WireRgb {
            r: byte(&hex[0..2])?,
            g: byte(&hex[2..4])?,
            b: byte(&hex[4..6])?,
        }),
        3 => {
            let nib = |i: usize| byte(&hex[i..=i]).map(|v| v * 17);
            Some(WireRgb {
                r: nib(0)?,
                g: nib(1)?,
                b: nib(2)?,
            })
        }
        _ => None,
    }
}

/// Parse a Ghostty theme file (`palette = N=#rrggbb`, `background`, `foreground`, `cursor-color`,
/// `selection-background`). Other Ghostty config keys are ignored; palette entries above 15 are
/// ignored since iskra themes carry the 16 ANSI colors.
pub fn parse_ghostty_theme(text: &str, name: &str) -> Result<ThemePalette, String> {
    let mut out = fallback_palette(name);
    let mut cursor = None;
    let mut any_color = false;
    for (idx, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim().trim_matches('"').trim();
        let bad = |what: &str| format!("line {}: invalid {what} `{value}`", idx + 1);
        let color = |v: &str| parse_color(v.trim());
        match key {
            "palette" => {
                let (slot, c) = value.split_once('=').ok_or_else(|| bad("palette entry"))?;
                let slot: usize = slot.trim().parse().map_err(|_| bad("palette entry"))?;
                let c = color(c).ok_or_else(|| bad("palette color"))?;
                if let Some(entry) = out.ansi_16.get_mut(slot) {
                    *entry = c;
                }
                any_color = true;
            }
            "background" => {
                out.background = color(value).ok_or_else(|| bad("background"))?;
                any_color = true;
            }
            "foreground" => {
                out.foreground = color(value).ok_or_else(|| bad("foreground"))?;
                any_color = true;
            }
            // Ghostty also takes `cell-foreground` and color names here. Both have a default.
            "cursor-color" => cursor = color(value),
            "selection-background" => out.selection = color(value),
            _ => {}
        }
    }
    if !any_color {
        return Err("not a theme file: no `background`, `foreground` or `palette` colors".into());
    }
    out.cursor = cursor.unwrap_or(out.foreground);
    Ok(out)
}

/// Render a palette as a Ghostty theme file (the format `iskra theme import` stores).
pub fn format_ghostty_theme(theme: &ThemePalette) -> String {
    let hex = crate::theme::format_hex_rgb;
    let mut out = String::new();
    for (i, c) in theme.ansi_16.iter().enumerate() {
        out.push_str(&format!("palette = {i}={}\n", hex(*c)));
    }
    out.push_str(&format!("background = {}\n", hex(theme.background)));
    out.push_str(&format!("foreground = {}\n", hex(theme.foreground)));
    out.push_str(&format!("cursor-color = {}\n", hex(theme.cursor)));
    if let Some(sel) = theme.selection {
        out.push_str(&format!("selection-background = {}\n", hex(sel)));
    }
    out
}

/// One XML token of a plist: an opening/closing tag name, or text between tags.
enum Tok<'a> {
    Open(&'a str),
    Close(&'a str),
    Text(&'a str),
}

/// Minimal tokenizer for Apple plist XML: skips the prolog, doctype, comments and
/// self-closing tags (`<true/>`), which `.itermcolors` color dicts never need.
fn plist_tokens(text: &str) -> Vec<Tok<'_>> {
    let mut toks = Vec::new();
    let mut rest = text;
    while let Some(lt) = rest.find('<') {
        let between = rest[..lt].trim();
        if !between.is_empty() {
            toks.push(Tok::Text(between));
        }
        let after_lt = &rest[lt..];
        if let Some(comment_body) = after_lt.strip_prefix("<!--") {
            let Some(end) = comment_body.find("-->") else {
                break;
            };
            rest = &comment_body[end + 3..];
            continue;
        }
        let Some(gt) = after_lt.find('>') else {
            break;
        };
        let tag = &after_lt[1..gt];
        rest = &after_lt[gt + 1..];
        if tag.starts_with(['?', '!']) || tag.ends_with('/') {
            continue;
        }
        match tag.strip_prefix('/') {
            Some(name) => toks.push(Tok::Close(name.trim())),
            None => toks.push(Tok::Open(tag.split_whitespace().next().unwrap_or(""))),
        }
    }
    toks
}

/// Parse an iTerm2 `.itermcolors` preset (a plist of `"<Name> Color"` → RGB component dicts).
pub fn parse_itermcolors(text: &str, name: &str) -> Result<ThemePalette, String> {
    let mut colors: BTreeMap<&str, WireRgb> = BTreeMap::new();
    let mut depth = 0usize;
    let mut last_key: Option<&str> = None;
    let mut color_key: Option<&str> = None;
    let mut components: BTreeMap<&str, f32> = BTreeMap::new();
    let mut toks = plist_tokens(text).into_iter().peekable();
    while let Some(tok) = toks.next() {
        match tok {
            Tok::Open("dict") => {
                depth += 1;
                if depth == 2 {
                    color_key = last_key.take();
                    components.clear();
                }
            }
            Tok::Close("dict") => {
                if depth == 2
                    && let Some(key) = color_key.take()
                {
                    let channel = |c: &str| {
                        let v = components.get(c).copied().unwrap_or(0.0);
                        (v.clamp(0.0, 1.0) * 255.0).round() as u8
                    };
                    colors.insert(
                        key,
                        WireRgb {
                            r: channel("Red Component"),
                            g: channel("Green Component"),
                            b: channel("Blue Component"),
                        },
                    );
                }
                depth = depth.saturating_sub(1);
            }
            Tok::Open("key") => {
                last_key = match toks.peek() {
                    Some(Tok::Text(k)) => Some(k),
                    _ => None,
                };
            }
            Tok::Open("real" | "integer") if depth == 2 => {
                if let (Some(k), Some(Tok::Text(v))) = (last_key, toks.peek())
                    && let Ok(v) = v.parse::<f32>()
                {
                    components.insert(k, v);
                }
            }
            _ => {}
        }
    }
    let get = |key: &str| colors.get(key).copied();
    let missing = |key: &str| format!("not an iTerm2 color preset: missing `{key}`");
    let mut out = fallback_palette(name);
    out.background = get("Background Color").ok_or_else(|| missing("Background Color"))?;
    out.foreground = get("Foreground Color").ok_or_else(|| missing("Foreground Color"))?;
    out.cursor = get("Cursor Color").unwrap_or(out.foreground);
    out.selection = get("Selection Color");
    for (i, slot) in out.ansi_16.iter_mut().enumerate() {
        if let Some(c) = get(&format!("Ansi {i} Color")) {
            *slot = c;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rgb(v: u32) -> WireRgb {
        WireRgb {
            r: (v >> 16) as u8,
            g: (v >> 8) as u8,
            b: v as u8,
        }
    }

    const DRACULA_GHOSTTY: &str = "\
palette = 0=#21222c
palette = 1=#ff5555
palette = 4=#bd93f9
palette = 15=#ffffff
palette = 200=#123456
background = #282a36
foreground = #f8f8f2
cursor-color = #f8f8f2
cursor-text = #282a36
selection-background = #44475a
selection-foreground = #ffffff
";

    const DRACULA_ITERM: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Ansi 1 Color</key>
	<dict>
		<key>Alpha Component</key>
		<real>1</real>
		<key>Blue Component</key>
		<real>0.3333</real>
		<key>Color Space</key>
		<string>sRGB</string>
		<key>Green Component</key>
		<real>0.3333</real>
		<key>Red Component</key>
		<real>1.0</real>
	</dict>
	<key>Background Color</key>
	<dict>
		<key>Blue Component</key>
		<real>0.2118</real>
		<key>Green Component</key>
		<real>0.1647</real>
		<key>Red Component</key>
		<real>0.1569</real>
	</dict>
	<key>Foreground Color</key>
	<dict>
		<key>Blue Component</key>
		<real>0.949</real>
		<key>Green Component</key>
		<real>0.9725</real>
		<key>Red Component</key>
		<real>0.9725</real>
	</dict>
	<key>Selection Color</key>
	<dict>
		<key>Blue Component</key>
		<real>0.3529</real>
		<key>Green Component</key>
		<real>0.2784</real>
		<key>Red Component</key>
		<real>0.2667</real>
	</dict>
</dict>
</plist>
"#;

    #[test]
    fn parses_ghostty_theme() {
        let t = parse_ghostty_theme(DRACULA_GHOSTTY, "Dracula").unwrap();
        assert_eq!(t.name, "Dracula");
        assert_eq!(t.background, rgb(0x282a36));
        assert_eq!(t.foreground, rgb(0xf8f8f2));
        assert_eq!(t.cursor, rgb(0xf8f8f2));
        assert_eq!(t.selection, Some(rgb(0x44475a)));
        assert_eq!(t.ansi_16[0], rgb(0x21222c));
        assert_eq!(t.ansi_16[4], rgb(0xbd93f9));
        assert_eq!(t.ansi_16[15], rgb(0xffffff));
        // Unset slots keep the fallback colors.
        assert_eq!(t.ansi_16[2], rgb(0xb5bd68));
    }

    #[test]
    fn ghostty_cursor_defaults_to_foreground_and_rejects_bad_colors() {
        let t = parse_ghostty_theme("background = 000\nforeground = \"#abcdef\"\n", "x").unwrap();
        assert_eq!(t.background, rgb(0x000000));
        assert_eq!(t.cursor, rgb(0xabcdef));
        let err = parse_ghostty_theme("background = #12345\n", "x").unwrap_err();
        assert!(err.contains("line 1"), "{err}");
        assert!(parse_ghostty_theme("font-size = 12\n", "x").is_err());
        let cell_colors = "foreground = #abcdef\ncursor-color = cell-foreground\n\
                           selection-background = cell-background\n";
        let t = parse_ghostty_theme(cell_colors, "x").unwrap();
        assert_eq!((t.cursor, t.selection), (rgb(0xabcdef), None));
    }

    #[test]
    fn parses_itermcolors() {
        let t = parse_itermcolors(DRACULA_ITERM, "Dracula").unwrap();
        assert_eq!(t.background, rgb(0x282a36));
        assert_eq!(t.foreground, rgb(0xf8f8f2));
        assert_eq!(t.cursor, t.foreground);
        assert_eq!(t.selection, Some(rgb(0x44475a)));
        assert_eq!(t.ansi_16[1], rgb(0xff5555));
        assert!(parse_itermcolors("<plist><dict></dict></plist>", "x").is_err());
    }

    #[test]
    fn detects_format_and_round_trips_through_ghostty_format() {
        let iterm = parse_theme_text(DRACULA_ITERM, "d").unwrap();
        let again = parse_theme_text(&format_ghostty_theme(&iterm), "d").unwrap();
        assert_eq!(iterm, again);
    }

    fn scratch_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("iskra-theme-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn catalog_and_resolution_follow_directory_order() {
        let root = scratch_dir("catalog");
        let user = root.join("user");
        let ghostty = root.join("ghostty");
        std::fs::create_dir_all(&user).unwrap();
        std::fs::create_dir_all(&ghostty).unwrap();
        std::fs::write(user.join("Dracula"), DRACULA_GHOSTTY).unwrap();
        std::fs::write(ghostty.join("Dracula"), "background = #000000\n").unwrap();
        std::fs::write(ghostty.join("Warm.itermcolors"), DRACULA_ITERM).unwrap();
        std::fs::write(ghostty.join(".hidden"), DRACULA_GHOSTTY).unwrap();
        // Shadows a built-in: the built-in wins.
        for name in ["nord", "Nord", "TokyoNight"] {
            std::fs::write(ghostty.join(name), "background = #000000\n").unwrap();
        }
        let dirs = vec![
            (ThemeSource::User, user.clone()),
            (ThemeSource::Ghostty, ghostty.clone()),
            (ThemeSource::Ghostty, root.join("missing")),
        ];

        let cat = catalog_in(&dirs);
        let external: Vec<(&str, ThemeSource)> = cat
            .iter()
            .filter(|e| e.source != ThemeSource::Builtin)
            .map(|e| (e.name.as_str(), e.source))
            .collect();
        assert_eq!(
            external,
            vec![
                ("Dracula", ThemeSource::User),
                ("Warm", ThemeSource::Ghostty)
            ]
        );
        assert_eq!(cat.len(), BUILTIN_THEME_NAMES.len() + 2);

        assert_eq!(
            resolve_in("Dracula", &dirs).unwrap().background,
            rgb(0x282a36)
        );
        assert_eq!(resolve_in("warm", &dirs).unwrap().name, "Warm");
        assert_eq!(resolve_in("nord", &dirs).unwrap(), ThemePalette::nord());
        assert!(resolve_in("../user/Dracula", &dirs).is_err());
        assert!(
            resolve_in("nope", &dirs)
                .unwrap_err()
                .contains("unknown theme")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn theme_dirs_use_xdg_with_defaults() {
        let env = |k: &str| match k {
            "HOME" => Some("/home/u".to_string()),
            _ => None,
        };
        let dirs: Vec<PathBuf> = theme_dirs(&env).into_iter().map(|(_, p)| p).collect();
        assert_eq!(
            dirs,
            vec![
                PathBuf::from("/home/u/.config/iskra/themes"),
                PathBuf::from("/home/u/.config/ghostty/themes"),
                PathBuf::from("/usr/local/share/ghostty/themes"),
                PathBuf::from("/usr/share/ghostty/themes"),
            ]
        );
    }

    #[test]
    fn itermcolors_handles_comment_gt_and_empty_key() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<!-- comment with > angle bracket -->
<plist version="1.0"><dict>
  <key>Background Color</key>
  <dict>
    <key>Red Component</key><real>0.0</real>
    <key></key><real>1.0</real>
    <key>Green Component</key><real>0.5</real>
    <key>Blue Component</key><real>1.0</real>
  </dict>
  <key>Foreground Color</key>
  <dict>
    <key>Red Component</key><real>1.0</real>
    <key>Green Component</key><real>1.0</real>
    <key>Blue Component</key><real>1.0</real>
  </dict>
</dict></plist>"#;
        let pal = parse_itermcolors(xml, "test").expect("valid itermcolors");
        // Empty <key></key> must not overwrite Red Component (0.0 -> 0) with 1.0 (255).
        assert_eq!(
            pal.background,
            WireRgb {
                r: 0,
                g: 128,
                b: 255
            }
        );
        assert_eq!(
            pal.foreground,
            WireRgb {
                r: 255,
                g: 255,
                b: 255
            }
        );
    }
}
