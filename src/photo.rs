//! Copies of photos without what they say about where and how they were taken.
//!
//! JPEG, PNG and WebP keep that in blocks beside the picture, so removing them
//! changes no pixel. Only the rotation is kept, or photos would lie on their side.
//! Formats this cannot clean are named, never passed off as clean.

use anyhow::{Context, Result, ensure};
use std::path::Path;

/// Larger files are not photos anyone sends this way.
pub const MAX: u64 = 200 << 20;

/// What Jalantol can do about a file's location data, judged by its name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Cleanable,
    /// A photo or video that may hold a location this cannot remove.
    Uncleanable,
    Other,
}

pub fn kind(path: &Path) -> Kind {
    let ending = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    match ending.as_str() {
        "jpg" | "jpeg" | "jpe" | "jfif" | "png" | "webp" => Kind::Cleanable,
        "heic" | "heif" | "avif" | "tif" | "tiff" | "dng" | "raw" | "cr2" | "cr3" | "nef"
        | "arw" | "orf" | "rw2" | "raf" | "mov" | "mp4" | "m4v" | "3gp" | "jxl" => {
            Kind::Uncleanable
        }
        _ => Kind::Other,
    }
}

/// The photo without location, camera, author and comment blocks.
pub fn clean(photo: &[u8]) -> Result<Vec<u8>> {
    if photo.starts_with(&[0xff, 0xd8]) {
        jpeg(photo)
    } else if photo.starts_with(PNG) {
        png(photo)
    } else if photo.len() >= 12 && &photo[..4] == b"RIFF" && &photo[8..12] == b"WEBP" {
        webp(photo)
    } else {
        anyhow::bail!("not a JPEG, PNG or WebP photo, whatever its name says")
    }
    .context("could not remove its location data")
}

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";
const CUT: &str = "the photo is damaged or cut short";

fn part(data: &[u8], at: usize, len: usize) -> Result<&[u8]> {
    at.checked_add(len)
        .and_then(|end| data.get(at..end))
        .context(CUT)
}

/// The rotation in a TIFF block (the body of EXIF), when it is not "upright".
fn rotation(tiff: &[u8]) -> Option<u8> {
    let little = match tiff.get(..4)? {
        b"II*\0" => true,
        b"MM\0*" => false,
        _ => return None,
    };
    let short = |at: usize| -> Option<u16> {
        let b = tiff.get(at..at.checked_add(2)?)?.try_into().ok()?;
        Some(if little {
            u16::from_le_bytes(b)
        } else {
            u16::from_be_bytes(b)
        })
    };
    let b = tiff.get(4..8)?.try_into().ok()?;
    let ifd = if little {
        u32::from_le_bytes(b)
    } else {
        u32::from_be_bytes(b)
    } as usize;
    for i in 0..usize::from(short(ifd)?) {
        let at = ifd.checked_add(2 + i * 12)?;
        if short(at)? == 0x0112 {
            let value = short(at + 8)?;
            return (2..=8).contains(&value).then_some(value as u8);
        }
    }
    None
}

/// A TIFF block that holds a rotation and nothing else.
fn only_rotation(value: u8) -> Vec<u8> {
    let mut out = b"II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0".to_vec();
    out.extend([value, 0, 0, 0, 0, 0, 0, 0]);
    out
}

fn jpeg(photo: &[u8]) -> Result<Vec<u8>> {
    const EXIF: &[u8] = b"Exif\0\0";
    let mut body = Vec::with_capacity(photo.len());
    let mut turned = None;
    let mut at = 2;
    loop {
        ensure!(part(photo, at, 1)?[0] == 0xff, CUT);
        let marker = part(photo, at + 1, 1)?[0];
        match marker {
            // Padding before a marker.
            0xff => {
                at += 1;
                continue;
            }
            // The end of the picture. What follows is another one: a preview
            // or a motion photo's video, with a location of its own.
            0xd9 => {
                body.extend([0xff, 0xd9]);
                break;
            }
            0x01 | 0xd0..=0xd7 => {
                body.extend([0xff, marker]);
                at += 2;
                continue;
            }
            _ => {}
        }
        let len = usize::from(u16::from_be_bytes(part(photo, at + 2, 2)?.try_into()?));
        ensure!(len >= 2, CUT);
        let segment = part(photo, at, len + 2)?;
        let data = &segment[4..];
        if marker == 0xe1 && data.starts_with(EXIF) && turned.is_none() {
            turned = rotation(&data[EXIF.len()..]);
        }
        let keep = match marker {
            // JFIF, colour profile and Adobe's colour transform shape how the
            // picture looks. Every other application block and comments go.
            0xe0 | 0xee => true,
            0xe2 => data.starts_with(b"ICC_PROFILE\0"),
            0xe1..=0xef | 0xfe => false,
            _ => true,
        };
        if keep {
            body.extend(segment);
        }
        at += len + 2;
        if marker == 0xda {
            // Picture data runs until a marker that is neither a stuffed zero
            // nor a restart.
            let start = at;
            loop {
                let next = part(photo, at, 2)?;
                if next[0] == 0xff && !matches!(next[1], 0 | 0xd0..=0xd7 | 0xff) {
                    break;
                }
                at += 1;
            }
            body.extend(&photo[start..at]);
        }
    }
    let mut out = vec![0xff, 0xd8];
    if let Some(value) = turned {
        let tiff = only_rotation(value);
        out.extend([0xff, 0xe1]);
        out.extend(((2 + EXIF.len() + tiff.len()) as u16).to_be_bytes());
        out.extend(EXIF);
        out.extend(tiff);
    }
    out.extend(body);
    Ok(out)
}

