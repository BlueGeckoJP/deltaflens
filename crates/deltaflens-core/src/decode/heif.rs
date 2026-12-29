//! HEIF/HEIC decoding with `libheif-rs`, which `image` does not support.

use std::{fs::File, io::Read, path::Path};

use eyre::{Result, ensure, eyre};
use image::RgbaImage;
use libheif_rs::{
    ColorPrimaries, ColorProfileNCLX, ColorSpace, HeifContext, LibHeif, MatrixCoefficients,
    RgbChroma, TransferCharacteristics,
};

use super::{DecodedImage, color::convert_cicp_to_srgb, limits, rgba_to_image};

/// Enough bytes to inspect an ISOBMFF `ftyp` box and its compatible brands.
const SIGNATURE_LEN: usize = 512;

const HEIF_BRANDS: &[[u8; 4]] = &[
    *b"heic", *b"heix", *b"hevc", *b"hevx", *b"heim", *b"heis", *b"hevm", *b"hevs", *b"mif1",
    *b"msf1", *b"mif2",
];

const AVIF_BRANDS: &[[u8; 4]] = &[*b"avif", *b"avis"];

/// Returns whether the file starts with an ISOBMFF `ftyp` box declaring a HEIF
/// brand (and not an AVIF brand, which is handled separately).
pub(super) fn is_heif(path: &Path) -> Result<bool> {
    let mut header = Vec::with_capacity(SIGNATURE_LEN);
    File::open(path)?
        .take(SIGNATURE_LEN as u64)
        .read_to_end(&mut header)?;
    Ok(has_heif_signature(&header))
}

fn has_heif_signature(header: &[u8]) -> bool {
    if header.len() < 16 || &header[4..8] != b"ftyp" {
        return false;
    }
    let raw_size = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
    let box_limit = match raw_size {
        0 => header.len(),
        1 => {
            if header.len() < 24 {
                return false;
            }
            let extended = u64::from_be_bytes([
                header[8], header[9], header[10], header[11], header[12], header[13], header[14],
                header[15],
            ]);
            if extended < 24 {
                return false;
            }
            usize::try_from(extended).unwrap_or(header.len())
        }
        size if size < 16 => return false,
        size => usize::try_from(size).unwrap_or(header.len()),
    };
    let (major_offset, compat_offset) = if raw_size == 1 { (16, 24) } else { (8, 16) };
    let limit = header.len().min(box_limit);
    if limit < major_offset + 4 {
        return false;
    }

    let major = &header[major_offset..major_offset + 4];
    let mut is_heif = HEIF_BRANDS.iter().any(|b| b.as_slice() == major);
    if AVIF_BRANDS.iter().any(|b| b.as_slice() == major) {
        return false;
    }

    if compat_offset <= limit {
        for brand in header[compat_offset..limit].as_chunks::<4>().0 {
            if AVIF_BRANDS.contains(brand) {
                return false;
            }
            if HEIF_BRANDS.contains(brand) {
                is_heif = true;
            }
        }
    }
    is_heif
}

