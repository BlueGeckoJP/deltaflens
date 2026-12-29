//! Apple Icon Image (`.icns`) decoding, which `image` does not support.

use std::{
    fs::File,
    io::{Cursor, Read, Seek, SeekFrom},
    path::Path,
};

use eyre::{Result, bail, ensure};
use image::{ImageFormat, ImageReader};

use super::{DecodedImage, MAX_DECODED_BYTES, decode_with_image};

const SIGNATURE: [u8; 4] = *b"icns";
const HEADER_LEN: u64 = 8;
const PNG_SIGNATURE: [u8; 8] = *b"\x89PNG\r\n\x1a\n";
const JP2_CONTAINER_SIGNATURE: [u8; 12] = [
    0x00, 0x00, 0x00, 0x0c, b'j', b'P', b' ', b' ', 0x0d, 0x0a, 0x87, 0x0a,
];
const JP2_CODESTREAM_SIGNATURE: [u8; 4] = [0xff, 0x4f, 0xff, 0x51];
const ARGB_SIGNATURE: [u8; 4] = *b"ARGB";
/// Enough bytes to inspect PNG's 8-byte signature, chunk length, `IHDR`, width
/// and height.
const PEEK_LEN: usize = 24;

#[derive(Debug, Clone, Copy)]
struct Entry {
    ostype: [u8; 4],
    payload_offset: u64,
    payload_len: u64,
}

#[derive(Debug, Clone, Copy)]
struct Candidate {
    entry: Entry,
    area: u64,
    priority: u8,
    kind: CandidateKind,
}

#[derive(Debug, Clone, Copy)]
enum CandidateKind {
    Png,
    Argb {
        side: u16,
    },
    Rgb {
        side: u16,
        skip_it32_header: bool,
        mask: Option<Entry>,
    },
}

#[derive(Default)]
struct Masks {
    s16: Option<Entry>,
    s32: Option<Entry>,
    s48: Option<Entry>,
    s128: Option<Entry>,
}

impl Masks {
    fn record(&mut self, entry: Entry) -> bool {
        match &entry.ostype {
            b"s8mk" => self.s16 = Some(entry),
            b"l8mk" => self.s32 = Some(entry),
            b"h8mk" => self.s48 = Some(entry),
            b"t8mk" => self.s128 = Some(entry),
            _ => return false,
        }
        true
    }

    fn for_side(&self, side: u16) -> Option<Entry> {
        match side {
            16 => self.s16,
            32 => self.s32,
            48 => self.s48,
            128 => self.s128,
            _ => None,
        }
    }
}

/// Returns whether the file starts with an ICNS signature.
pub(super) fn is_icns(path: &Path) -> Result<bool> {
    let mut header = Vec::with_capacity(SIGNATURE.len());
    File::open(path)?
        .take(SIGNATURE.len() as u64)
        .read_to_end(&mut header)?;
    Ok(header == SIGNATURE)
}

/// Decodes the largest supported icon image in the ICNS file at `path`.
pub(super) fn decode(path: &Path) -> Result<DecodedImage> {
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    decode_reader(&mut file, file_len, path)
}

fn decode_reader(
    reader: &mut (impl Read + Seek),
    file_len: u64,
    path: &Path,
) -> Result<DecodedImage> {
    let entries = scan_entries(reader, file_len)?;
    let (mut candidates, saw_jp2) = collect_candidates(reader, &entries)?;
    candidates.sort_by(|a, b| {
        b.area
            .cmp(&a.area)
            .then_with(|| b.priority.cmp(&a.priority))
    });

    let mut last_error = None;
    for candidate in candidates {
        match decode_candidate(reader, candidate, path) {
            Ok(image) => return Ok(image),
            Err(error) => last_error = Some(error),
        }
    }
    if let Some(error) = last_error {
        return Err(error);
    }
    if saw_jp2 {
        bail!("ICNS contains only unsupported JPEG 2000 images");
    }
    bail!("ICNS contains no supported icon images")
}

