mod animation;
mod color;
mod encode;
#[cfg(feature = "heif")]
mod heif;
mod icns;
mod jxl;
mod thumbnail;

use std::{
    io::{BufRead, Seek},
    path::Path,
};

use eyre::{Result, WrapErr};
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, RgbaImage};

use self::color::{convert_to_srgb, describes_srgb};
pub use self::{
    animation::{AnimationInfo, DecodedFrame, FrameSource, LoopCount, open_animation},
    thumbnail::thumbnail,
};
pub(crate) use self::{encode::encode_png, thumbnail::fit_within};

/// The most memory the pixels of a decoded image may take: 4 GiB, a
/// 32768 x 32768 image in BGRA. The default of `image`, 512 MiB, stops at about
/// 11500 x 11500.
const MAX_DECODED_BYTES: u64 = 4 << 30;

/// The limits for decoding an image.
pub(crate) fn limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_alloc = Some(MAX_DECODED_BYTES);
    limits
}

/// A decoded image with 8-bit BGRA pixels, the layout gpui's `RenderImage`
/// expects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedImage {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

impl DecodedImage {
    /// `pixels` must hold `width` x `height` BGRA pixels.
    pub(crate) fn new(width: u32, height: u32, pixels: Vec<u8>) -> Self {
        debug_assert_eq!(pixels.len(), width as usize * height as usize * 4);
        Self {
            width,
            height,
            pixels,
        }
    }

    #[must_use]
    pub fn width(&self) -> u32 {
        self.width
    }

    #[must_use]
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Row-major BGRA pixels, 4 bytes each.
    #[must_use]
    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    #[must_use]
    pub fn into_pixels(self) -> Vec<u8> {
        self.pixels
    }
}

/// Decodes the image at `path`, detecting the format from the file contents
/// rather than the extension.
///
/// The orientation is applied, images with more than 8 bits per channel are
/// converted to 8 bits, and only the first frame of an animation is decoded.
/// Images are converted to sRGB from the color space of their ICC profile,
/// or of the color encoding of JPEG XL.
///
/// # Errors
///
/// Returns an error if the file cannot be read, its format is not supported,
/// or its data is corrupt.
pub fn decode(path: &Path) -> Result<DecodedImage> {
    decode_inner(path).wrap_err_with(|| format!("failed to decode {}", path.display()))
}

fn decode_inner(path: &Path) -> Result<DecodedImage> {
    if jxl::is_jxl(path)? {
        return jxl::decode(path);
    }
    if icns::is_icns(path)? {
        return icns::decode(path);
    }
    #[cfg(feature = "heif")]
    if heif::is_heif(path)? {
        return heif::decode(path);
    }
    decode_with_image(ImageReader::open(path)?.with_guessed_format()?, path)
}

/// Decodes an image through `image`, applying its orientation and converting
/// it to sRGB from its ICC profile.
pub(super) fn decode_with_image<R: BufRead + Seek>(
    mut reader: ImageReader<R>,
    path: &Path,
) -> Result<DecodedImage> {
    reader.limits(limits());
    let mut decoder = reader.into_decoder()?;
    // `ImageReader::decode` checks this, but `into_decoder` does not.
    limits().reserve(decoder.total_bytes())?;
    let orientation = decoder.orientation()?;
    let icc = decoder.icc_profile().unwrap_or_else(|error| {
        tracing::warn!(
            "{}: failed to read the ICC profile: {error}",
            path.display()
        );
        None
    });
    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    Ok(rgba_to_image(image.into_rgba8(), icc.as_deref(), path))
}

/// Converts RGBA pixels to BGRA in sRGB, from the color space of the `icc`
/// profile if there is one.
fn rgba_to_image(mut buffer: RgbaImage, icc: Option<&[u8]>, path: &Path) -> DecodedImage {
    if let Some(icc) = icc
        && let Err(error) = convert_to_srgb(&mut buffer, icc)
    {
        tracing::warn!(
            "{}: colors are not converted to sRGB: {error:#}",
            path.display()
        );
    }
    for pixel in buffer.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    DecodedImage {
        width: buffer.width(),
        height: buffer.height(),
        pixels: buffer.into_raw(),
    }
}