/// Decodes the primary image in the HEIF file at `path` as 8-bit BGRA in sRGB,
/// with container transformations applied.
pub(super) fn decode(path: &Path) -> Result<DecodedImage> {
    let bytes = std::fs::read(path)?;
    let context = HeifContext::read_from_bytes(&bytes)?;
    let handle = context.primary_image_handle()?;

    let (width, height) = (handle.width(), handle.height());
    ensure!(width > 0 && height > 0, "HEIF image has zero dimensions");
    limits().reserve(u64::from(width) * u64::from(height) * 4)?;

    let libheif = LibHeif::new();
    let image = libheif.decode(&handle, ColorSpace::Rgb(RgbChroma::Rgba), None)?;
    let plane = image
        .planes()
        .interleaved
        .ok_or_else(|| eyre!("HEIF decoder returned no interleaved RGBA plane"))?;
    ensure!(
        plane.width > 0 && plane.height > 0,
        "HEIF plane has zero dimensions"
    );
    limits().reserve(u64::from(plane.width) * u64::from(plane.height) * 4)?;

    let row_bytes = usize::try_from(plane.width)?
        .checked_mul(4)
        .ok_or_else(|| eyre!("HEIF row size overflow"))?;
    let plane_height = usize::try_from(plane.height)?;
    ensure!(plane.stride >= row_bytes, "invalid HEIF plane stride");
    let total_bytes = row_bytes
        .checked_mul(plane_height)
        .ok_or_else(|| eyre!("HEIF image size overflow"))?;
    let mut rgba = Vec::with_capacity(total_bytes);
    for row in 0..plane_height {
        let start = row * plane.stride;
        let end = start + row_bytes;
        let slice = plane
            .data
            .get(start..end)
            .ok_or_else(|| eyre!("truncated HEIF plane"))?;
        rgba.extend_from_slice(slice);
    }

    if handle.is_premultiplied_alpha() {
        unpremultiply_alpha(&mut rgba);
    }

    let icc = handle
        .color_profile_raw()
        .or_else(|| image.color_profile_raw());
    if let Some(raw) = icc {
        let buffer = RgbaImage::from_raw(plane.width, plane.height, rgba)
            .ok_or_else(|| eyre!("invalid HEIF RGBA buffer size"))?;
        return Ok(rgba_to_image(buffer, Some(&raw.data), path));
    }

    let nclx = handle
        .color_profile_nclx()
        .or_else(|| image.color_profile_nclx());
    if let Some(nclx) = nclx
        && let Err(error) = apply_nclx(&mut rgba, &nclx)
    {
        tracing::warn!(
            "{}: colors are not converted to sRGB: {error:#}",
            path.display()
        );
    }

    for pixel in rgba.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    Ok(DecodedImage::new(plane.width, plane.height, rgba))
}

fn unpremultiply_alpha(rgba: &mut [u8]) {
    for pixel in rgba.as_chunks_mut::<4>().0 {
        let alpha = u16::from(pixel[3]);
        if alpha > 0 && alpha < 255 {
            for channel in &mut pixel[..3] {
                let value = (u16::from(*channel) * 255 + alpha / 2) / alpha;
                *channel = u8::try_from(value.min(255)).unwrap_or(255);
            }
        }
    }
}

fn apply_nclx(rgba: &mut [u8], nclx: &ColorProfileNCLX) -> Result<()> {
    let primaries = primaries_code(nclx.color_primaries());
    let transfer = transfer_code(nclx.transfer_characteristics());
    let matrix = matrix_code(nclx.matrix_coefficients());
    let full_range = nclx.full_range_flag() != 0;
    convert_cicp_to_srgb(rgba, primaries, transfer, matrix, full_range)
}

fn primaries_code(primaries: ColorPrimaries) -> u8 {
    match primaries {
        ColorPrimaries::ITU_R_BT_709_5 => 1,
        ColorPrimaries::ITU_R_BT_470_6_System_M => 4,
        ColorPrimaries::ITU_R_BT_470_6_System_B_G => 5,
        ColorPrimaries::ITU_R_BT_601_6 => 6,
        ColorPrimaries::SMPTE_240M => 7,
        ColorPrimaries::GenericFilm => 8,
        ColorPrimaries::ITU_R_BT_2020_2_and_2100_0 => 9,
        ColorPrimaries::SMPTE_ST_428_1 => 10,
        ColorPrimaries::SMPTE_RP_431_2 => 11,
        ColorPrimaries::SMPTE_EG_432_1 => 12,
        ColorPrimaries::EBU_Tech_3213_E => 22,
        ColorPrimaries::Unspecified | ColorPrimaries::Unknown => 2,
    }
}

