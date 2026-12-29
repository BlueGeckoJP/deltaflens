use std::{
    cmp::Ordering,
    path::{Path, PathBuf},
};

use eyre::{Result, WrapErr};

use crate::{is_supported_image, is_supported_media, platform::is_hidden};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Previous,
    Next,
}

impl Direction {
    fn opposite(self) -> Self {
        match self {
            Self::Previous => Self::Next,
            Self::Next => Self::Previous,
        }
    }
}

/// Lists the files in `dir` that [`is_supported_media`] accepts, images and
/// videos together, in natural order of their file names. Hidden files, whose
/// names start with a dot, are left out unless `show_hidden` is set, as in the
/// explorer.
///
/// # Errors
///
/// Returns an error if the directory cannot be read.
pub fn list_media(dir: &Path, show_hidden: bool) -> Result<Vec<PathBuf>> {
    list_media_inner(dir, show_hidden).wrap_err_with(|| format!("failed to list {}", dir.display()))
}

fn list_media_inner(dir: &Path, show_hidden: bool) -> Result<Vec<PathBuf>> {
    let mut media = Vec::new();
    for entry in dir.read_dir()? {
        let path = entry?.path();
        let shown = show_hidden || !is_hidden(&path);
        // `is_file` follows symbolic links.
        if shown && is_supported_media(&path) && path.is_file() {
            media.push(path);
        }
    }
    media.sort_by(|a, b| compare_names(a, b));
    Ok(media)
}

/// Returns the file next to `current` in `media`, which must be sorted by
/// [`list_media`]. Wraps around at both ends.
///
/// If `current` is not in `media`, returns the file that would be next to it.
/// Returns `None` if `media` is empty.
#[must_use]
pub fn neighbor_media<'a>(
    media: &'a [PathBuf],
    current: &Path,
    direction: Direction,
) -> Option<&'a Path> {
    if media.is_empty() {
        return None;
    }
    let index = media.binary_search_by(|file| compare_names(file, current));
    let next = match (index, direction) {
        (Ok(index), Direction::Next) => index + 1,
        // The file at the insertion point is the next one.
        (Err(index), Direction::Next) => index,
        (Ok(index) | Err(index), Direction::Previous) => {
            index.checked_sub(1).unwrap_or(media.len() - 1)
        }
    };
    Some(&media[next % media.len()])
}

/// Returns the images to decode ahead of time around `current`, the most
/// likely to be shown next first: up to `count` images in `direction`, then up
/// to `count` images the other way. `media` must be sorted by [`list_media`].
/// Wraps around at both ends like [`neighbor_media`].
///
/// Videos are played rather than decoded, so they are passed over and leave
/// room for the images beyond them. Neither `current` nor any image is
/// returned twice, so a small folder gives fewer images.
#[must_use]
pub fn prefetch_images<'a>(
    media: &'a [PathBuf],
    current: &Path,
    direction: Direction,
    count: usize,
) -> Vec<&'a Path> {
    let mut prefetch: Vec<&Path> = Vec::new();
    for direction in [direction, direction.opposite()] {
        let images = around(media, current, direction)
            .filter(|file| is_supported_image(file))
            .take(count);
        for image in images {
            if prefetch.contains(&image) {
                break;
            }
            prefetch.push(image);
        }
    }
    prefetch
}

/// The files of `media` from the one next to `current` in `direction` on,
/// wrapping around, each once and without `current`.
fn around<'a>(
    media: &'a [PathBuf],
    current: &Path,
    direction: Direction,
) -> impl Iterator<Item = &'a Path> {
    let len = media.len();
    let search = media.binary_search_by(|file| compare_names(file, current));
    // `media` is not empty if `current` is in it.
    let others = if search.is_ok() { len - 1 } else { len };
    (1..=others).map(move |step| {
        let at = match (search, direction) {
            (Ok(index), Direction::Next) => index + step,
            // The file at the insertion point is the next one.
            (Err(index), Direction::Next) => index + step - 1,
            (Ok(index) | Err(index), Direction::Previous) => index + len - step,
        };
        media[at % len].as_path()
    })
}

