//! Linux icon theme discovery and lookup following the freedesktop Icon Theme
//! Specification: <https://specifications.freedesktop.org/icon-theme-spec/latest/>

use std::{
    borrow::Cow,
    collections::HashSet,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

const DEFAULT_THEME: &str = "hicolor";
const DEFAULT_DATA_DIRS: &str = "/usr/local/share:/usr/share";
const PIXMAPS_DIR: &str = "/usr/share/pixmaps";
const ICON_EXTENSIONS: [&str; 2] = ["svg", "png"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum DirectoryType {
    Fixed,
    Scalable,
    #[default]
    Threshold,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DirectorySpec {
    path: String,
    size: u32,
    scale: u32,
    kind: DirectoryType,
    min_size: u32,
    max_size: u32,
    threshold: u32,
}

#[derive(Debug, Clone)]
struct ThemeEntry {
    /// Directories across icon base paths that contain this theme.
    roots: Vec<PathBuf>,
    /// Subdirectory metadata loaded from `index.theme`.
    directories: Vec<DirectorySpec>,
}

/// A resolved freedesktop icon theme chain ready for icon file lookups.
#[derive(Debug, Clone)]
pub struct IconTheme {
    themes: Vec<ThemeEntry>,
    pixmaps_dir: PathBuf,
}

impl IconTheme {
    /// Detects the current Linux icon theme and loads its inheritance chain
    /// from the environment and configuration files.
    #[must_use]
    pub fn from_env() -> Self {
        let home = std::env::home_dir();
        let config = super::config_dir();
        let name = detect_theme_name(
            config.as_deref(),
            home.as_deref(),
            |var| std::env::var_os(var),
            gsettings_icon_theme,
        );
        let base_dirs = icon_base_dirs(home.as_deref(), |var| std::env::var_os(var));
        Self::load(&name, &base_dirs, PathBuf::from(PIXMAPS_DIR))
    }

    /// Loads `theme_name` and its inherited themes from `base_dirs`.
    #[must_use]
    pub fn load(theme_name: &str, base_dirs: &[PathBuf], pixmaps_dir: PathBuf) -> Self {
        let mut themes = Vec::new();
        let mut visited = HashSet::new();
        load_theme_chain(theme_name, base_dirs, &mut visited, &mut themes);
        if !visited.contains(DEFAULT_THEME) {
            load_theme_chain(DEFAULT_THEME, base_dirs, &mut visited, &mut themes);
        }
        Self {
            themes,
            pixmaps_dir,
        }
    }

    /// Finds the best matching `folder` icon file for `size` logical pixels at
    /// `scale`.
    #[must_use]
    pub fn folder_icon(&self, size: u32, scale: u32) -> Option<PathBuf> {
        self.find_icon("folder", size, scale)
    }

    /// Finds the best matching icon file named `icon_name` (without extension)
    /// for `size` logical pixels at `scale`.
    #[must_use]
    pub fn find_icon(&self, icon_name: &str, size: u32, scale: u32) -> Option<PathBuf> {
        let size = size.max(1);
        let scale = scale.max(1);
        for theme in &self.themes {
            // Pass 1: exact size match.
            for dir in &theme.directories {
                if matches_size(dir, size, scale)
                    && let Some((path, _)) = find_in_roots(&theme.roots, &dir.path, icon_name)
                {
                    return Some(path);
                }
            }
            // Pass 2: closest size distance, preferring SVG over PNG on ties.
            let mut best: Option<(u32, usize, PathBuf)> = None;
            for dir in &theme.directories {
                if let Some((path, ext_rank)) = find_in_roots(&theme.roots, &dir.path, icon_name) {
                    let distance = size_distance(dir, size, scale);
                    let candidate = (distance, ext_rank);
                    if best.as_ref().is_none_or(|(best_dist, best_rank, _)| {
                        candidate < (*best_dist, *best_rank)
                    }) {
                        best = Some((distance, ext_rank, path));
                    }
                }
            }
            if let Some((_, _, path)) = best {
                return Some(path);
            }
        }
        for ext in ICON_EXTENSIONS {
            let path = self.pixmaps_dir.join(format!("{icon_name}.{ext}"));
            if path.is_file() {
                return Some(path);
            }
        }
        None
    }
}

/// Replaces the `color` value of `.ColorScheme-Text` inside a KDE
/// `<style id="current-color-scheme">` block with `color_hex`, leaving all
/// other rules (such as `.ColorScheme-Accent`) untouched.
///
/// Returns the input slice borrowed without allocating when the SVG has no
/// matching rule.
#[must_use]
pub fn recolor_svg_text<'a>(svg: &'a [u8], color_hex: &str) -> Cow<'a, [u8]> {
    let Ok(text) = std::str::from_utf8(svg) else {
        return Cow::Borrowed(svg);
    };
    let Some(updated) = replace_color_scheme_text(text, color_hex) else {
        return Cow::Borrowed(svg);
    };
    Cow::Owned(updated.into_bytes())
}

fn replace_color_scheme_text(svg: &str, color_hex: &str) -> Option<String> {
    let mut search_from = 0;
    while let Some(rel_start) = svg[search_from..].find("<style") {
        let style_start = search_from + rel_start;
        let open_end_rel = svg[style_start..].find('>')?;
        let open_tag = &svg[style_start..=(style_start + open_end_rel)];
        let body_start = style_start + open_end_rel + 1;
        let body_end_rel = svg[body_start..].find("</style>")?;
        let body_end = body_start + body_end_rel;
        if open_tag.contains("id=\"current-color-scheme\"")
            || open_tag.contains("id='current-color-scheme'")
        {
            let body = &svg[body_start..body_end];
            if let Some((val_start, val_end)) = find_color_scheme_text_value(body) {
                let abs_start = body_start + val_start;
                let abs_end = body_start + val_end;
                let mut out = String::with_capacity(svg.len() + color_hex.len());
                out.push_str(&svg[..abs_start]);
                out.push_str(color_hex);
                out.push_str(&svg[abs_end..]);
                return Some(out);
            }
            return None;
        }
        search_from = body_end + "</style>".len();
    }
    None
}

/// Finds the byte range of the `color` property value inside a
/// `.ColorScheme-Text { ... }` CSS rule.
fn find_color_scheme_text_value(css: &str) -> Option<(usize, usize)> {
    let mut search_from = 0;
    while let Some(rel_sel) = css[search_from..].find(".ColorScheme-Text") {
        let sel_start = search_from + rel_sel;
        let after_sel = sel_start + ".ColorScheme-Text".len();
        // Ensure the selector name isn't just a prefix of a longer class.
        let next_char = css[after_sel..].chars().next();
        if next_char.is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_') {
            search_from = after_sel;
            continue;
        }
        let open_brace_rel = css[after_sel..].find('{')?;
        let block_start = after_sel + open_brace_rel + 1;
        let close_brace_rel = css[block_start..].find('}')?;
        let block_end = block_start + close_brace_rel;
        let block = &css[block_start..block_end];
        let mut offset = 0;
        for decl in block.split(';') {
            let decl_len = decl.len();
            if let Some(colon_rel) = decl.find(':') {
                let prop = decl[..colon_rel].trim();
                if prop.eq_ignore_ascii_case("color") {
                    let raw_value = &decl[colon_rel + 1..];
                    let trimmed_start = raw_value.len() - raw_value.trim_start().len();
                    let trimmed = raw_value.trim();
                    if !trimmed.is_empty() {
                        let start = block_start + offset + colon_rel + 1 + trimmed_start;
                        let end = start + trimmed.len();
                        return Some((start, end));
                    }
                }
            }
            offset += decl_len + 1;
        }
        search_from = block_end + 1;
    }
    None
}

