//! Settings, kept in a TOML file that the user may also edit by hand.

use std::{
    fs,
    io::ErrorKind,
    ops::RangeInclusive,
    path::{Path, PathBuf},
};

use eyre::{Result, WrapErr, eyre};
use toml_edit::{DocumentMut, Item, Value};

use crate::platform;

/// The sizes of thumbnails that can be set, in logical pixels.
pub const THUMBNAIL_SIZES: RangeInclusive<u32> = 64..=512;
/// The memory for decoded images that can be set, in MiB.
pub const IMAGE_CACHE_MIBS: RangeInclusive<u32> = 128..=65_536;

const THUMBNAIL_SIZE: &str = "thumbnail_size";
const SHOW_HIDDEN_FILES: &str = "show_hidden_files";
const IMAGE_CACHE_MIB: &str = "image_cache_mib";
const OPEN_COMMAND: &str = "open_command";
const THEME: &str = "theme";
const FOLDER_ICON: &str = "folder_icon";
const VERTICAL_TABS: &str = "vertical_tabs";
const HORIZONTAL_TABS: &str = "horizontal_tabs";
const CLAMP_SHORT_ANIMATION_DELAYS: &str = "clamp_short_animation_delays";

/// Which colors the application uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemeChoice {
    /// Light or dark, as the system is.
    #[default]
    System,
    Dark,
    Light,
}

impl ThemeChoice {
    /// The value in the settings file.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        [Self::System, Self::Dark, Self::Light]
            .into_iter()
            .find(|choice| choice.name() == name)
    }
}

/// Which icon represents folders in the explorer and the vertical tabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FolderIcon {
    /// The icon of the system icon theme, falling back to the built-in one.
    #[default]
    System,
    /// The simple icon drawn by the application.
    Builtin,
}

impl FolderIcon {
    /// The value in the settings file.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Builtin => "builtin",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        [Self::System, Self::Builtin]
            .into_iter()
            .find(|choice| choice.name() == name)
    }
}

/// How the vertical tabs, a column at the left of the window that lists the
/// tabs of every pane, are shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VerticalTabs {
    /// Not shown.
    #[default]
    Off,
    /// A narrow column of thumbnails.
    Rail,
    /// A wide column of the names of the tabs, under each pane.
    Full,
}

impl VerticalTabs {
    /// The value in the settings file.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Rail => "rail",
            Self::Full => "full",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        [Self::Off, Self::Rail, Self::Full]
            .into_iter()
            .find(|mode| mode.name() == name)
    }
}

/// The settings of the application.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// The longest side of thumbnails in the explorer, in logical pixels.
    pub thumbnail_size: u32,
    /// Whether the explorer and moving between images include hidden files.
    pub show_hidden_files: bool,
    /// The memory for decoded images, in MiB.
    pub image_cache_mib: u32,
    /// The command that opens a file with another application, where
    /// `<path>` stands for the file.
    pub open_command: String,
    pub theme: ThemeChoice,
    pub folder_icon: FolderIcon,
    pub vertical_tabs: VerticalTabs,
    /// Whether each pane has a tab bar at its top.
    pub horizontal_tabs: bool,
    /// Whether frames of animations with delays too short to be meant are
    /// shown for 100 ms, as browsers do.
    pub clamp_short_animation_delays: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            thumbnail_size: 128,
            show_hidden_files: false,
            image_cache_mib: 1024,
            open_command: platform::DEFAULT_OPEN_COMMAND.to_owned(),
            theme: ThemeChoice::default(),
            folder_icon: FolderIcon::default(),
            vertical_tabs: VerticalTabs::default(),
            horizontal_tabs: true,
            clamp_short_animation_delays: true,
        }
    }
}

impl Settings {
    /// The settings file: `config.toml` in the configuration directory of the
    /// application.
    #[must_use]
    pub fn path() -> Option<PathBuf> {
        Some(platform::config_dir()?.join("deltaflens/config.toml"))
    }

    /// Reads the settings from `path`.
    ///
    /// Without the file, the defaults are used. A setting that cannot be read
    /// keeps its default, and why is told in the returned messages, so that a
    /// mistake in the file does not keep the application from starting.
    #[must_use]
    pub fn load(path: &Path) -> (Self, Vec<String>) {
        match fs::read_to_string(path) {
            Ok(text) => Self::parse(&text),
            Err(error) if error.kind() == ErrorKind::NotFound => (Self::default(), Vec::new()),
            Err(error) => (
                Self::default(),
                vec![format!("Failed to read {}: {error}", path.display())],
            ),
        }
    }