fn scan_entries(reader: &mut (impl Read + Seek), file_len: u64) -> Result<Vec<Entry>> {
    ensure!(file_len >= HEADER_LEN, "truncated ICNS header");
    let mut header = [0u8; 8];
    reader.read_exact(&mut header)?;
    ensure!(header[0..4] == SIGNATURE, "not an ICNS file");
    let declared_size = u64::from(u32::from_be_bytes([
        header[4], header[5], header[6], header[7],
    ]));
    ensure!(
        declared_size >= HEADER_LEN && declared_size <= file_len,
        "invalid ICNS file size ({declared_size} bytes, file is {file_len} bytes)"
    );

    let mut entries = Vec::new();
    let mut offset = HEADER_LEN;
    while offset < declared_size {
        ensure!(
            declared_size - offset >= HEADER_LEN,
            "truncated ICNS entry header"
        );
        let mut entry_header = [0u8; 8];
        reader.read_exact(&mut entry_header)?;
        let ostype = [
            entry_header[0],
            entry_header[1],
            entry_header[2],
            entry_header[3],
        ];
        let entry_len = u64::from(u32::from_be_bytes([
            entry_header[4],
            entry_header[5],
            entry_header[6],
            entry_header[7],
        ]));
        ensure!(
            entry_len >= HEADER_LEN && entry_len <= declared_size - offset,
            "invalid ICNS entry size ({entry_len} bytes)"
        );
        entries.push(Entry {
            ostype,
            payload_offset: offset + HEADER_LEN,
            payload_len: entry_len - HEADER_LEN,
        });
        offset += entry_len;
        reader.seek(SeekFrom::Start(offset))?;
    }
    Ok(entries)
}

fn collect_candidates(
    reader: &mut (impl Read + Seek),
    entries: &[Entry],
) -> Result<(Vec<Candidate>, bool)> {
    let mut masks = Masks::default();
    for &entry in entries {
        masks.record(entry);
    }

    let mut candidates = Vec::new();
    let mut saw_jp2 = false;
    let mut peek = Vec::with_capacity(PEEK_LEN);
    for &entry in entries {
        peek.clear();
        let peek_len = entry.payload_len.min(PEEK_LEN as u64);
        reader.seek(SeekFrom::Start(entry.payload_offset))?;
        reader.take(peek_len).read_to_end(&mut peek)?;

        if peek.starts_with(&PNG_SIGNATURE) {
            let area = png_area(&peek, entry.ostype);
            candidates.push(Candidate {
                entry,
                area,
                priority: 3,
                kind: CandidateKind::Png,
            });
        } else if peek.starts_with(&JP2_CONTAINER_SIGNATURE)
            || peek.starts_with(&JP2_CODESTREAM_SIGNATURE)
        {
            saw_jp2 = true;
        } else if let Some(side) = argb_side(entry.ostype)
            && peek.starts_with(&ARGB_SIGNATURE)
        {
            let side_u64 = u64::from(side);
            candidates.push(Candidate {
                entry,
                area: side_u64 * side_u64,
                priority: 2,
                kind: CandidateKind::Argb { side },
            });
        } else if let Some(side) = rgb_side(entry.ostype) {
            let mask = masks.for_side(side);
            let side_u64 = u64::from(side);
            candidates.push(Candidate {
                entry,
                area: side_u64 * side_u64,
                priority: u8::from(mask.is_some()),
                kind: CandidateKind::Rgb {
                    side,
                    skip_it32_header: entry.ostype == *b"it32",
                    mask,
                },
            });
        }
    }
    Ok((candidates, saw_jp2))
}

fn png_area(peek: &[u8], ostype: [u8; 4]) -> u64 {
    if peek.len() >= PEEK_LEN && &peek[12..16] == b"IHDR" {
        let width = u64::from(u32::from_be_bytes([peek[16], peek[17], peek[18], peek[19]]));
        let height = u64::from(u32::from_be_bytes([peek[20], peek[21], peek[22], peek[23]]));
        return width * height;
    }
    nominal_side(ostype).map_or(0, |side| {
        let side = u64::from(side);
        side * side
    })
}

fn nominal_side(ostype: [u8; 4]) -> Option<u16> {
    match &ostype {
        b"icp4" | b"ic04" | b"is32" => Some(16),
        b"icsb" => Some(18),
        b"icp5" | b"ic05" | b"ic11" | b"il32" => Some(32),
        b"icsB" => Some(36),
        b"ih32" => Some(48),
        b"icp6" | b"ic12" => Some(64),
        b"ic07" | b"it32" => Some(128),
        b"ic08" | b"ic13" => Some(256),
        b"ic09" | b"ic14" => Some(512),
        b"ic10" => Some(1024),
        _ => None,
    }
}