fn find_in_roots(roots: &[PathBuf], subdir: &str, icon_name: &str) -> Option<(PathBuf, usize)> {
    for root in roots {
        let dir = root.join(subdir);
        for (rank, ext) in ICON_EXTENSIONS.iter().enumerate() {
            let path = dir.join(format!("{icon_name}.{ext}"));
            if path.is_file() {
                return Some((path, rank));
            }
        }
    }
    None
}

fn matches_size(dir: &DirectorySpec, size: u32, scale: u32) -> bool {
    if dir.scale != scale {
        return false;
    }
    match dir.kind {
        DirectoryType::Fixed => dir.size == size,
        DirectoryType::Scalable => dir.min_size <= size && size <= dir.max_size,
        DirectoryType::Threshold => {
            dir.size.saturating_sub(dir.threshold) <= size
                && size <= dir.size.saturating_add(dir.threshold)
        }
    }
}

fn size_distance(dir: &DirectorySpec, size: u32, scale: u32) -> u32 {
    let target = size.saturating_mul(scale);
    match dir.kind {
        DirectoryType::Fixed => dir.size.saturating_mul(dir.scale).abs_diff(target),
        DirectoryType::Scalable => {
            let min = dir.min_size.saturating_mul(dir.scale);
            let max = dir.max_size.saturating_mul(dir.scale);
            if target < min {
                min - target
            } else {
                target.saturating_sub(max)
            }
        }
        DirectoryType::Threshold => {
            let min = dir
                .size
                .saturating_sub(dir.threshold)
                .saturating_mul(dir.scale);
            let max = dir
                .size
                .saturating_add(dir.threshold)
                .saturating_mul(dir.scale);
            if target < min {
                min - target
            } else {
                target.saturating_sub(max)
            }
        }
    }
}