    /// Reads the settings from the text of a settings file, as [`Self::load`]
    /// does.
    #[must_use]
    pub fn parse(text: &str) -> (Self, Vec<String>) {
        let mut settings = Self::default();
        let mut errors = Vec::new();
        let document = match text.parse::<DocumentMut>() {
            Ok(document) => document,
            Err(error) => {
                errors.push(format!("The settings file is not valid TOML: {error}"));
                return (settings, errors);
            }
        };
        for (key, item) in document.iter() {
            let value = item.as_value();
            let applied =
                match key {
                    THUMBNAIL_SIZE => read_number(value, THUMBNAIL_SIZES)
                        .map(|size| settings.thumbnail_size = size),
                    SHOW_HIDDEN_FILES => value
                        .and_then(Value::as_bool)
                        .map(|show| settings.show_hidden_files = show)
                        .ok_or_else(|| "true or false".to_owned()),
                    IMAGE_CACHE_MIB => read_number(value, IMAGE_CACHE_MIBS)
                        .map(|mib| settings.image_cache_mib = mib),
                    OPEN_COMMAND => value
                        .and_then(Value::as_str)
                        .filter(|command| !command.trim().is_empty())
                        .map(|command| command.clone_into(&mut settings.open_command))
                        .ok_or_else(|| "a command, such as \"xdg-open <path>\"".to_owned()),
                    THEME => value
                        .and_then(Value::as_str)
                        .and_then(ThemeChoice::from_name)
                        .map(|theme| settings.theme = theme)
                        .ok_or_else(|| "\"system\", \"dark\" or \"light\"".to_owned()),
                    FOLDER_ICON => value
                        .and_then(Value::as_str)
                        .and_then(FolderIcon::from_name)
                        .map(|icon| settings.folder_icon = icon)
                        .ok_or_else(|| "\"system\" or \"builtin\"".to_owned()),
                    VERTICAL_TABS => value
                        .and_then(Value::as_str)
                        .and_then(VerticalTabs::from_name)
                        .map(|mode| settings.vertical_tabs = mode)
                        .ok_or_else(|| "\"off\", \"rail\" or \"full\"".to_owned()),
                    HORIZONTAL_TABS => value
                        .and_then(Value::as_bool)
                        .map(|shown| settings.horizontal_tabs = shown)
                        .ok_or_else(|| "true or false".to_owned()),
                    CLAMP_SHORT_ANIMATION_DELAYS => value
                        .and_then(Value::as_bool)
                        .map(|clamp| settings.clamp_short_animation_delays = clamp)
                        .ok_or_else(|| "true or false".to_owned()),
                    _ => {
                        errors.push(format!("Unknown setting \"{key}\"."));
                        continue;
                    }
                };
            if let Err(expected) = applied {
                errors.push(format!(
                    "\"{key}\" must be {expected}. The default is used."
                ));
            }
        }
        (settings, errors)
    }

    /// The text of a settings file with these settings, made from `text` by
    /// changing only the settings that differ from it. Comments and the
    /// settings it does not know are kept.
    ///
    /// # Errors
    ///
    /// Returns an error if `text` is not valid TOML.
    pub fn merge_into(&self, text: &str) -> Result<String> {
        let mut document = text
            .parse::<DocumentMut>()
            .wrap_err("the settings file is not valid TOML")?;
        let (current, _) = Self::parse(text);
        if current.thumbnail_size != self.thumbnail_size {
            set(
                &mut document,
                THUMBNAIL_SIZE,
                i64::from(self.thumbnail_size),
            );
        }
        if current.show_hidden_files != self.show_hidden_files {
            set(&mut document, SHOW_HIDDEN_FILES, self.show_hidden_files);
        }
        if current.image_cache_mib != self.image_cache_mib {
            set(
                &mut document,
                IMAGE_CACHE_MIB,
                i64::from(self.image_cache_mib),
            );
        }
        if current.open_command != self.open_command {
            set(&mut document, OPEN_COMMAND, self.open_command.as_str());
        }
        if current.theme != self.theme {
            set(&mut document, THEME, self.theme.name());
        }
        if current.folder_icon != self.folder_icon {
            set(&mut document, FOLDER_ICON, self.folder_icon.name());
        }
        if current.vertical_tabs != self.vertical_tabs {
            set(&mut document, VERTICAL_TABS, self.vertical_tabs.name());
        }
        if current.horizontal_tabs != self.horizontal_tabs {
            set(&mut document, HORIZONTAL_TABS, self.horizontal_tabs);
        }
        if current.clamp_short_animation_delays != self.clamp_short_animation_delays {
            set(
                &mut document,
                CLAMP_SHORT_ANIMATION_DELAYS,
                self.clamp_short_animation_delays,
            );
        }
        Ok(document.to_string())
    }

