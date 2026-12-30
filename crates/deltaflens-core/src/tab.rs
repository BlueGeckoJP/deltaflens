use std::path::{Path, PathBuf};

use crate::TabId;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TabContent {
    Viewer {
        path: PathBuf,
    },
    /// Shows the contents of `dir`.
    Explorer {
        dir: PathBuf,
    },
    /// Shows the settings and changes them.
    Settings,
}

impl TabContent {
    /// The folder that holds the image or folder shown, if any.
    #[must_use]
    pub fn folder(&self) -> Option<&Path> {
        match self {
            Self::Viewer { path } => path.parent(),
            Self::Explorer { dir } => dir.parent(),
            Self::Settings => None,
        }
    }

    /// The on-disk path shown by this tab paired with whether it is a
    /// directory, or `None` for tabs without a path.
    #[must_use]
    pub fn path_and_is_dir(&self) -> Option<(&Path, bool)> {
        match self {
            Self::Viewer { path } => Some((path, false)),
            Self::Explorer { dir } => Some((dir, true)),
            Self::Settings => None,
        }
    }

    /// Whether `path` can be opened from a file drop: a folder or a supported
    /// media file. Symbolic links are followed.
    #[must_use]
    pub fn accepts_drop_path(path: &Path) -> bool {
        path.is_dir() || (crate::is_supported_media(path) && path.is_file())
    }

    /// Resolves a dropped `path` into the tab content to open, normalizing it
    /// to an absolute path when possible. Returns `None` for unsupported files
    /// and paths that do not exist.
    #[must_use]
    pub fn from_drop_path(path: &Path) -> Option<Self> {
        if path.is_dir() {
            let dir = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
            Some(Self::Explorer { dir })
        } else if crate::is_supported_media(path) && path.is_file() {
            let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
            Some(Self::Viewer { path })
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tab {
    id: TabId,
    content: TabContent,
}

impl Tab {
    pub(crate) fn new(id: TabId, content: TabContent) -> Self {
        Self { id, content }
    }

    #[must_use]
    pub fn id(&self) -> TabId {
        self.id
    }

    #[must_use]
    pub fn content(&self) -> &TabContent {
        &self.content
    }

    pub(crate) fn set_content(&mut self, content: TabContent) {
        self.content = content;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_holds_what_the_tab_shows() {
        let viewer = TabContent::Viewer {
            path: PathBuf::from("/photos/kyoto/torii.jxl"),
        };
        let explorer = TabContent::Explorer {
            dir: PathBuf::from("/photos/kyoto"),
        };
        assert_eq!(viewer.folder(), Some(Path::new("/photos/kyoto")));
        assert_eq!(explorer.folder(), Some(Path::new("/photos")));
        assert_eq!(TabContent::Settings.folder(), None);
    }

    #[test]
    fn path_and_is_dir_returns_on_disk_path() {
        let viewer = TabContent::Viewer {
            path: PathBuf::from("/photos/kyoto/torii.jxl"),
        };
        let explorer = TabContent::Explorer {
            dir: PathBuf::from("/photos/kyoto"),
        };
        assert_eq!(
            viewer.path_and_is_dir(),
            Some((Path::new("/photos/kyoto/torii.jxl"), false))
        );
        assert_eq!(
            explorer.path_and_is_dir(),
            Some((Path::new("/photos/kyoto"), true))
        );
        assert_eq!(TabContent::Settings.path_and_is_dir(), None);
    }

    #[test]
    fn drop_path_resolves_folders_and_supported_media() {
        let dir = crate::test_util::TempDir::with_files(
            "drop-path",
            &["photo.png", "PHOTO.PNG", "notes.txt"],
        );
        let sub = dir.path().join("album");
        let png_dir = dir.path().join("looks-like.png");
        std::fs::create_dir(&sub).unwrap();
        std::fs::create_dir(&png_dir).unwrap();

        assert!(TabContent::accepts_drop_path(&sub));
        assert_eq!(
            TabContent::from_drop_path(&sub),
            Some(TabContent::Explorer {
                dir: std::path::absolute(&sub).unwrap()
            })
        );

        assert!(TabContent::accepts_drop_path(&png_dir));
        assert_eq!(
            TabContent::from_drop_path(&png_dir),
            Some(TabContent::Explorer {
                dir: std::path::absolute(&png_dir).unwrap()
            })
        );

        for name in ["photo.png", "PHOTO.PNG"] {
            let file = dir.path().join(name);
            assert!(TabContent::accepts_drop_path(&file));
            assert_eq!(
                TabContent::from_drop_path(&file),
                Some(TabContent::Viewer {
                    path: std::path::absolute(&file).unwrap()
                })
            );
        }

        let notes = dir.path().join("notes.txt");
        assert!(!TabContent::accepts_drop_path(&notes));
        assert_eq!(TabContent::from_drop_path(&notes), None);

        let missing = dir.path().join("missing.png");
        assert!(!TabContent::accepts_drop_path(&missing));
        assert_eq!(TabContent::from_drop_path(&missing), None);
    }

    #[cfg(unix)]
    #[test]
    fn drop_path_follows_symlinks() {
        use std::os::unix::fs::symlink;

        let dir = crate::test_util::TempDir::with_files("drop-path-symlink", &["photo.png"]);
        let sub = dir.path().join("album");
        std::fs::create_dir(&sub).unwrap();

        let folder_link = dir.path().join("album-link");
        let file_link = dir.path().join("photo-link.png");
        let broken_link = dir.path().join("broken-link.png");
        symlink(&sub, &folder_link).unwrap();
        symlink(dir.path().join("photo.png"), &file_link).unwrap();
        symlink(dir.path().join("does-not-exist.png"), &broken_link).unwrap();

        assert!(TabContent::accepts_drop_path(&folder_link));
        assert_eq!(
            TabContent::from_drop_path(&folder_link),
            Some(TabContent::Explorer {
                dir: std::path::absolute(&folder_link).unwrap()
            })
        );

        assert!(TabContent::accepts_drop_path(&file_link));
        assert_eq!(
            TabContent::from_drop_path(&file_link),
            Some(TabContent::Viewer {
                path: std::path::absolute(&file_link).unwrap()
            })
        );

        assert!(!TabContent::accepts_drop_path(&broken_link));
        assert_eq!(TabContent::from_drop_path(&broken_link), None);
    }
}