fn argb_side(ostype: [u8; 4]) -> Option<u16> {
    match &ostype {
        b"ic04" => Some(16),
        b"icsb" => Some(18),
        b"ic05" => Some(32),
        _ => None,
    }
}

fn rgb_side(ostype: [u8; 4]) -> Option<u16> {
    match &ostype {
        b"is32" | b"icp4" => Some(16),
        b"il32" | b"icp5" => Some(32),
        b"ih32" => Some(48),
        b"it32" => Some(128),
        _ => None,
    }
}

fn read_entry(reader: &mut (impl Read + Seek), entry: Entry) -> Result<Vec<u8>> {
    ensure!(
        entry.payload_len <= MAX_DECODED_BYTES,
        "ICNS entry exceeds decoded size limit"
    );
    let len = usize::try_from(entry.payload_len)?;
    let mut data = vec![0u8; len];
    reader.seek(SeekFrom::Start(entry.payload_offset))?;
    reader.read_exact(&mut data)?;
    Ok(data)
}

fn decode_candidate(
    reader: &mut (impl Read + Seek),
    candidate: Candidate,
    path: &Path,
) -> Result<DecodedImage> {
    let payload = read_entry(reader, candidate.entry)?;
    match candidate.kind {
        CandidateKind::Png => decode_with_image(
            ImageReader::with_format(Cursor::new(payload), ImageFormat::Png),
            path,
        ),
        CandidateKind::Argb { side } => decode_argb(&payload, side),
        CandidateKind::Rgb {
            side,
            skip_it32_header,
            mask,
        } => {
            let mask_data = mask.map(|entry| read_entry(reader, entry)).transpose()?;
            decode_rgb(&payload, side, skip_it32_header, mask_data.as_deref())
        }
    }
}

fn decode_argb(payload: &[u8], side: u16) -> Result<DecodedImage> {
    ensure!(payload.starts_with(&ARGB_SIGNATURE), "missing ARGB header");
    let pixel_count = usize::from(side) * usize::from(side);
    let planes = decode_rle(&payload[ARGB_SIGNATURE.len()..], pixel_count * 4)?;
    let (a, rest) = planes.split_at(pixel_count);
    let (r, rest) = rest.split_at(pixel_count);
    let (g, b) = rest.split_at(pixel_count);
    let mut bgra = Vec::with_capacity(pixel_count * 4);
    for i in 0..pixel_count {
        bgra.extend_from_slice(&[b[i], g[i], r[i], a[i]]);
    }
    Ok(DecodedImage::new(u32::from(side), u32::from(side), bgra))
}

fn decode_rgb(
    payload: &[u8],
    side: u16,
    skip_it32_header: bool,
    mask: Option<&[u8]>,
) -> Result<DecodedImage> {
    let pixel_count = usize::from(side) * usize::from(side);
    if let Some(mask) = mask {
        ensure!(
            mask.len() == pixel_count,
            "invalid ICNS mask size ({} bytes, expected {pixel_count})",
            mask.len()
        );
    }

    let mut bgra = Vec::with_capacity(pixel_count * 4);
    if payload.len() == pixel_count * 4 {
        for (i, &[_, r, g, b]) in payload.as_chunks::<4>().0.iter().enumerate() {
            let alpha = mask.map_or(255, |m| m[i]);
            bgra.extend_from_slice(&[b, g, r, alpha]);
        }
    } else {
        let rle_data = if skip_it32_header && payload.starts_with(&[0, 0, 0, 0]) {
            &payload[4..]
        } else {
            payload
        };
        let planes = decode_rle(rle_data, pixel_count * 3)?;
        let (r, rest) = planes.split_at(pixel_count);
        let (g, b) = rest.split_at(pixel_count);
        for i in 0..pixel_count {
            let alpha = mask.map_or(255, |m| m[i]);
            bgra.extend_from_slice(&[b[i], g[i], r[i], alpha]);
        }
    }
    Ok(DecodedImage::new(u32::from(side), u32::from(side), bgra))
}