fn load_theme_chain(
    theme_name: &str,
    base_dirs: &[PathBuf],
    visited: &mut HashSet<String>,
    out: &mut Vec<ThemeEntry>,
) {
    if theme_name.is_empty() || !visited.insert(theme_name.to_owned()) {
        return;
    }
    let roots: Vec<PathBuf> = base_dirs
        .iter()
        .map(|base| base.join(theme_name))
        .filter(|path| path.is_dir())
        .collect();
    let Some(index_path) = roots
        .iter()
        .map(|root| root.join("index.theme"))
        .find(|path| path.is_file())
    else {
        return;
    };
    let Ok(text) = fs::read_to_string(&index_path) else {
        return;
    };
    let parsed = parse_index_theme(&text);
    out.push(ThemeEntry {
        roots,
        directories: parsed.directories,
    });
    for parent in parsed.inherits {
        load_theme_chain(&parent, base_dirs, visited, out);
    }
}

struct ParsedIndexTheme {
    inherits: Vec<String>,
    directories: Vec<DirectorySpec>,
}

fn parse_index_theme(text: &str) -> ParsedIndexTheme {
    let mut section: Option<&str> = None;
    let mut inherits = Vec::new();
    let mut dir_order = Vec::new();
    let mut raw_dirs: Vec<(&str, RawDirectory)> = Vec::new();

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(name) = line
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
        {
            section = Some(name.trim());
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        match section {
            Some("Icon Theme") => match key {
                "Inherits" => inherits = split_list(value),
                "Directories" | "ScaledDirectories" => dir_order.extend(split_list(value)),
                _ => {}
            },
            Some(name) => {
                let entry = if let Some((_, entry)) =
                    raw_dirs.iter_mut().find(|(dir_name, _)| *dir_name == name)
                {
                    entry
                } else {
                    raw_dirs.push((name, RawDirectory::default()));
                    let last = raw_dirs.len() - 1;
                    &mut raw_dirs[last].1
                };
                match key {
                    "Size" => entry.size = value.parse().ok(),
                    "Scale" => entry.scale = value.parse().ok(),
                    "MinSize" => entry.min_size = value.parse().ok(),
                    "MaxSize" => entry.max_size = value.parse().ok(),
                    "Threshold" => entry.threshold = value.parse().ok(),
                    "Type" => {
                        entry.kind = match value {
                            "Fixed" => DirectoryType::Fixed,
                            "Scalable" => DirectoryType::Scalable,
                            _ => DirectoryType::Threshold,
                        };
                    }
                    _ => {}
                }
            }
            None => {}
        }
    }

    let mut directories = Vec::new();
    for name in dir_order {
        let Some((_, raw)) = raw_dirs.iter().find(|(dir_name, _)| *dir_name == name) else {
            continue;
        };
        let Some(size) = raw.size.filter(|&size| size > 0) else {
            continue;
        };
        let scale = raw.scale.filter(|&scale| scale > 0).unwrap_or(1);
        directories.push(DirectorySpec {
            path: name,
            size,
            scale,
            kind: raw.kind,
            min_size: raw.min_size.unwrap_or(size),
            max_size: raw.max_size.unwrap_or(size),
            threshold: raw.threshold.unwrap_or(2),
        });
    }

    ParsedIndexTheme {
        inherits,
        directories,
    }
}

#[derive(Default)]
struct RawDirectory {
    size: Option<u32>,
    scale: Option<u32>,
    min_size: Option<u32>,
    max_size: Option<u32>,
    threshold: Option<u32>,
    kind: DirectoryType,
}