/// Natural, case-insensitive order of file names. Ties are broken so that the
/// order is total.
pub(crate) fn compare_names(a: &Path, b: &Path) -> Ordering {
    let (a, b) = (
        a.file_name().unwrap_or_default(),
        b.file_name().unwrap_or_default(),
    );
    let (a_lossy, b_lossy) = (a.to_string_lossy(), b.to_string_lossy());
    natord::compare_ignore_case(&a_lossy, &b_lossy)
        .then_with(|| natord::compare(&a_lossy, &b_lossy))
        .then_with(|| a.cmp(b))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::test_util::TempDir;

    fn paths(names: &[&str]) -> Vec<PathBuf> {
        names
            .iter()
            .map(|name| PathBuf::from("/d").join(name))
            .collect()
    }

    fn neighbor(images: &[PathBuf], current: &str, direction: Direction) -> Option<String> {
        neighbor_media(images, &Path::new("/d").join(current), direction)
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
    }

    #[test]
    fn list_media_in_natural_order() {
        let dir = TempDir::with_files("folder-natural", &["img10.png", "img2.png", "img1.png"]);
        let images = list_media(dir.path(), false).unwrap();
        assert_eq!(dir.names(&images), ["img1.png", "img2.png", "img10.png"]);
    }

    #[test]
    fn list_media_ignores_case() {
        let dir = TempDir::with_files("folder-case", &["b.png", "A.png", "c.JPG"]);
        let images = list_media(dir.path(), false).unwrap();
        assert_eq!(dir.names(&images), ["A.png", "b.png", "c.JPG"]);
    }

    #[test]
    fn list_media_includes_avif_only_with_its_feature() {
        let dir = TempDir::with_files("folder-avif", &["a.png", "b.avif"]);
        let images = list_media(dir.path(), false).unwrap();
        let expected: &[&str] = if cfg!(feature = "avif") {
            &["a.png", "b.avif"]
        } else {
            &["a.png"]
        };
        assert_eq!(dir.names(&images), expected);
    }

    #[test]
    fn list_media_includes_heif_only_with_its_feature() {
        let dir = TempDir::with_files("folder-heif", &["a.png", "b.heic", "c.heif", "d.HIF"]);
        let images = list_media(dir.path(), false).unwrap();
        let expected: &[&str] = if cfg!(feature = "heif") {
            &["a.png", "b.heic", "c.heif", "d.HIF"]
        } else {
            &["a.png"]
        };
        assert_eq!(dir.names(&images), expected);
    }

    #[test]
    fn list_media_includes_videos_only_with_their_feature() {
        let dir = TempDir::with_files(
            "folder-video",
            &["c.png", "a.MP4", "b.webm", "d.jxl", "e.txt"],
        );
        fs::create_dir(dir.path().join("f.mkv")).unwrap();
        let media = list_media(dir.path(), false).unwrap();
        let expected: &[&str] = if cfg!(feature = "video") {
            &["a.MP4", "b.webm", "c.png", "d.jxl"]
        } else {
            &["c.png", "d.jxl"]
        };
        assert_eq!(dir.names(&media), expected);
    }

    #[test]
    fn list_media_skips_unsupported_files_and_directories() {
        let dir = TempDir::with_files("folder-unsupported", &["a.png", "notes.txt", "b.dds", "c"]);
        fs::create_dir(dir.path().join("folder.png")).unwrap();
        let images = list_media(dir.path(), false).unwrap();
        assert_eq!(dir.names(&images), ["a.png"]);
    }

    #[test]
    fn list_media_includes_hidden_files_when_shown() {
        let dir = TempDir::with_files("folder-hidden-shown", &["a.png", ".b.png"]);
        let images = list_media(dir.path(), true).unwrap();
        assert_eq!(dir.names(&images), [".b.png", "a.png"]);
    }

    #[test]
    fn list_media_skips_hidden_files() {
        let dir = TempDir::with_files("folder-hidden", &["a.png", ".b.png", "c.png"]);
        let images = list_media(dir.path(), false).unwrap();
        assert_eq!(dir.names(&images), ["a.png", "c.png"]);
    }

    #[test]
    fn hidden_image_moves_to_the_images_around_it() {
        let dir = TempDir::with_files("folder-hidden-neighbor", &["a.png", ".b.png", "c.png"]);
        let images = list_media(dir.path(), false).unwrap();
        let hidden = dir.path().join(".b.png");
        let name = |path: &Path| path.file_name().unwrap().to_string_lossy().into_owned();
        // ".b.png" sorts before "a.png", as the dot comes first.
        let next = neighbor_media(&images, &hidden, Direction::Next).unwrap();
        assert_eq!(name(next), "a.png");
        let previous = neighbor_media(&images, &hidden, Direction::Previous).unwrap();
        assert_eq!(name(previous), "c.png");
        let prefetch: Vec<String> = prefetch_images(&images, &hidden, Direction::Next, 2)
            .into_iter()
            .map(name)
            .collect();
        assert_eq!(prefetch, ["a.png", "c.png"]);
    }

    #[test]
    fn list_media_of_empty_directory() {
        let dir = TempDir::with_files("folder-empty", &[]);
        assert_eq!(
            list_media(dir.path(), false).unwrap(),
            Vec::<PathBuf>::new()
        );
    }

    #[test]
    fn list_media_of_missing_directory_fails() {
        let dir = TempDir::with_files("folder-missing", &[]);
        assert!(list_media(&dir.path().join("missing"), false).is_err());
    }

    #[test]
    fn neighbor_moves_by_one() {
        let images = paths(&["a.png", "b.png", "c.png"]);
        assert_eq!(
            neighbor(&images, "b.png", Direction::Next).unwrap(),
            "c.png"
        );
        assert_eq!(
            neighbor(&images, "b.png", Direction::Previous).unwrap(),
            "a.png"
        );
    }

    #[test]
    fn neighbor_wraps_around() {
        let images = paths(&["a.png", "b.png", "c.png"]);
        assert_eq!(
            neighbor(&images, "c.png", Direction::Next).unwrap(),
            "a.png"
        );
        assert_eq!(
            neighbor(&images, "a.png", Direction::Previous).unwrap(),
            "c.png"
        );
    }

    #[test]
    fn neighbor_follows_natural_order() {
        let images = paths(&["img2.png", "img10.png"]);
        assert_eq!(
            neighbor(&images, "img2.png", Direction::Next).unwrap(),
            "img10.png"
        );
    }

    #[test]
    fn neighbor_of_missing_image_uses_its_position() {
        let images = paths(&["a.png", "c.png", "e.png"]);
        assert_eq!(
            neighbor(&images, "d.png", Direction::Next).unwrap(),
            "e.png"
        );
        assert_eq!(
            neighbor(&images, "d.png", Direction::Previous).unwrap(),
            "c.png"
        );
        assert_eq!(
            neighbor(&images, "f.png", Direction::Next).unwrap(),
            "a.png"
        );
        assert_eq!(
            neighbor(&images, "0.png", Direction::Previous).unwrap(),
            "e.png"
        );
    }

    #[test]
    fn neighbor_of_only_image_is_itself() {
        let images = paths(&["a.png"]);
        assert_eq!(
            neighbor(&images, "a.png", Direction::Next).unwrap(),
            "a.png"
        );
        assert_eq!(
            neighbor(&images, "a.png", Direction::Previous).unwrap(),
            "a.png"
        );
    }

    #[test]
    fn neighbor_in_empty_list_is_none() {
        assert_eq!(neighbor(&[], "a.png", Direction::Next), None);
    }

    fn prefetch(images: &[PathBuf], current: &str, direction: Direction) -> Vec<String> {
        prefetch_images(images, &Path::new("/d").join(current), direction, 2)
            .into_iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn prefetch_puts_the_direction_of_travel_first() {
        let images = paths(&["a.png", "b.png", "c.png", "d.png", "e.png", "f.png"]);
        assert_eq!(
            prefetch(&images, "c.png", Direction::Next),
            ["d.png", "e.png", "b.png", "a.png"]
        );
        assert_eq!(
            prefetch(&images, "c.png", Direction::Previous),
            ["b.png", "a.png", "d.png", "e.png"]
        );
    }

    #[test]
    fn prefetch_wraps_around_at_the_ends() {
        let images = paths(&["a.png", "b.png", "c.png", "d.png", "e.png", "f.png"]);
        assert_eq!(
            prefetch(&images, "f.png", Direction::Next),
            ["a.png", "b.png", "e.png", "d.png"]
        );
        assert_eq!(
            prefetch(&images, "a.png", Direction::Next),
            ["b.png", "c.png", "f.png", "e.png"]
        );
    }

    #[test]
    fn prefetch_in_small_folder_gives_each_image_once() {
        let images = paths(&["a.png", "b.png", "c.png"]);
        assert_eq!(
            prefetch(&images, "a.png", Direction::Next),
            ["b.png", "c.png"]
        );
        let images = paths(&["a.png", "b.png"]);
        assert_eq!(prefetch(&images, "a.png", Direction::Previous), ["b.png"]);
    }

    #[test]
    fn prefetch_in_folder_of_one_image_is_empty() {
        let images = paths(&["a.png"]);
        assert_eq!(
            prefetch(&images, "a.png", Direction::Next),
            Vec::<String>::new()
        );
    }

    #[test]
    fn neighbor_goes_through_images_and_videos_in_order() {
        let media = paths(&["a.png", "b.mp4", "c.mp4", "d.png"]);
        assert_eq!(neighbor(&media, "a.png", Direction::Next).unwrap(), "b.mp4");
        assert_eq!(neighbor(&media, "b.mp4", Direction::Next).unwrap(), "c.mp4");
        assert_eq!(neighbor(&media, "c.mp4", Direction::Next).unwrap(), "d.png");
        assert_eq!(
            neighbor(&media, "d.png", Direction::Previous).unwrap(),
            "c.mp4"
        );
        assert_eq!(
            neighbor(&media, "a.png", Direction::Previous).unwrap(),
            "d.png"
        );
    }

    #[test]
    fn prefetch_passes_over_videos() {
        // Not even with the `video` feature are videos decoded as images.
        let media = paths(&["a.png", "b.mp4", "c.mp4", "d.png"]);
        assert_eq!(prefetch(&media, "a.png", Direction::Next), ["d.png"]);
        assert_eq!(prefetch(&media, "d.png", Direction::Previous), ["a.png"]);
    }

    #[test]
    fn videos_leave_room_for_the_images_beyond_them() {
        let media = paths(&[
            "a.png", "b.mp4", "c.png", "d.webm", "e.png", "f.png", "g.mkv", "h.png",
        ]);
        assert_eq!(
            prefetch(&media, "c.png", Direction::Next),
            ["e.png", "f.png", "a.png", "h.png"]
        );
        assert_eq!(
            prefetch(&media, "c.png", Direction::Previous),
            ["a.png", "h.png", "e.png", "f.png"]
        );
    }

    #[test]
    fn prefetch_from_a_video_gives_the_images_around_it() {
        let media = paths(&["a.png", "b.png", "c.mp4", "d.png", "e.png"]);
        assert_eq!(
            prefetch(&media, "c.mp4", Direction::Next),
            ["d.png", "e.png", "b.png", "a.png"]
        );
    }

    #[test]
    fn prefetch_in_folder_of_videos_is_empty() {
        let media = paths(&["a.mp4", "b.webm", "c.mkv"]);
        for current in ["a.mp4", "b.webm", "missing.mp4"] {
            assert_eq!(
                prefetch(&media, current, Direction::Next),
                Vec::<String>::new()
            );
        }
    }

    #[test]
    fn prefetch_of_missing_image_uses_its_position() {
        let images = paths(&["a.png", "c.png", "e.png"]);
        assert_eq!(
            prefetch(&images, "d.png", Direction::Next),
            ["e.png", "a.png", "c.png"]
        );
        assert_eq!(
            prefetch(&[], "a.png", Direction::Next),
            Vec::<String>::new()
        );
    }
}