/// Decompresses an ICNS PackBits-like run-length encoded channel stream.
///
/// Control byte `tag < 0x80` copies `tag + 1` literal bytes (1..=128);
/// `tag >= 0x80` repeats the next byte `tag - 125` times (3..=130).
fn decode_rle(input: &[u8], expected_len: usize) -> Result<Vec<u8>> {
    let mut output = Vec::with_capacity(expected_len);
    let mut cursor = 0;
    while cursor < input.len() && output.len() < expected_len {
        let tag = input[cursor];
        cursor += 1;
        if tag < 0x80 {
            let count = usize::from(tag) + 1;
            ensure!(
                input.len() - cursor >= count,
                "truncated ICNS RLE literal run"
            );
            ensure!(
                expected_len - output.len() >= count,
                "ICNS RLE literal run overflows expected length"
            );
            output.extend_from_slice(&input[cursor..cursor + count]);
            cursor += count;
        } else {
            let count = usize::from(tag) - 125;
            ensure!(cursor < input.len(), "truncated ICNS RLE repeat run");
            ensure!(
                expected_len - output.len() >= count,
                "ICNS RLE repeat run overflows expected length"
            );
            let value = input[cursor];
            cursor += 1;
            output.resize(output.len() + count, value);
        }
    }
    ensure!(
        output.len() == expected_len,
        "ICNS RLE decoded {} bytes, expected {expected_len}",
        output.len()
    );
    Ok(output)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::{
        decode::{decode as decode_file, encode_png, open_animation},
        test_util::TempDir,
    };

    const RED: [u8; 4] = [0, 0, 255, 255];
    const GREEN: [u8; 4] = [0, 255, 0, 255];
    const BLUE: [u8; 4] = [255, 0, 0, 255];

    fn build_icns(entries: &[([u8; 4], &[u8])]) -> Vec<u8> {
        let total: usize = 8 + entries
            .iter()
            .map(|(_, data)| 8 + data.len())
            .sum::<usize>();
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&SIGNATURE);
        out.extend_from_slice(&u32::try_from(total).unwrap().to_be_bytes());
        for (ostype, data) in entries {
            out.extend_from_slice(ostype);
            out.extend_from_slice(&u32::try_from(8 + data.len()).unwrap().to_be_bytes());
            out.extend_from_slice(data);
        }
        out
    }

    fn png_bytes(side: u32, bgra: [u8; 4]) -> Vec<u8> {
        let image = DecodedImage::new(side, side, bgra.repeat((side * side) as usize));
        let mut png = Vec::new();
        encode_png(&mut png, &image, &[], png::Compression::Fast).unwrap();
        png
    }

    fn encode_rle(data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < data.len() {
            let mut run = 1;
            while i + run < data.len() && data[i + run] == data[i] && run < 130 {
                run += 1;
            }
            if run >= 3 {
                out.push(u8::try_from(run + 125).unwrap());
                out.push(data[i]);
                i += run;
            } else {
                let start = i;
                while i < data.len() && i - start < 128 {
                    let mut ahead = 1;
                    while i + ahead < data.len() && data[i + ahead] == data[i] && ahead < 3 {
                        ahead += 1;
                    }
                    if ahead >= 3 {
                        break;
                    }
                    i += 1;
                }
                out.push(u8::try_from(i - start - 1).unwrap());
                out.extend_from_slice(&data[start..i]);
            }
        }
        out
    }

    fn decode_bytes(bytes: &[u8]) -> Result<DecodedImage> {
        let mut cursor = Cursor::new(bytes);
        decode_reader(&mut cursor, bytes.len() as u64, Path::new("test.icns"))
    }

    fn pixel(image: &DecodedImage, x: u32, y: u32) -> [u8; 4] {
        image.pixels().as_chunks::<4>().0[(y * image.width() + x) as usize]
    }

    #[test]
    fn decode_png_entry_with_alpha() {
        let color = [255, 0, 0, 128];
        let png = png_bytes(128, color);
        let icns = build_icns(&[(*b"ic07", &png)]);
        let image = decode_bytes(&icns).unwrap();
        assert_eq!((image.width(), image.height()), (128, 128));
        assert_eq!(pixel(&image, 0, 0), color);
    }

    #[test]
    fn selects_largest_icon_and_prefers_png_for_same_size() {
        let small = png_bytes(16, GREEN);
        let large = png_bytes(128, BLUE);
        let icns = build_icns(&[(*b"icp4", &small), (*b"ic07", &large)]);
        let image = decode_bytes(&icns).unwrap();
        assert_eq!((image.width(), image.height()), (128, 128));
        assert_eq!(pixel(&image, 0, 0), BLUE);

        // Same 128x128 size: PNG (`ic07`) wins over RLE (`it32`).
        let pixels = 128 * 128;
        let mut it32 = vec![0u8; 4];
        it32.extend(encode_rle(&vec![255u8; pixels]));
        it32.extend(encode_rle(&vec![0u8; pixels * 2]));
        let icns = build_icns(&[(*b"it32", &it32), (*b"ic07", &large)]);
        let image = decode_bytes(&icns).unwrap();
        assert_eq!(pixel(&image, 0, 0), BLUE);
    }

    #[test]
    fn skips_jp2_and_falls_back_to_png() {
        let fallback = png_bytes(256, GREEN);
        let mut jp2_container = JP2_CONTAINER_SIGNATURE.to_vec();
        jp2_container.extend_from_slice(&[0; 16]);
        let icns = build_icns(&[(*b"ic10", &jp2_container), (*b"ic08", &fallback)]);
        let image = decode_bytes(&icns).unwrap();
        assert_eq!((image.width(), image.height()), (256, 256));
        assert_eq!(pixel(&image, 0, 0), GREEN);
    }

    #[test]
    fn errors_when_only_jp2_entries_exist() {
        let icns = build_icns(&[(*b"ic10", &JP2_CODESTREAM_SIGNATURE)]);
        let error = decode_bytes(&icns).unwrap_err();
        assert!(error.to_string().contains("JPEG 2000"), "{error:#}");
    }

    #[test]
    fn decode_is32_rle_with_and_without_mask() {
        let pixels = 16 * 16;
        // Include both literal runs and repeat runs (3 and 130).
        let mut r = vec![200u8; pixels];
        r[0] = 10;
        r[1] = 20;
        r[2] = 30;
        r[3] = 40;
        r[4] = 40;
        r[5] = 40; // tag 0x80 (repeat 3)
        let g = vec![50u8; pixels];
        let b = vec![100u8; pixels];
        let mut planes = Vec::with_capacity(pixels * 3);
        planes.extend_from_slice(&r);
        planes.extend_from_slice(&g);
        planes.extend_from_slice(&b);
        let rle = encode_rle(&planes);
        // Ensure repeat tags 0x80 (3) and 0xFF (130) are exercised by the decoder.
        assert!(rle.contains(&0x80));
        assert!(rle.contains(&0xff));

        let mut mask = vec![128u8; pixels];
        mask[0] = 0;
        let with_mask = build_icns(&[(*b"is32", &rle), (*b"s8mk", &mask)]);
        let image = decode_bytes(&with_mask).unwrap();
        assert_eq!((image.width(), image.height()), (16, 16));
        assert_eq!(pixel(&image, 0, 0), [100, 50, 10, 0]);
        assert_eq!(pixel(&image, 3, 0), [100, 50, 40, 128]);
        assert_eq!(pixel(&image, 15, 15), [100, 50, 200, 128]);

        let without_mask = build_icns(&[(*b"is32", &rle)]);
        let image = decode_bytes(&without_mask).unwrap();
        assert_eq!(pixel(&image, 0, 0), [100, 50, 10, 255]);
    }

    #[test]
    fn decode_it32_rle_with_zero_header_and_mask() {
        let pixels = 128 * 128;
        let mut planes = Vec::with_capacity(pixels * 3);
        planes.extend(vec![255u8; pixels]);
        planes.extend(vec![0u8; pixels]);
        planes.extend(vec![0u8; pixels]);
        let mut it32 = vec![0u8; 4];
        it32.extend(encode_rle(&planes));
        let mask = vec![200u8; pixels];

        let icns = build_icns(&[(*b"it32", &it32), (*b"t8mk", &mask)]);
        let image = decode_bytes(&icns).unwrap();
        assert_eq!((image.width(), image.height()), (128, 128));
        assert_eq!(pixel(&image, 0, 0), [0, 0, 255, 200]);
    }

    #[test]
    fn decode_uncompressed_is32_with_mask() {
        let pixels = 16 * 16;
        let raw = [0, 255, 0, 0].repeat(pixels);
        let mask = vec![64u8; pixels];
        let icns = build_icns(&[(*b"is32", &raw), (*b"s8mk", &mask)]);
        let image = decode_bytes(&icns).unwrap();
        assert_eq!((image.width(), image.height()), (16, 16));
        assert_eq!(pixel(&image, 0, 0), [0, 0, 255, 64]);
    }

    #[test]
    fn decode_ic04_argb_rle() {
        let pixels = 16 * 16;
        let mut planes = Vec::with_capacity(pixels * 4);
        planes.extend(vec![180u8; pixels]); // A
        planes.extend(vec![10u8; pixels]); // R
        planes.extend(vec![20u8; pixels]); // G
        planes.extend(vec![30u8; pixels]); // B
        let mut payload = ARGB_SIGNATURE.to_vec();
        payload.extend(encode_rle(&planes));

        let icns = build_icns(&[(*b"ic04", &payload)]);
        let image = decode_bytes(&icns).unwrap();
        assert_eq!((image.width(), image.height()), (16, 16));
        assert_eq!(pixel(&image, 0, 0), [30, 20, 10, 180]);
    }

    #[test]
    fn converts_icc_profile_in_embedded_png_to_srgb() {
        let p3_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/p3-red-8x8.png");
        let p3_png = fs::read(p3_path).unwrap();
        let icns = build_icns(&[(*b"ic07", &p3_png)]);
        let image = decode_bytes(&icns).unwrap();
        assert_eq!((image.width(), image.height()), (8, 8));
        for &p in image.pixels().as_chunks::<4>().0 {
            let close = p.iter().zip(RED).all(|(&a, e)| a.abs_diff(e) <= 8);
            assert!(close, "{p:?} is not close to {RED:?}");
        }
    }

    #[test]
    fn detects_icns_from_contents_and_reports_no_animation() {
        let png = png_bytes(16, RED);
        let icns = build_icns(&[(*b"icp4", &png)]);
        let dir = TempDir::with_files("icns-detect", &[]);
        let path = dir.path().join("icns-named.png");
        fs::write(&path, icns).unwrap();

        let image = decode_file(&path).unwrap();
        assert_eq!((image.width(), image.height()), (16, 16));
        assert_eq!(pixel(&image, 0, 0), RED);
        assert!(open_animation(&path).unwrap().is_none());
    }

    #[test]
    fn rejects_malformed_and_corrupt_inputs() {
        // Short header.
        assert!(decode_bytes(b"icns").is_err());

        // Declared size exceeds file length.
        let mut bad_size = b"icns".to_vec();
        bad_size.extend_from_slice(&100u32.to_be_bytes());
        assert!(decode_bytes(&bad_size).is_err());

        // Entry length smaller than 8.
        let mut tiny_entry = b"icns".to_vec();
        tiny_entry.extend_from_slice(&16u32.to_be_bytes());
        tiny_entry.extend_from_slice(b"ic07");
        tiny_entry.extend_from_slice(&4u32.to_be_bytes());
        assert!(decode_bytes(&tiny_entry).is_err());

        // Entry extends past declared file size.
        let mut overrun_entry = b"icns".to_vec();
        overrun_entry.extend_from_slice(&16u32.to_be_bytes());
        overrun_entry.extend_from_slice(b"ic07");
        overrun_entry.extend_from_slice(&20u32.to_be_bytes());
        assert!(decode_bytes(&overrun_entry).is_err());

        // Truncated RLE literal run.
        assert!(decode_rle(&[0x05, 1, 2], 6).is_err());

        // Truncated RLE repeat run.
        assert!(decode_rle(&[0x80], 3).is_err());

        // Overflowing RLE run.
        assert!(decode_rle(&[0x80, 7], 2).is_err());

        // Corrupt mask size.
        let pixels = 16 * 16;
        let raw = [0, 255, 0, 0].repeat(pixels);
        let bad_mask = vec![255u8; pixels - 1];
        let icns = build_icns(&[(*b"is32", &raw), (*b"s8mk", &bad_mask)]);
        assert!(decode_bytes(&icns).is_err());

        // Metadata-only ICNS with no image entries.
        let empty = build_icns(&[(*b"icnV", &1.0f32.to_be_bytes())]);
        assert!(decode_bytes(&empty).is_err());
    }
}