fn split_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn icon_base_dirs(home_dir: Option<&Path>, env: impl Fn(&str) -> Option<OsString>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = home_dir {
        dirs.push(home.join(".icons"));
    }
    let data_home = env("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| home_dir.map(|home| home.join(".local/share")));
    if let Some(data_home) = data_home {
        dirs.push(data_home.join("icons"));
    }
    let data_dirs = env("XDG_DATA_DIRS").filter(|value| !value.is_empty());
    let data_dirs = data_dirs.unwrap_or_else(|| OsString::from(DEFAULT_DATA_DIRS));
    for dir in std::env::split_paths(&data_dirs) {
        if dir.is_absolute() {
            dirs.push(dir.join("icons"));
        }
    }
    dirs
}

fn detect_theme_name(
    config_dir: Option<&Path>,
    home_dir: Option<&Path>,
    env: impl Fn(&str) -> Option<OsString>,
    gsettings: impl FnOnce() -> Option<String>,
) -> String {
    let desktop = env("XDG_CURRENT_DESKTOP")
        .and_then(|value| value.into_string().ok())
        .unwrap_or_default();
    let is_kde = desktop
        .split(':')
        .any(|part| part.trim().eq_ignore_ascii_case("kde"));
    let is_gnome = desktop
        .split(':')
        .any(|part| part.trim().eq_ignore_ascii_case("gnome"));

    let read_kde =
        || config_dir.and_then(|dir| read_ini_value(&dir.join("kdeglobals"), "Icons", "Theme"));
    let read_gtk4 = || {
        config_dir.and_then(|dir| {
            read_ini_value(
                &dir.join("gtk-4.0/settings.ini"),
                "Settings",
                "gtk-icon-theme-name",
            )
        })
    };
    let read_gtk3 = || {
        config_dir.and_then(|dir| {
            read_ini_value(
                &dir.join("gtk-3.0/settings.ini"),
                "Settings",
                "gtk-icon-theme-name",
            )
        })
    };
    let read_gtk2 = || home_dir.and_then(|dir| read_gtkrc2_icon_theme(&dir.join(".gtkrc-2.0")));

    let found = if is_kde {
        read_kde()
            .or_else(read_gtk4)
            .or_else(read_gtk3)
            .or_else(read_gtk2)
    } else if is_gnome {
        gsettings()
            .and_then(|value| clean_value(&value))
            .or_else(read_gtk4)
            .or_else(read_gtk3)
            .or_else(read_gtk2)
            .or_else(read_kde)
    } else {
        read_gtk4()
            .or_else(read_gtk3)
            .or_else(read_gtk2)
            .or_else(read_kde)
            .or_else(|| gsettings().and_then(|value| clean_value(&value)))
    };

    found.unwrap_or_else(|| DEFAULT_THEME.to_owned())
}

fn read_ini_value(path: &Path, target_section: &str, target_key: &str) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let mut section: Option<&str> = None;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(name) = line
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
        {
            section = Some(name.trim());
            continue;
        }
        if section != Some(target_section) {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() == target_key {
            return clean_value(value);
        }
    }
    None
}

fn read_gtkrc2_icon_theme(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() == "gtk-icon-theme-name" {
            return clean_value(value);
        }
    }
    None
}

fn clean_value(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let unquoted = trimmed
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .or_else(|| {
            trimmed
                .strip_prefix('\'')
                .and_then(|rest| rest.strip_suffix('\''))
        })
        .unwrap_or(trimmed)
        .trim();
    (!unquoted.is_empty()).then(|| unquoted.to_owned())
}