fn crc32(data: &[u8]) -> u32 {
    !data.iter().fold(!0u32, |mut crc, byte| {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg());
        }
        crc
    })
}

fn png(photo: &[u8]) -> Result<Vec<u8>> {
    let mut out = PNG.to_vec();
    let mut at = PNG.len();
    loop {
        let len = u32::from_be_bytes(part(photo, at, 4)?.try_into()?) as usize;
        let chunk = part(photo, at, len.checked_add(12).context(CUT)?)?;
        let (name, data) = (&chunk[4..8], &chunk[8..8 + len]);
        at += chunk.len();
        match name {
            b"tEXt" | b"zTXt" | b"iTXt" | b"tIME" => {}
            b"eXIf" => {
                if let Some(value) = rotation(data) {
                    let tiff = only_rotation(value);
                    let mut named = b"eXIf".to_vec();
                    named.extend(&tiff);
                    out.extend((tiff.len() as u32).to_be_bytes());
                    out.extend(&named);
                    out.extend(crc32(&named).to_be_bytes());
                }
            }
            _ => out.extend(chunk),
        }
        if name == b"IEND" {
            return Ok(out);
        }
    }
}

fn webp(photo: &[u8]) -> Result<Vec<u8>> {
    let end = u32::from_le_bytes(part(photo, 4, 4)?.try_into()?) as usize + 8;
    ensure!(end >= 12, CUT);
    let photo = part(photo, 0, end)?;
    let mut out = photo[..12].to_vec();
    let (mut at, mut flags) = (12, None);
    let mut turned = None;
    while at < end {
        let len = u32::from_le_bytes(part(photo, at + 4, 4)?.try_into()?) as usize;
        let name = part(photo, at, 4)?;
        let data = part(photo, at + 8, len)?;
        match name {
            b"XMP " => {}
            b"EXIF" => {
                turned = rotation(data.strip_prefix(b"Exif\0\0").unwrap_or(data));
            }
            _ => {
                if name == b"VP8X" {
                    flags = Some(out.len() + 8);
                }
                out.extend(name);
                out.extend((len as u32).to_le_bytes());
                out.extend(data);
                if len % 2 == 1 {
                    out.push(0);
                }
            }
        }
        // Chunks are padded to an even length.
        at += 8 + len + len % 2;
    }
    if let Some(flags) = flags.filter(|f| *f < out.len()) {
        out[flags] &= !0x0c;
        if let Some(value) = turned {
            let tiff = only_rotation(value);
            out[flags] |= 0x08;
            out.extend(b"EXIF");
            out.extend((tiff.len() as u32).to_le_bytes());
            out.extend(tiff);
        }
    }
    let size = (out.len() - 8) as u32;
    out[4..8].copy_from_slice(&size.to_le_bytes());
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A TIFF block with a rotation, and a "GPS" marker to look for.
    fn exif(value: u8) -> Vec<u8> {
        let mut tiff = b"MM\0*\0\0\0\x08\0\x02\x01\x0f\0\x02\0\0\0\x04GPS!".to_vec();
        tiff.extend(b"\x01\x12\0\x03\0\0\0\x01\0");
        tiff.extend([value, 0, 0, 0, 0, 0, 0]);
        tiff
    }
    fn has(data: &[u8], what: &[u8]) -> bool {
        data.windows(what.len()).any(|w| w == what)
    }
    fn segment(marker: u8, data: &[u8]) -> Vec<u8> {
        let mut out = vec![0xff, marker];
        out.extend(((data.len() + 2) as u16).to_be_bytes());
        out.extend(data);
        out
    }

    #[test]
    fn jpegs_lose_their_location_but_not_their_rotation() {
        let picture = [0x12, 0xff, 0x00, 0x34, 0xff, 0xd0, 0x56];
        let mut photo = vec![0xff, 0xd8];
        photo.extend(segment(0xe0, b"JFIF\0"));
        photo.extend(segment(0xe1, &[b"Exif\0\0".as_slice(), &exif(6)].concat()));
        photo.extend(segment(0xe1, b"http://ns.adobe.com/xap/1.0/\0GPS!"));
        photo.extend(segment(0xe2, b"ICC_PROFILE\0colours"));
        photo.extend(segment(0xe2, b"MPF\0GPS!"));
        photo.extend(segment(0xed, b"Photoshop GPS!"));
        photo.extend(segment(0xfe, b"GPS! comment"));
        photo.extend(segment(0xdb, b"tables"));
        photo.extend(segment(0xda, b"scan"));
        photo.extend(picture);
        photo.extend(segment(0xc4, b"more"));
        photo.extend(segment(0xda, b"scan2"));
        photo.extend(picture);
        photo.extend([0xff, 0xd9]);
        let whole = photo.clone();
        photo.extend(b"motion video GPS!");
        assert!(has(&photo, b"GPS!"));
        let out = clean(&photo).unwrap();
        assert!(!has(&out, b"GPS!") && !has(&out, b"motion"));
        for kept in [b"JFIF".as_slice(), b"colours", b"tables", b"scan2", b"more"] {
            assert!(has(&out, kept));
        }
        assert_eq!(out.windows(7).filter(|w| *w == picture).count(), 2);
        assert_eq!(rotation(&out[2 + 4 + 6..]), Some(6));
        assert_eq!(clean(&out).unwrap(), out, "clean photos stay as they are");
        for cut in [3, 40, whole.len() - 1] {
            assert!(clean(&whole[..cut]).is_err(), "cut at {cut}");
        }
    }

    fn chunk(name: &[u8], data: &[u8]) -> Vec<u8> {
        let named = [name, data].concat();
        let mut out = (data.len() as u32).to_be_bytes().to_vec();
        out.extend(&named);
        out.extend(crc32(&named).to_be_bytes());
        out
    }

    #[test]
    fn pngs_lose_text_and_exif() {
        assert_eq!(crc32(b"IEND"), 0xae42_6082);
        let mut photo = PNG.to_vec();
        photo.extend(chunk(b"IHDR", b"header"));
        photo.extend(chunk(b"eXIf", &exif(3)));
        photo.extend(chunk(b"iTXt", b"XML:com.adobe.xmp GPS!"));
        photo.extend(chunk(b"IDAT", b"pixels"));
        photo.extend(chunk(b"IEND", b""));
        photo.extend(b"GPS! after");
        let out = clean(&photo).unwrap();
        assert!(!has(&out, b"GPS!"));
        assert!(has(&out, &chunk(b"IDAT", b"pixels")));
        assert!(has(&out, &chunk(b"eXIf", &only_rotation(3))));
        assert!(clean(&photo[..60]).is_err());
    }

    #[test]
    fn webps_lose_exif_and_xmp() {
        let piece = |name: &[u8], data: &[u8]| {
            let mut out = name.to_vec();
            out.extend((data.len() as u32).to_le_bytes());
            out.extend(data);
            out.resize(out.len() + data.len() % 2, 0);
            out
        };
        let mut photo = b"RIFF\0\0\0\0WEBP".to_vec();
        photo.extend(piece(b"VP8X", &[0x1c, 0, 0, 0, 1, 0, 0, 1, 0, 0]));
        photo.extend(piece(b"VP8 ", b"odd"));
        photo.extend(piece(b"EXIF", &exif(8)));
        photo.extend(piece(b"XMP ", b"GPS!"));
        let size = (photo.len() - 8) as u32;
        photo[4..8].copy_from_slice(&size.to_le_bytes());
        let out = clean(&photo).unwrap();
        assert!(!has(&out, b"GPS!"));
        assert!(has(&out, b"VP8 \x03\0\0\0odd\0"));
        assert_eq!(out[20], 0x18, "alpha stays, XMP goes, EXIF holds rotation");
        assert_eq!(
            u32::from_le_bytes(out[4..8].try_into().unwrap()) as usize,
            out.len() - 8
        );
        assert!(clean(&photo[..30]).is_err());
    }

    #[test]
    fn hostile_photos_do_not_panic() {
        // Every byte of a valid start replaced, and every length cut.
        let mut seeds = vec![
            vec![0xff, 0xd8],
            PNG.to_vec(),
            b"RIFF\x40\0\0\0WEBP".to_vec(),
        ];
        seeds[0].extend(segment(0xe1, &[b"Exif\0\0".as_slice(), &exif(6)].concat()));
        seeds[1].extend(chunk(b"eXIf", &exif(6)));
        seeds[2].extend([b"EXIF\x1a\0\0\0".as_slice(), &exif(6)].concat());
        for seed in seeds {
            for i in 0..seed.len() {
                let _ = clean(&seed[..i]);
                for value in [0, 1, 0x7f, 0x80, 0xff] {
                    let mut bad = seed.clone();
                    bad[i] = value;
                    let _ = clean(&bad);
                }
            }
        }
    }
}