/// Returns whether the extension of `path` (case-insensitive) belongs to a
/// format that [`decode`] can read. AVIF is one only with the `avif`
/// feature, and HEIF (`.heif`, `.heic`, `.hif`) only with the `heif` feature.
#[must_use]
pub fn is_supported_image(path: &Path) -> bool {
    path.extension().is_some_and(|extension| {
        extension.eq_ignore_ascii_case("jxl")
            || extension.eq_ignore_ascii_case("icns")
            // `ImageFormat::reading_enabled` tells whether the AVIF encoder
            // of `image` is built, not the decoder.
            || (cfg!(feature = "avif") && extension.eq_ignore_ascii_case("avif"))
            || (cfg!(feature = "heif")
                && (extension.eq_ignore_ascii_case("heif")
                    || extension.eq_ignore_ascii_case("heic")
                    || extension.eq_ignore_ascii_case("hif")))
            || ImageFormat::from_extension(extension).is_some_and(|format| format.reading_enabled())
    })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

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
    fn assert_close(actual: [u8; 4], expected: [u8; 4]) {
        let close = actual
            .iter()
            .zip(expected)
            .all(|(&a, e)| a.abs_diff(e) <= 8);
        assert!(close, "{actual:?} is not close to {expected:?}");
    }

    #[test]
    fn decode_png_as_bgra() {
        let image = decode(&fixture("red-3x2.png")).unwrap();
        assert_eq!((image.width(), image.height()), (3, 2));
        assert_eq!(image.into_pixels(), RED.repeat(6));
    }

    #[test]
    fn decode_lossless_webp_as_bgra() {
        let image = decode(&fixture("red-3x2.webp")).unwrap();
        assert_eq!((image.width(), image.height()), (3, 2));
        assert_eq!(image.into_pixels(), RED.repeat(6));
    }

    #[test]
    fn decode_jpeg_as_bgra() {
        let image = decode(&fixture("red-3x2.jpg")).unwrap();
        assert_eq!((image.width(), image.height()), (3, 2));
        for &pixel in image.pixels().as_chunks::<4>().0 {
            assert_close(pixel, RED);
        }
    }

    #[test]
    fn decode_detects_format_from_contents() {
        let image = decode(&fixture("png-named.jpg")).unwrap();
        assert_eq!(image.into_pixels(), RED.repeat(6));
    }

    #[test]
    fn decode_applies_exif_orientation() {
        // Stored as 16x8 with red on the left and blue on the right; rotating
        // it 90° clockwise puts red on top.
        let image = decode(&fixture("orientation-6.jpg")).unwrap();
        assert_eq!((image.width(), image.height()), (8, 16));
        assert_close(pixel(&image, 4, 3), RED);
        assert_close(pixel(&image, 4, 12), BLUE);
    }

    #[test]
    fn decode_jxl_as_bgra() {
        let image = decode(&fixture("red-3x2.jxl")).unwrap();
        assert_eq!((image.width(), image.height()), (3, 2));
        assert_eq!(image.into_pixels(), RED.repeat(6));
    }

    #[test]
    fn decode_jxl_with_alpha() {
        let image = decode(&fixture("rgba-2x2.jxl")).unwrap();
        assert_eq!((image.width(), image.height()), (2, 2));
        assert_eq!(pixel(&image, 0, 1), RED);
        assert_eq!(pixel(&image, 1, 1), [255, 0, 0, 128]);
    }

    #[test]
    fn decode_grayscale_jxl() {
        let image = decode(&fixture("gray-2x2.jxl")).unwrap();
        assert_eq!(pixel(&image, 0, 0), [0, 0, 0, 255]);
        assert_eq!(pixel(&image, 1, 0), [255, 255, 255, 255]);
    }

    #[test]
    fn decode_detects_jxl_from_contents() {
        let image = decode(&fixture("jxl-named.png")).unwrap();
        assert_eq!(image.into_pixels(), RED.repeat(6));
    }

    #[test]
    fn decode_converts_icc_profiles_to_srgb() {
        // Each holds the red of sRGB in Display P3, with a Display P3 profile.
        for name in ["p3-red-8x8.png", "p3-red-8x8.jpg", "p3-red-8x8.jxl"] {
            let image = decode(&fixture(name)).unwrap();
            for &pixel in image.pixels().as_chunks::<4>().0 {
                assert_close(pixel, RED);
            }
        }
    }

    #[test]
    fn decode_fails_on_truncated_jxl() {
        assert!(decode(&fixture("truncated.jxl")).is_err());
    }

    #[test]
    fn decode_icns_png_with_alpha() {
        let image = decode(&fixture("rgba-16x16.icns")).unwrap();
        assert_eq!((image.width(), image.height()), (16, 16));
        assert_eq!(pixel(&image, 0, 0), RED);
        assert_eq!(pixel(&image, 7, 15), RED);
        assert_eq!(pixel(&image, 8, 0), [255, 0, 0, 128]);
        assert_eq!(pixel(&image, 15, 15), [255, 0, 0, 128]);
    }

    #[test]
    fn decode_icns_rle_with_mask() {
        let small = decode(&fixture("rle-16x16.icns")).unwrap();
        assert_eq!((small.width(), small.height()), (16, 16));
        assert_eq!(pixel(&small, 0, 0), [30, 20, 10, 255]);
        assert_eq!(pixel(&small, 1, 0), [60, 50, 40, 128]);
        assert_eq!(pixel(&small, 2, 0), [90, 80, 70, 0]);
        assert_eq!(pixel(&small, 15, 15), [0, 0, 255, 200]);

        let large = decode(&fixture("rle-128x128.icns")).unwrap();
        assert_eq!((large.width(), large.height()), (128, 128));
        assert_eq!(pixel(&large, 0, 0), [0, 0, 255, 128]);
        assert_eq!(pixel(&large, 127, 127), [0, 0, 255, 128]);
    }

    #[test]
    fn decode_icns_selects_largest_entry() {
        let image = decode(&fixture("multi-size.icns")).unwrap();
        assert_eq!((image.width(), image.height()), (32, 32));
        assert_eq!(pixel(&image, 0, 0), BLUE);
    }

    #[test]
    fn decode_detects_icns_from_contents() {
        let image = decode(&fixture("icns-named.png")).unwrap();
        assert_eq!((image.width(), image.height()), (16, 16));
        assert_eq!(pixel(&image, 0, 0), RED);
        assert_eq!(pixel(&image, 15, 15), [255, 0, 0, 128]);
    }

    #[test]
    fn decode_fails_on_truncated_icns() {
        assert!(decode(&fixture("truncated.icns")).is_err());
    }

    #[test]
    fn decode_fails_on_corrupt_file() {
        assert!(decode(&fixture("truncated.png")).is_err());
    }

    #[test]
    fn decode_fails_on_unsupported_format() {
        assert!(decode(&fixture("README.md")).is_err());
    }

    #[test]
    fn decode_fails_on_missing_file() {
        assert!(decode(&fixture("missing.png")).is_err());
    }

    #[test]
    fn supported_extensions() {
        for name in [
            "a.png", "a.jpg", "a.JPG", "a.Jpeg", "a.webp", "a.gif", "a.jxl", "a.JXL", "a.icns",
            "a.ICNS", "a.apng", "a.APNG",
        ] {
            assert!(is_supported_image(Path::new(name)), "{name}");
        }
    }

    #[test]
    fn unsupported_extensions() {
        // DDS is known to `image` but cannot be read with the enabled
        // features.
        for name in ["a.txt", "a.dds", "png", "a"] {
            assert!(!is_supported_image(Path::new(name)), "{name}");
        }
    }

    #[test]
    fn avif_is_supported_only_with_its_feature() {
        for name in ["a.avif", "a.AVIF"] {
            assert_eq!(is_supported_image(Path::new(name)), cfg!(feature = "avif"));
        }
    }

    #[cfg(not(feature = "avif"))]
    #[test]
    fn decode_avif_fails_without_its_feature() {
        assert!(decode(&fixture("red-3x2.avif")).is_err());
    }

    #[cfg(feature = "avif")]
    #[test]
    fn decode_avif_as_bgra() {
        let image = decode(&fixture("red-3x2.avif")).unwrap();
        assert_eq!((image.width(), image.height()), (3, 2));
        for &pixel in image.pixels().as_chunks::<4>().0 {
            assert_close(pixel, RED);
        }
    }

    #[test]
    fn heif_is_supported_only_with_its_feature() {
        for name in ["a.heif", "a.HEIF", "a.heic", "a.HEIC", "a.hif", "a.HIF"] {
            assert_eq!(is_supported_image(Path::new(name)), cfg!(feature = "heif"));
        }
    }

    #[cfg(not(feature = "heif"))]
    #[test]
    fn decode_heif_fails_without_its_feature() {
        assert!(decode(&fixture("red-16x16.heic")).is_err());
    }

    #[cfg(feature = "heif")]
    #[test]
    fn decode_heif_as_bgra() {
        let image = decode(&fixture("red-16x16.heic")).unwrap();
        assert_eq!((image.width(), image.height()), (16, 16));
        for &pixel in image.pixels().as_chunks::<4>().0 {
            assert_close(pixel, RED);
        }
    }

    #[cfg(feature = "heif")]
    #[test]
    fn decode_heif_with_alpha() {
        let image = decode(&fixture("rgba-16x16.heic")).unwrap();
        assert_eq!((image.width(), image.height()), (16, 16));
        assert_close(pixel(&image, 2, 8), RED);
        assert_close(pixel(&image, 13, 8), [255, 0, 0, 128]);
    }

    #[cfg(feature = "heif")]
    #[test]
    fn decode_heif_applies_orientation() {
        let image = decode(&fixture("orientation-6.heic")).unwrap();
        assert_eq!((image.width(), image.height()), (8, 16));
        assert_close(pixel(&image, 4, 3), RED);
        assert_close(pixel(&image, 4, 12), BLUE);
    }

    #[cfg(feature = "heif")]
    #[test]
    fn decode_heif_converts_icc_and_nclx_to_srgb() {
        for name in ["p3-red-16x16.heic", "p3-nclx-16x16.heic"] {
            let image = decode(&fixture(name)).unwrap();
            assert_eq!((image.width(), image.height()), (16, 16));
            for &pixel in image.pixels().as_chunks::<4>().0 {
                assert_close(pixel, RED);
            }
        }
    }

    #[cfg(feature = "heif")]
    #[test]
    fn decode_detects_heif_from_contents() {
        let image = decode(&fixture("heic-named.png")).unwrap();
        assert_eq!((image.width(), image.height()), (16, 16));
        for &pixel in image.pixels().as_chunks::<4>().0 {
            assert_close(pixel, RED);
        }
    }

    #[cfg(feature = "heif")]
    #[test]
    fn decode_fails_on_truncated_heif() {
        assert!(decode(&fixture("truncated.heic")).is_err());
    }
}