fn gsettings_icon_theme() -> Option<String> {
    let output = Command::new("gsettings")
        .args(["get", "org.gnome.desktop.interface", "icon-theme"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    clean_value(&text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::TempDir;

    fn env<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |name| {
            vars.iter()
                .find(|(var, _)| *var == name)
                .map(|(_, value)| OsString::from(value))
        }
    }

    fn temp_with_contents(name: &str, files: &[(&str, &str)]) -> TempDir {
        let dir = TempDir::with_files(name, &[]);
        for (rel, contents) in files {
            let path = dir.path().join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        }
        dir
    }

    #[test]
    fn detects_kde_theme_before_gtk() {
        let dir = temp_with_contents(
            "icon-theme-kde",
            &[
                ("config/kdeglobals", "[Icons]\nTheme=breeze-dark\n"),
                (
                    "config/gtk-3.0/settings.ini",
                    "[Settings]\ngtk-icon-theme-name=Adwaita\n",
                ),
            ],
        );
        let name = detect_theme_name(
            Some(&dir.path().join("config")),
            Some(dir.path()),
            env(&[("XDG_CURRENT_DESKTOP", "KDE")]),
            || Some("'Papirus'".to_owned()),
        );
        assert_eq!(name, "breeze-dark");
    }

    #[test]
    fn detects_gnome_theme_via_gsettings_first() {
        let dir = temp_with_contents(
            "icon-theme-gnome",
            &[
                ("config/kdeglobals", "[Icons]\nTheme=breeze\n"),
                (
                    "config/gtk-4.0/settings.ini",
                    "[Settings]\ngtk-icon-theme-name=Papirus\n",
                ),
            ],
        );
        let name = detect_theme_name(
            Some(&dir.path().join("config")),
            Some(dir.path()),
            env(&[("XDG_CURRENT_DESKTOP", "ubuntu:GNOME")]),
            || Some("'Adwaita'".to_owned()),
        );
        assert_eq!(name, "Adwaita");
    }

    #[test]
    fn detects_gtk_and_gtkrc2_without_desktop_hint() {
        let dir = temp_with_contents(
            "icon-theme-gtk",
            &[
                (
                    "config/gtk-3.0/settings.ini",
                    "[Settings]\ngtk-icon-theme-name=Papirus-Dark\n",
                ),
                ("home/.gtkrc-2.0", "gtk-icon-theme-name=\"Numix\"\n"),
            ],
        );
        let name = detect_theme_name(
            Some(&dir.path().join("config")),
            Some(&dir.path().join("home")),
            env(&[]),
            || None,
        );
        assert_eq!(name, "Papirus-Dark");

        let only_gtk2 = temp_with_contents(
            "icon-theme-gtk2",
            &[("home/.gtkrc-2.0", "gtk-icon-theme-name=\"Numix\"\n")],
        );
        let name = detect_theme_name(
            Some(&only_gtk2.path().join("config")),
            Some(&only_gtk2.path().join("home")),
            env(&[]),
            || None,
        );
        assert_eq!(name, "Numix");
    }

    #[test]
    fn falls_back_to_hicolor_when_unconfigured() {
        let dir = TempDir::with_files("icon-theme-none", &[]);
        let name = detect_theme_name(
            Some(&dir.path().join("config")),
            Some(dir.path()),
            env(&[]),
            || None,
        );
        assert_eq!(name, "hicolor");
    }

    #[test]
    fn resolves_exact_scalable_scaled_and_closest_sizes() {
        let dir = temp_with_contents(
            "icon-theme-lookup",
            &[
                (
                    "icons/mytheme/index.theme",
                    "[Icon Theme]\n\
                     Name=MyTheme\n\
                     Inherits=hicolor\n\
                     Directories=places/16,places/64,scalable/places,\n\
                     ScaledDirectories=places/16@2x,\n\
                     \n\
                     [places/16]\n\
                     Size=16\n\
                     Type=Fixed\n\
                     \n\
                     [places/16@2x]\n\
                     Size=16\n\
                     Scale=2\n\
                     Type=Fixed\n\
                     \n\
                     [places/64]\n\
                     Size=64\n\
                     Type=Threshold\n\
                     Threshold=4\n\
                     \n\
                     [scalable/places]\n\
                     Size=128\n\
                     MinSize=32\n\
                     MaxSize=512\n\
                     Type=Scalable\n",
                ),
                ("icons/mytheme/places/16/folder.png", "png16"),
                ("icons/mytheme/places/16@2x/folder.svg", "svg16@2x"),
                ("icons/mytheme/places/64/folder.svg", "svg64"),
                ("icons/mytheme/scalable/places/folder.svg", "svg-scalable"),
            ],
        );
        let theme = IconTheme::load(
            "mytheme",
            &[dir.path().join("icons")],
            dir.path().join("pixmaps"),
        );

        assert_eq!(
            theme.folder_icon(16, 1),
            Some(dir.path().join("icons/mytheme/places/16/folder.png"))
        );
        assert_eq!(
            theme.folder_icon(16, 2),
            Some(dir.path().join("icons/mytheme/places/16@2x/folder.svg"))
        );
        assert_eq!(
            theme.folder_icon(62, 1),
            Some(dir.path().join("icons/mytheme/places/64/folder.svg"))
        );
        assert_eq!(
            theme.folder_icon(128, 1),
            Some(dir.path().join("icons/mytheme/scalable/places/folder.svg"))
        );
        // At 256@2x, scalable matches scale=1 with distance 0 (256..=512 vs 512).
        assert_eq!(
            theme.folder_icon(256, 2),
            Some(dir.path().join("icons/mytheme/scalable/places/folder.svg"))
        );
    }

    #[test]
    fn follows_inherits_prevents_cycles_and_falls_back_to_pixmaps() {
        let dir = temp_with_contents(
            "icon-theme-inherits",
            &[
                (
                    "icons/child/index.theme",
                    "[Icon Theme]\nInherits=parent\nDirectories=places/32\n[places/32]\nSize=32\nType=Fixed\n",
                ),
                (
                    "icons/parent/index.theme",
                    "[Icon Theme]\nInherits=child,hicolor\nDirectories=places/48\n[places/48]\nSize=48\nType=Fixed\n",
                ),
                ("icons/parent/places/48/folder.svg", "parent-folder"),
                ("pixmaps/folder.png", "pixmap-folder"),
            ],
        );
        let theme = IconTheme::load(
            "child",
            &[dir.path().join("icons")],
            dir.path().join("pixmaps"),
        );
        assert_eq!(
            theme.folder_icon(32, 1),
            Some(dir.path().join("icons/parent/places/48/folder.svg"))
        );

        let fallback = IconTheme::load(
            "missing",
            &[dir.path().join("empty-icons")],
            dir.path().join("pixmaps"),
        );
        assert_eq!(
            fallback.folder_icon(48, 1),
            Some(dir.path().join("pixmaps/folder.png"))
        );
    }

    #[test]
    fn prefers_svg_over_png_on_tie_and_ignores_xpm() {
        let dir = temp_with_contents(
            "icon-theme-ext",
            &[
                (
                    "icons/ext/index.theme",
                    "[Icon Theme]\nDirectories=places/32\n[places/32]\nSize=32\nType=Fixed\n",
                ),
                ("icons/ext/places/32/folder.png", "png"),
                ("icons/ext/places/32/folder.svg", "svg"),
                (
                    "icons/xpmonly/index.theme",
                    "[Icon Theme]\nDirectories=places/32\n[places/32]\nSize=32\nType=Fixed\n",
                ),
                ("icons/xpmonly/places/32/folder.xpm", "xpm"),
            ],
        );
        let theme = IconTheme::load(
            "ext",
            &[dir.path().join("icons")],
            dir.path().join("pixmaps"),
        );
        assert_eq!(
            theme.folder_icon(32, 1),
            Some(dir.path().join("icons/ext/places/32/folder.svg"))
        );

        let xpm_only = IconTheme::load(
            "xpmonly",
            &[dir.path().join("icons")],
            dir.path().join("pixmaps"),
        );
        assert_eq!(xpm_only.folder_icon(32, 1), None);
    }

    #[test]
    fn recolors_breeze_style_color_scheme_text_only() {
        let breeze_multiline = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64">
  <defs id="defs3051">
    <style type="text/css" id="current-color-scheme">
      .ColorScheme-Text {
        color:#232629;
      }
      .ColorScheme-Accent {
        color:#3daee9;
      }
      </style>
  </defs>
 <path style="fill:currentColor" class="ColorScheme-Accent" d="M0 0"/>
</svg>"#;
        let out = recolor_svg_text(breeze_multiline, "#d0d0d0");
        assert!(matches!(out, Cow::Owned(_)));
        let text = std::str::from_utf8(&out).unwrap();
        assert!(text.contains("color:#d0d0d0;"));
        assert!(text.contains("color:#3daee9;"));

        let breeze_single_line = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16">
  <defs><style type="text/css" id="current-color-scheme">.ColorScheme-Text { color: #fcfcfc; } </style></defs>
  <path style="fill:currentColor" class="ColorScheme-Text" d="M0 0"/>
</svg>"#;
        let out = recolor_svg_text(breeze_single_line, "#242424");
        let text = std::str::from_utf8(&out).unwrap();
        assert!(text.contains(".ColorScheme-Text { color: #242424; }"));

        let adwaita = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 128 128"><path fill="#438de6" d="M0 0"/></svg>"##;
        let out = recolor_svg_text(adwaita, "#d0d0d0");
        assert!(matches!(out, Cow::Borrowed(_)));
    }
}
