//! Small versions of images and videos for the explorer.

use std::path::Path;

use eyre::Result;

use super::{DecodedImage, decode};
use crate::{downscale, is_supported_video, video::thumbnail_frame};

/// Decodes `path`, or takes a frame of it if it is a video, and shrinks it to
/// fit in a `max_size` square, keeping the aspect ratio. Images that already
/// fit are not enlarged.
///
/// The frame of a video is a keyframe a tenth of the way in, at most five
/// seconds in, or the first frame if it cannot be sought in.
///
/// # Errors
///
/// Returns an error if [`decode`] fails, or if no frame of the video can be
/// taken.
pub fn thumbnail(path: &Path, max_size: u32) -> Result<DecodedImage> {
    let image = if is_supported_video(path) {
        thumbnail_frame(path)?
    } else {
        decode(path)?
    };
    let (width, height) = fit_within(image.width, image.height, max_size);
    if (width, height) == (image.width, image.height) {
        return Ok(image);
    }
    downscale(&image.pixels, (image.width, image.height), (width, height))
}

/// The size of a `width` x `height` image shrunk to fit in a `max_size`
/// square, at least 1 x 1.
pub(crate) fn fit_within(width: u32, height: u32, max_size: u32) -> (u32, u32) {
    let longest = width.max(height);
    if longest <= max_size {
        return (width, height);
    }
    let scale = |side: u32| {
        let scaled =
            (u64::from(side) * u64::from(max_size) + u64::from(longest) / 2) / u64::from(longest);
        // Not larger than `max_size`, so it fits in u32.
        u32::try_from(scaled).unwrap_or(max_size).max(1)
    };
    (scale(width), scale(height))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    const RED: [u8; 4] = [0, 0, 255, 255];

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name)
    }

    #[test]
    fn fit_within_keeps_aspect_ratio() {
        assert_eq!(fit_within(4000, 2000, 256), (256, 128));
        assert_eq!(fit_within(1080, 1920, 256), (144, 256));
    }

    #[test]
    fn fit_within_does_not_enlarge() {
        assert_eq!(fit_within(100, 50, 256), (100, 50));
        assert_eq!(fit_within(256, 256, 256), (256, 256));
    }

    #[test]
    fn fit_within_keeps_thin_images_visible() {
        assert_eq!(fit_within(10_000, 1, 256), (256, 1));
    }

    #[test]
    fn thumbnail_shrinks_large_images() {
        let image = thumbnail(&fixture("red-3x2.png"), 2).unwrap();
        assert_eq!((image.width(), image.height()), (2, 1));
        assert_eq!(image.into_pixels(), RED.repeat(2));
    }

    #[test]
    fn thumbnail_keeps_small_images() {
        let image = thumbnail(&fixture("red-3x2.jxl"), 256).unwrap();
        assert_eq!((image.width(), image.height()), (3, 2));
        assert_eq!(image.into_pixels(), RED.repeat(6));
    }

    #[test]
    fn thumbnail_decodes_icns() {
        let image = thumbnail(&fixture("rle-128x128.icns"), 32).unwrap();
        assert_eq!((image.width(), image.height()), (32, 32));
        assert_eq!(image.pixels().as_chunks::<4>().0[0], [0, 0, 255, 128]);
    }

    #[cfg(feature = "heif")]
    #[test]
    fn thumbnail_decodes_heif() {
        let image = thumbnail(&fixture("orientation-6.heic"), 8).unwrap();
        assert_eq!((image.width(), image.height()), (4, 8));
    }

    #[test]
    fn thumbnail_is_converted_to_srgb() {
        // The red of sRGB in Display P3, with a Display P3 profile.
        let image = thumbnail(&fixture("p3-red-8x8.png"), 4).unwrap();
        for pixel in image.pixels().as_chunks::<4>().0 {
            assert!(
                pixel.iter().zip(RED).all(|(&a, e)| a.abs_diff(e) <= 3),
                "{pixel:?}"
            );
        }
    }

    #[test]
    fn thumbnail_of_corrupt_image_fails() {
        assert!(thumbnail(&fixture("truncated.png"), 256).is_err());
    }

    #[cfg(not(feature = "video"))]
    #[test]
    fn thumbnail_of_video_fails_without_its_feature() {
        assert!(thumbnail(&fixture("rgb-16x8.webm"), 256).is_err());
    }
}

#[cfg(all(test, feature = "video"))]
mod video_tests {
    use std::{
        path::PathBuf,
        time::{Duration, Instant},
    };

    use super::*;

    const RED: [u8; 4] = [0, 0, 255, 255];
    const BLUE: [u8; 4] = [255, 0, 0, 255];

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name)
    }

    fn pixel(image: &DecodedImage, x: u32, y: u32) -> [u8; 4] {
        image.pixels().as_chunks::<4>().0[(y * image.width() + x) as usize]
    }

    /// For lossy formats.
    #[track_caller]
    fn assert_close(actual: [u8; 4], expected: [u8; 4]) {
        let close = actual
            .iter()
            .zip(expected)
            .all(|(&a, e)| a.abs_diff(e) <= 24);
        assert!(close, "{actual:?} is not close to {expected:?}");
    }

    #[test]
    fn thumbnail_of_video_keeps_small_frames() {
        // Its only keyframe is the first, which is red.
        let image = thumbnail(&fixture("rgb-16x8.webm"), 256).unwrap();
        assert_eq!((image.width(), image.height()), (16, 8));
        assert_eq!(image.pixels().len(), 16 * 8 * 4);
        assert_close(pixel(&image, 8, 4), RED);
    }

    #[test]
    fn thumbnail_of_video_shrinks_large_frames() {
        let image = thumbnail(&fixture("rgb-16x8.webm"), 8).unwrap();
        assert_eq!((image.width(), image.height()), (8, 4));
        for &pixel in image.pixels().as_chunks::<4>().0 {
            assert_close(pixel, RED);
        }
    }

    #[test]
    fn thumbnail_of_video_is_a_tenth_of_the_way_in() {
        // Red only for its first 0.2 of 4 seconds, with keyframes every 0.2.
        let image = thumbnail(&fixture("keyframes-16x8.webm"), 256).unwrap();
        assert_close(pixel(&image, 8, 4), BLUE);
    }

    #[test]
    fn thumbnail_of_video_is_upright() {
        // Stored as 16 x 8 with red on the left and blue on the right, to be
        // shown turned 90° clockwise, with red on top.
        let image = thumbnail(&fixture("rotate-90-16x8.mp4"), 256).unwrap();
        assert_eq!((image.width(), image.height()), (8, 16));
        assert_close(pixel(&image, 4, 3), RED);
        assert_close(pixel(&image, 4, 12), BLUE);
    }

    #[test]
    fn thumbnail_of_corrupt_video_fails_at_once() {
        for name in ["truncated.webm", "audio-only.webm", "missing.webm"] {
            let started = Instant::now();
            assert!(thumbnail(&fixture(name), 256).is_err(), "{name}");
            // Well within the time a stalled video is given.
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "{name}: {:?}",
                started.elapsed()
            );
        }
    }
}
