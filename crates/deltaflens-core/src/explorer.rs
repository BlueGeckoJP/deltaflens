//! The contents of a folder, as the explorer lists them.

use std::{
    path::{Path, PathBuf},
    time::SystemTime,
};

use eyre::{Result, WrapErr};

use crate::{folder::compare_names, is_supported_image, is_supported_video, platform};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    Folder,
    Image,
    /// Only with the `video` feature.
    Video,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub path: PathBuf,
    pub kind: EntryKind,
    /// `None` if the file system does not record it.
    pub modified: Option<SystemTime>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SortKey {
    /// Natural, case-insensitive order of file names.
    #[default]
    Name,
    /// Last modification time. Entries without one come first.
    Modified,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SortOrder {
    #[default]
    Ascending,
    Descending,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Sort {
    pub key: SortKey,
    pub order: SortOrder,
}

/// Lists the folders, supported images and supported videos in `dir`, in no
/// particular order. Hidden entries, whose names start with a dot, are left
/// out unless `show_hidden` is set.
///
/// # Errors
///
/// Returns an error if the directory cannot be read.
pub fn list_entries(dir: &Path, show_hidden: bool) -> Result<Vec<Entry>> {
    list_entries_inner(dir, show_hidden)
        .wrap_err_with(|| format!("failed to list {}", dir.display()))
}

fn list_entries_inner(dir: &Path, show_hidden: bool) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for entry in dir.read_dir()? {
        let path = entry?.path();
        if !show_hidden && platform::is_hidden(&path) {
            continue;
        }
        // `metadata` follows symbolic links. Entries it fails on, such as broken
        // links, cannot be opened anyway.
        let Ok(metadata) = path.metadata() else {
            continue;
        };
        let kind = if metadata.is_dir() {
            EntryKind::Folder
        } else if !metadata.is_file() {
            continue;
        } else if is_supported_image(&path) {
            EntryKind::Image
        } else if is_supported_video(&path) {
            EntryKind::Video
        } else {
            continue;
        };
        entries.push(Entry {
            path,
            kind,
            modified: metadata.modified().ok(),
        });
    }
    Ok(entries)
}

/// Sorts `entries` by `sort`, with folders first in either order. Images and
/// videos are sorted together.
pub fn sort_entries(entries: &mut [Entry], sort: Sort) {
    // Folders, then files.
    let group = |entry: &Entry| entry.kind != EntryKind::Folder;
    entries.sort_by(|a, b| {
        let order = match sort.key {
            SortKey::Name => compare_names(&a.path, &b.path),
            SortKey::Modified => a
                .modified
                .cmp(&b.modified)
                .then_with(|| compare_names(&a.path, &b.path)),
        };
        let order = match sort.order {
            SortOrder::Ascending => order,
            SortOrder::Descending => order.reverse(),
        };
        group(a).cmp(&group(b)).then(order)
    });
}

#[cfg(test)]
mod tests {
    use std::{fs, time::Duration};

    use super::*;
    use crate::test_util::TempDir;

    fn entry(name: &str, kind: EntryKind, modified: Option<u64>) -> Entry {
        Entry {
            path: PathBuf::from("/d").join(name),
            kind,
            modified: modified.map(|secs| SystemTime::UNIX_EPOCH + Duration::from_secs(secs)),
        }
    }

    fn names(entries: &[Entry]) -> Vec<String> {
        entries
            .iter()
            .map(|entry| {
                entry
                    .path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect()
    }

    fn sorted(mut entries: Vec<Entry>, key: SortKey, order: SortOrder) -> Vec<String> {
        sort_entries(&mut entries, Sort { key, order });
        names(&entries)
    }

    #[test]
    fn list_entries_returns_folders_and_images() {
        let dir = TempDir::with_files("explorer-list", &["a.png", "b.JXL", "notes.txt", "c"]);
        fs::create_dir(dir.path().join("sub")).unwrap();
        fs::create_dir(dir.path().join("folder.png")).unwrap();
        let mut entries = list_entries(dir.path(), false).unwrap();
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        let paths: Vec<_> = entries.iter().map(|entry| entry.path.clone()).collect();
        let kinds: Vec<_> = entries.iter().map(|entry| entry.kind).collect();
        assert_eq!(dir.names(&paths), ["a.png", "b.JXL", "folder.png", "sub"]);
        assert_eq!(
            kinds,
            [
                EntryKind::Image,
                EntryKind::Image,
                EntryKind::Folder,
                EntryKind::Folder
            ]
        );
        assert!(entries.iter().all(|entry| entry.modified.is_some()));
    }

    #[test]
    fn list_entries_includes_videos_only_with_their_feature() {
        let dir = TempDir::with_files("explorer-video", &["a.png", "b.mp4", "c.WebM", "d.txt"]);
        fs::create_dir(dir.path().join("e.mkv")).unwrap();
        let mut entries = list_entries(dir.path(), false).unwrap();
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        let kinds: Vec<_> = names(&entries)
            .into_iter()
            .zip(entries.iter().map(|entry| entry.kind))
            .collect();
        let mut expected = vec![("a.png", EntryKind::Image)];
        if cfg!(feature = "video") {
            expected.extend([("b.mp4", EntryKind::Video), ("c.WebM", EntryKind::Video)]);
        }
        expected.push(("e.mkv", EntryKind::Folder));
        let expected: Vec<_> = expected
            .into_iter()
            .map(|(name, kind)| (name.to_owned(), kind))
            .collect();
        assert_eq!(kinds, expected);
    }

    #[test]
    fn list_entries_skips_hidden_entries() {
        let dir = TempDir::with_files("explorer-hidden", &[".hidden.png", "shown.png"]);
        fs::create_dir(dir.path().join(".git")).unwrap();
        let entries = list_entries(dir.path(), false).unwrap();
        assert_eq!(names(&entries), ["shown.png"]);
        let mut entries = list_entries(dir.path(), true).unwrap();
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        assert_eq!(names(&entries), [".git", ".hidden.png", "shown.png"]);
    }

    #[test]
    fn list_entries_of_missing_directory_fails() {
        let dir = TempDir::with_files("explorer-missing", &[]);
        assert!(list_entries(&dir.path().join("missing"), false).is_err());
    }

    #[test]
    fn sort_by_name_puts_folders_first() {
        let entries = vec![
            entry("b.png", EntryKind::Image, None),
            entry("img10", EntryKind::Folder, None),
            entry("A.png", EntryKind::Image, None),
            entry("img2", EntryKind::Folder, None),
        ];
        assert_eq!(
            sorted(entries.clone(), SortKey::Name, SortOrder::Ascending),
            ["img2", "img10", "A.png", "b.png"]
        );
        assert_eq!(
            sorted(entries, SortKey::Name, SortOrder::Descending),
            ["img10", "img2", "b.png", "A.png"]
        );
    }

    #[test]
    fn sort_by_modified_puts_folders_first() {
        let entries = vec![
            entry("new.png", EntryKind::Image, Some(30)),
            entry("old", EntryKind::Folder, Some(10)),
            entry("old.png", EntryKind::Image, Some(10)),
            entry("new", EntryKind::Folder, Some(20)),
        ];
        assert_eq!(
            sorted(entries.clone(), SortKey::Modified, SortOrder::Ascending),
            ["old", "new", "old.png", "new.png"]
        );
        assert_eq!(
            sorted(entries, SortKey::Modified, SortOrder::Descending),
            ["new", "old", "new.png", "old.png"]
        );
    }

    #[test]
    fn sort_by_name_mixes_images_and_videos() {
        let entries = vec![
            entry("c.mp4", EntryKind::Video, None),
            entry("b.png", EntryKind::Image, None),
            entry("z", EntryKind::Folder, None),
            entry("a.webm", EntryKind::Video, None),
            entry("D.jxl", EntryKind::Image, None),
        ];
        assert_eq!(
            sorted(entries.clone(), SortKey::Name, SortOrder::Ascending),
            ["z", "a.webm", "b.png", "c.mp4", "D.jxl"]
        );
        assert_eq!(
            sorted(entries, SortKey::Name, SortOrder::Descending),
            ["z", "D.jxl", "c.mp4", "b.png", "a.webm"]
        );
    }

    #[test]
    fn sort_by_modified_mixes_images_and_videos() {
        let entries = vec![
            entry("old.mp4", EntryKind::Video, Some(10)),
            entry("new.png", EntryKind::Image, Some(40)),
            entry("folder", EntryKind::Folder, Some(50)),
            entry("newer.mkv", EntryKind::Video, Some(30)),
            entry("older.png", EntryKind::Image, Some(20)),
        ];
        assert_eq!(
            sorted(entries.clone(), SortKey::Modified, SortOrder::Ascending),
            ["folder", "old.mp4", "older.png", "newer.mkv", "new.png"]
        );
        assert_eq!(
            sorted(entries, SortKey::Modified, SortOrder::Descending),
            ["folder", "new.png", "newer.mkv", "older.png", "old.mp4"]
        );
    }

    #[test]
    fn sort_by_modified_breaks_ties_by_name() {
        let entries = vec![
            entry("b.png", EntryKind::Image, Some(10)),
            entry("a.png", EntryKind::Image, Some(10)),
            entry("unknown.png", EntryKind::Image, None),
        ];
        assert_eq!(
            sorted(entries, SortKey::Modified, SortOrder::Ascending),
            ["unknown.png", "a.png", "b.png"]
        );
    }
}