fn transfer_code(transfer: TransferCharacteristics) -> u8 {
    match transfer {
        TransferCharacteristics::ITU_R_BT_709_5 => 1,
        TransferCharacteristics::ITU_R_BT_470_6_System_M => 4,
        TransferCharacteristics::ITU_R_BT_470_6_System_B_G => 5,
        TransferCharacteristics::ITU_R_BT_601_6 => 6,
        TransferCharacteristics::SMPTE_240M => 7,
        TransferCharacteristics::Linear => 8,
        TransferCharacteristics::Logarithmic100 => 9,
        TransferCharacteristics::Logarithmic100Sqrt10 => 10,
        TransferCharacteristics::IEC_61966_2_4 => 11,
        TransferCharacteristics::ITU_R_BT_1361 => 12,
        TransferCharacteristics::IEC_61966_2_1 => 13,
        TransferCharacteristics::ITU_R_BT_2020_2_10bit => 14,
        TransferCharacteristics::ITU_R_BT_2020_2_12bit => 15,
        TransferCharacteristics::ITU_R_BT_2100_0_PQ => 16,
        TransferCharacteristics::SMPTE_ST_428_1 => 17,
        TransferCharacteristics::ITU_R_BT_2100_0_HLG => 18,
        TransferCharacteristics::Unspecified | TransferCharacteristics::Unknown => 2,
    }
}

fn matrix_code(matrix: MatrixCoefficients) -> u8 {
    match matrix {
        MatrixCoefficients::RGB_GBR => 0,
        MatrixCoefficients::ITU_R_BT_709_5 => 1,
        MatrixCoefficients::US_FCC_T47 => 4,
        MatrixCoefficients::ITU_R_BT_470_6_System_B_G => 5,
        MatrixCoefficients::ITU_R_BT_601_6 => 6,
        MatrixCoefficients::SMPTE_240M => 7,
        MatrixCoefficients::YCgCo => 8,
        MatrixCoefficients::ITU_R_BT_2020_2_NonConstantLuminance => 9,
        MatrixCoefficients::ITU_R_BT_2020_2_ConstantLuminance => 10,
        MatrixCoefficients::SMPTE_ST_2085 => 11,
        MatrixCoefficients::ChromaticityDerivedNonConstantLuminance => 12,
        MatrixCoefficients::ChromaticityDerivedConstantLuminance => 13,
        MatrixCoefficients::ICtCp => 14,
        MatrixCoefficients::Unspecified | MatrixCoefficients::Unknown => 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ftyp(major: [u8; 4], compatible: &[[u8; 4]]) -> Vec<u8> {
        let size = 16 + compatible.len() * 4;
        let mut out = Vec::with_capacity(size);
        out.extend_from_slice(&u32::try_from(size).unwrap().to_be_bytes());
        out.extend_from_slice(b"ftyp");
        out.extend_from_slice(&major);
        out.extend_from_slice(&0u32.to_be_bytes());
        for brand in compatible {
            out.extend_from_slice(brand);
        }
        out
    }

    #[test]
    fn detects_heif_brands_and_excludes_avif_and_video() {
        for header in [
            ftyp(*b"heic", &[]),
            ftyp(*b"heix", &[]),
            ftyp(*b"mif1", &[*b"heic"]),
            ftyp(*b"mif1", &[]),
            ftyp(*b"msf1", &[*b"hevc"]),
        ] {
            assert!(has_heif_signature(&header), "{header:?}");
        }

        for header in [
            ftyp(*b"avif", &[]),
            ftyp(*b"avif", &[*b"mif1"]),
            ftyp(*b"mif1", &[*b"avif"]),
            ftyp(*b"avis", &[*b"mif1"]),
            ftyp(*b"mp42", &[*b"isom"]),
            ftyp(*b"qt  ", &[]),
            b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR".to_vec(),
            b"\x00\x00\x00\x10ftyp".to_vec(),
            Vec::new(),
        ] {
            assert!(!has_heif_signature(&header), "{header:?}");
        }
    }
}