    /// Writes these settings to `path` as [`Self::merge_into`] does, creating
    /// the file and its folder if there are none. The file is replaced at
    /// once, so that a reader never sees it half written.
    ///
    /// # Errors
    ///
    /// Returns an error if the file is not valid TOML or cannot be written.
    pub fn save(&self, path: &Path) -> Result<()> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == ErrorKind::NotFound => String::new(),
            Err(error) => {
                return Err(error).wrap_err_with(|| format!("failed to read {}", path.display()));
            }
        };
        let text = self.merge_into(&text)?;
        let dir = path
            .parent()
            .ok_or_else(|| eyre!("{} has no folder", path.display()))?;
        fs::create_dir_all(dir)?;
        let temporary = dir.join(".config.toml.new");
        fs::write(&temporary, text)?;
        fs::rename(&temporary, path).wrap_err_with(|| format!("failed to write {}", path.display()))
    }
}

/// Sets `key` to `value`, keeping the spaces and the comment around the old
/// value.
fn set(document: &mut DocumentMut, key: &str, value: impl Into<Value>) {
    let mut value = value.into();
    if let Some(old) = document.get(key).and_then(Item::as_value) {
        *value.decor_mut() = old.decor().clone();
    }
    document[key] = Item::Value(value);
}

/// Reads a whole number in `range`, or tells what was expected.
fn read_number(value: Option<&Value>, range: RangeInclusive<u32>) -> Result<u32, String> {
    value
        .and_then(Value::as_integer)
        .and_then(|number| u32::try_from(number).ok())
        .filter(|number| range.contains(number))
        .ok_or_else(|| format!("a whole number from {} to {}", range.start(), range.end()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::TempDir;

    #[test]
    fn missing_file_gives_defaults_without_errors() {
        let dir = TempDir::with_files("settings-missing", &[]);
        let (settings, errors) = Settings::load(&dir.path().join("config.toml"));
        assert_eq!(settings, Settings::default());
        assert_eq!(errors, Vec::<String>::new());
    }

    #[test]
    fn settings_are_read() {
        let (settings, errors) = Settings::parse(
            "thumbnail_size = 256\n\
             show_hidden_files = true\n\
             image_cache_mib = 2048\n\
             open_command = \"gimp <path>\"\n\
             theme = \"light\"\n\
             folder_icon = \"builtin\"\n\
             vertical_tabs = \"rail\"\n\
             horizontal_tabs = false\n\
             clamp_short_animation_delays = false\n",
        );
        assert_eq!(
            settings,
            Settings {
                thumbnail_size: 256,
                show_hidden_files: true,
                image_cache_mib: 2048,
                open_command: "gimp <path>".to_owned(),
                theme: ThemeChoice::Light,
                folder_icon: FolderIcon::Builtin,
                vertical_tabs: VerticalTabs::Rail,
                horizontal_tabs: false,
                clamp_short_animation_delays: false,
            }
        );
        assert_eq!(errors, Vec::<String>::new());
    }

    #[test]
    fn broken_file_gives_defaults_and_an_error() {
        let (settings, errors) = Settings::parse("thumbnail_size = \n[");
        assert_eq!(settings, Settings::default());
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("not valid TOML"), "{errors:?}");
    }

    #[test]
    fn bad_value_keeps_its_default_only() {
        let (settings, errors) = Settings::parse(
            "thumbnail_size = 9999\n\
             show_hidden_files = \"yes\"\n\
             image_cache_mib = 512\n\
             open_command = \"  \"\n\
             horizontal_tabs = \"no\"\n",
        );
        assert_eq!(
            settings,
            Settings {
                image_cache_mib: 512,
                ..Settings::default()
            }
        );
        assert_eq!(errors.len(), 4, "{errors:?}");
        assert!(errors[0].contains("\"thumbnail_size\" must be a whole number from 64 to 512"));
    }

    #[test]
    fn unknown_theme_keeps_the_default() {
        let (settings, errors) = Settings::parse("theme = \"blue\"\n");
        assert_eq!(settings.theme, ThemeChoice::System);
        assert_eq!(
            errors,
            ["\"theme\" must be \"system\", \"dark\" or \"light\". The default is used."]
        );
    }

    #[test]
    fn theme_is_written_by_name() {
        let settings = Settings {
            theme: ThemeChoice::Dark,
            ..Settings::default()
        };
        assert_eq!(settings.merge_into("").unwrap(), "theme = \"dark\"\n");
    }

    #[test]
    fn unknown_folder_icon_keeps_the_default() {
        let (settings, errors) = Settings::parse("folder_icon = \"custom\"\n");
        assert_eq!(settings.folder_icon, FolderIcon::System);
        assert_eq!(
            errors,
            ["\"folder_icon\" must be \"system\" or \"builtin\". The default is used."]
        );
    }

    #[test]
    fn folder_icon_is_written_by_name() {
        let settings = Settings {
            folder_icon: FolderIcon::Builtin,
            ..Settings::default()
        };
        assert_eq!(
            settings.merge_into("").unwrap(),
            "folder_icon = \"builtin\"\n"
        );
        let text = "folder_icon = \"builtin\"\n";
        assert_eq!(
            Settings::default().merge_into(text).unwrap(),
            "folder_icon = \"system\"\n"
        );
    }

    #[test]
    fn unknown_vertical_tabs_keeps_the_default() {
        let (settings, errors) = Settings::parse("vertical_tabs = \"wide\"\n");
        assert_eq!(settings.vertical_tabs, VerticalTabs::Off);
        assert_eq!(
            errors,
            ["\"vertical_tabs\" must be \"off\", \"rail\" or \"full\". The default is used."]
        );
    }

    #[test]
    fn vertical_tabs_are_written_by_name() {
        let settings = Settings {
            vertical_tabs: VerticalTabs::Full,
            ..Settings::default()
        };
        assert_eq!(
            settings.merge_into("").unwrap(),
            "vertical_tabs = \"full\"\n"
        );
    }

    #[test]
    fn hiding_horizontal_tabs_is_written() {
        let settings = Settings {
            horizontal_tabs: false,
            ..Settings::default()
        };
        assert_eq!(
            settings.merge_into("").unwrap(),
            "horizontal_tabs = false\n"
        );
    }

    #[test]
    fn bad_clamp_short_animation_delays_keeps_clamping() {
        let (settings, errors) = Settings::parse("clamp_short_animation_delays = 1\n");
        assert!(settings.clamp_short_animation_delays);
        assert_eq!(
            errors,
            ["\"clamp_short_animation_delays\" must be true or false. The default is used."]
        );
    }

    #[test]
    fn not_clamping_short_animation_delays_is_written() {
        let settings = Settings {
            clamp_short_animation_delays: false,
            ..Settings::default()
        };
        assert_eq!(
            settings.merge_into("").unwrap(),
            "clamp_short_animation_delays = false\n"
        );
        // Back to the default, it is written too, as the file had it.
        let text = "clamp_short_animation_delays = false\n";
        assert_eq!(
            Settings::default().merge_into(text).unwrap(),
            "clamp_short_animation_delays = true\n"
        );
    }

    #[test]
    fn unknown_setting_is_an_error_but_not_fatal() {
        let (settings, errors) = Settings::parse("colour = \"red\"\nthumbnail_size = 96\n");
        assert_eq!(settings.thumbnail_size, 96);
        assert_eq!(errors, ["Unknown setting \"colour\"."]);
    }

    #[test]
    fn merge_keeps_comments_and_unknown_settings() {
        let text = "# My settings\n\
                    thumbnail_size = 96 # small\n\
                    \n\
                    # Kept as is.\n\
                    colour = \"red\"\n";
        let settings = Settings {
            thumbnail_size: 200,
            show_hidden_files: true,
            ..Settings::default()
        };
        assert_eq!(
            settings.merge_into(text).unwrap(),
            "# My settings\n\
             thumbnail_size = 200 # small\n\
             \n\
             # Kept as is.\n\
             colour = \"red\"\n\
             show_hidden_files = true\n"
        );
    }

    #[test]
    fn merge_into_empty_file_writes_only_changes() {
        let settings = Settings {
            image_cache_mib: 4096,
            ..Settings::default()
        };
        assert_eq!(settings.merge_into("").unwrap(), "image_cache_mib = 4096\n");
    }

    #[test]
    fn save_creates_the_folder_and_round_trips() {
        let dir = TempDir::with_files("settings-save", &[]);
        let path = dir.path().join("deltaflens/config.toml");
        let settings = Settings {
            open_command: "viewer --file=<path>".to_owned(),
            clamp_short_animation_delays: false,
            ..Settings::default()
        };
        settings.save(&path).unwrap();
        assert_eq!(Settings::load(&path), (settings, Vec::new()));
    }
}
