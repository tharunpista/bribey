//! Images for the model: size and colours, a size cap, and the attachments a vision route sends with a tool result.
//!
//! A tool result names an image by an id with a per-process random part, so file or page text cannot name one in
//! advance. The provider attaches the image to the user-role message that carries the id.

use std::collections::{BTreeMap, VecDeque};
use std::hash::{BuildHasher, Hasher};
use std::sync::{Arc, Mutex, OnceLock};

use base64::Engine;
use serde_json::{Value, json};

/// Most image bytes sent to a model.
pub const MAX_BYTES: usize = 1 << 20;
/// A wider or taller image is downscaled: the APIs refuse very large sides.
const MAX_SIDE: u32 = 8000;
/// Bigger images are not decoded, so a small file cannot claim gigabytes.
const MAX_PIXELS: u64 = 24_000_000;
// shortcut: the newest 8 images are resent while their result is in the history, and the context estimate does not
// count them; drop older ones or count them if cost or overflow shows up.
const KEPT: usize = 8;

pub struct Image {
    pub media_type: &'static str,
    /// base64
    pub data: String,
}

type Registry = Mutex<VecDeque<(String, Arc<Image>)>>;

fn registry() -> &'static Registry {
    static REGISTRY: OnceLock<Registry> = OnceLock::new();
    REGISTRY.get_or_init(Default::default)
}

fn attach(media_type: &'static str, bytes: &[u8]) -> String {
    static NONCE: OnceLock<u64> = OnceLock::new();
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nonce = NONCE.get_or_init(|| std::collections::hash_map::RandomState::new().build_hasher().finish());
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let id = format!("img-{nonce:016x}-{n:08}");
    let data = base64::engine::general_purpose::STANDARD.encode(bytes);
    let mut all = registry().lock().unwrap_or_else(|e| e.into_inner());
    all.push_back((id.clone(), Arc::new(Image { media_type, data })));
    if all.len() > KEPT {
        all.pop_front();
    }
    id
}

/// The images whose ids `text` names.
pub fn attached(text: &str) -> Vec<Arc<Image>> {
    if !text.contains("img-") {
        return Vec::new();
    }
    let all = registry().lock().unwrap_or_else(|e| e.into_inner());
    all.iter().filter(|(id, _)| text.contains(id.as_str())).map(|(_, i)| i.clone()).collect()
}

/// `text` without the attached image data: random base64 can look like a key to the secret scan.
pub(crate) fn without_data(mut text: String) -> String {
    for (_, image) in registry().lock().unwrap_or_else(|e| e.into_inner()).iter() {
        text = text.replace(&image.data, "");
    }
    text
}

pub fn is_image_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    [".png", ".jpg", ".jpeg", ".webp"].iter().any(|e| lower.ends_with(e))
}

/// The `read` result for an image file: JSON either way. `Ok` attaches it (vision routes only).
pub fn read(path: &str, bytes: &[u8], vision: bool) -> Result<String, String> {
    let fail = |code: &str, next: &str, mut more: Value| {
        more["error"] = json!(code);
        more["next"] = json!(next);
        more["bytes"] = json!(bytes.len());
        more["path"] = json!(path);
        Err(more.to_string())
    };
    let Some((media_type, width, height)) = header(bytes) else {
        return fail("BAD_IMAGE", "the file is not a readable PNG, JPEG or WEBP; regenerate it", json!({}));
    };
    let pixels = (media_type == "image/png").then(|| decode_png(bytes)).flatten();
    // Null for JPEG, WEBP and interlaced PNG: there is no decoder for them.
    let colours = pixels.as_deref().map(dominant);
    let facts = json!({"width": width, "height": height, "dominant_colours": colours});
    if !vision {
        return fail("IMAGE_NOT_SUPPORTED", "this model cannot see images; use width, height, dominant_colours, or browser with action inspect for a page", facts);
    }
    let mut sent = bytes.to_vec();
    if sent.len() > MAX_BYTES || width.max(height) > MAX_SIDE {
        let Some(pixels) = pixels else {
            return fail("IMAGE_TOO_LARGE", "save a PNG, or an image under 1 MB, and read that", facts);
        };
        sent = shrink(&pixels, width, height, 2, MAX_SIDE).0;
    }
    let mut out = facts;
    out["image_id"] = json!(attach(media_type, &sent));
    out["path"] = json!(path);
    out["bytes"] = json!(bytes.len());
    out["downscaled"] = json!(sent.len() != bytes.len());
    Ok(out.to_string())
}

/// Media type, width and height, from the file's own bytes and not its name.
fn header(b: &[u8]) -> Option<(&'static str, u32, u32)> {
    let be16 = |i: usize| Some(u32::from(u16::from_be_bytes(b.get(i..i + 2)?.try_into().ok()?)));
    let le = |i: usize, n: usize| Some(b.get(i..i + n)?.iter().rev().fold(0u32, |a, &x| (a << 8) | u32::from(x)));
    let found = if b.starts_with(b"\x89PNG\r\n\x1a\n") && b.get(12..16) == Some(b"IHDR") {
        ("image/png", u32::from_be_bytes(b.get(16..20)?.try_into().ok()?), u32::from_be_bytes(b.get(20..24)?.try_into().ok()?))
    } else if b.starts_with(&[0xff, 0xd8]) {
        let mut i = 2;
        loop {
            if *b.get(i)? != 0xff {
                return None;
            }
            let marker = *b.get(i + 1)?;
            if marker == 0xff {
                i += 1;
            } else if matches!(marker, 0x01 | 0xd0..=0xd8) {
                i += 2;
            } else if matches!(marker, 0xc0..=0xcf) && !matches!(marker, 0xc4 | 0xc8 | 0xcc) {
                break ("image/jpeg", be16(i + 7)?, be16(i + 5)?);
            } else {
                i += 2 + be16(i + 2)? as usize;
            }
        }
    } else if b.starts_with(b"RIFF") && b.get(8..12) == Some(b"WEBP") {
        match b.get(12..16)? {
            b"VP8 " => ("image/webp", le(26, 2)? & 0x3fff, le(28, 2)? & 0x3fff),
            b"VP8L" => {
                let v = le(21, 4)?;
                ("image/webp", (v & 0x3fff) + 1, ((v >> 14) & 0x3fff) + 1)
            }
            b"VP8X" => ("image/webp", le(24, 3)? + 1, le(27, 3)? + 1),
            _ => return None,
        }
    } else {
        return None;
    };
    (found.1 > 0 && found.2 > 0).then_some(found)
}

/// RGBA, 8 bits. None for what is not handled: interlaced, under 8 bits a channel, too many pixels, or damaged.
fn decode_png(b: &[u8]) -> Option<Vec<u8>> {
    let (mut ihdr, mut palette, mut trns, mut idat) = (None, &[][..], &[][..], Vec::new());
    let mut at = 8;
    while let Some(head) = b.get(at..at + 8) {
        let len = u32::from_be_bytes(head[..4].try_into().ok()?) as usize;
        let data = b.get(at + 8..(at + 8).checked_add(len)?)?;
        match &head[4..] {
            b"IHDR" => ihdr = Some(data),
            b"PLTE" => palette = data,
            b"tRNS" => trns = data,
            b"IDAT" => idat.extend_from_slice(data),
            b"IEND" => break,
            _ => {}
        }
        at += len + 12;
    }
    let ihdr = ihdr.filter(|h| h.len() == 13)?;
    let (w, h) = (u32::from_be_bytes(ihdr[..4].try_into().ok()?), u32::from_be_bytes(ihdr[4..8].try_into().ok()?));
    let (depth, colour, interlace) = (ihdr[8], ihdr[9], ihdr[12]);
    let channels: usize = match colour {
        0 | 3 => 1,
        2 => 3,
        4 => 2,
        6 => 4,
        _ => return None,
    };
    if interlace != 0 || !(depth == 8 || (depth == 16 && colour != 3)) || u64::from(w) * u64::from(h) > MAX_PIXELS {
        return None;
    }
    let (w, h, step) = (w as usize, h as usize, usize::from(depth / 8));
    let bpp = channels * step;
    let stride = w * bpp;
    let raw = miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(&idat, (stride + 1) * h).ok()?;
    if raw.len() != (stride + 1) * h || stride == 0 {
        return None;
    }
    let mut out = Vec::with_capacity(w * h * 4);
    let (mut prev, mut row) = (vec![0u8; stride], vec![0u8; stride]);
    for line in raw.chunks_exact(stride + 1) {
        for i in 0..stride {
            let a = if i >= bpp { row[i - bpp] } else { 0 };
            let c = if i >= bpp { prev[i - bpp] } else { 0 };
            let up = prev[i];
            let add = match line[0] {
                0 => 0,
                1 => a,
                2 => up,
                3 => ((u16::from(a) + u16::from(up)) / 2) as u8,
                4 => {
                    let p = i16::from(a) + i16::from(up) - i16::from(c);
                    let (pa, pb, pc) = ((p - i16::from(a)).abs(), (p - i16::from(up)).abs(), (p - i16::from(c)).abs());
                    if pa <= pb && pa <= pc { a } else if pb <= pc { up } else { c }
                }
                _ => return None,
            };
            row[i] = line[i + 1].wrapping_add(add);
        }
        for px in row.chunks_exact(bpp) {
            // The high byte of a 16-bit sample.
            let s = |n: usize| px[n * step];
            out.extend_from_slice(&match colour {
                0 => [s(0), s(0), s(0), 255],
                2 => [s(0), s(1), s(2), 255],
                3 => {
                    let n = usize::from(px[0]);
                    let rgb = palette.get(n * 3..n * 3 + 3)?;
                    [rgb[0], rgb[1], rgb[2], trns.get(n).copied().unwrap_or(255)]
                }
                4 => [s(0), s(0), s(0), s(1)],
                _ => [s(0), s(1), s(2), s(3)],
            });
        }
        std::mem::swap(&mut prev, &mut row);
    }
    Some(out)
}

/// Up to five colours with their share of the visible pixels, most common first. Near shades count as one.
fn dominant(rgba: &[u8]) -> Vec<Value> {
    let mut buckets: BTreeMap<[u8; 3], [u64; 4]> = BTreeMap::new();
    let mut seen = 0u64;
    for p in rgba.as_chunks::<4>().0.iter().filter(|p| p[3] > 0) {
        let b = buckets.entry([p[0] >> 4, p[1] >> 4, p[2] >> 4]).or_default();
        for i in 0..3 {
            b[i] += u64::from(p[i]);
        }
        b[3] += 1;
        seen += 1;
    }
    let mut all: Vec<[u64; 4]> = buckets.into_values().collect();
    all.sort_by(|a, b| b[3].cmp(&a[3]));
    all.iter()
        .take(5)
        .map(|b| json!({"hex": format!("#{:02x}{:02x}{:02x}", b[0] / b[3], b[1] / b[3], b[2] / b[3]), "share": (b[3] as f64 / seen as f64 * 100.0).round() / 100.0}))
        .collect()
}

/// A PNG with sides 1/factor as long, by averaging blocks, and that factor: the first one from `factor` on that fits the limits.
pub fn shrink(rgba: &[u8], width: u32, height: u32, mut factor: usize, max_side: u32) -> (Vec<u8>, usize) {
    let (w, h) = (width as usize, height as usize);
    loop {
        let (nw, nh) = (w.div_ceil(factor), h.div_ceil(factor));
        let mut out = Vec::with_capacity(nw * nh * 4);
        for y in 0..nh {
            for x in 0..nw {
                let (mut sum, mut n) = ([0usize; 4], 0);
                for sy in y * factor..((y + 1) * factor).min(h) {
                    for sx in x * factor..((x + 1) * factor).min(w) {
                        for (total, &v) in sum.iter_mut().zip(&rgba[(sy * w + sx) * 4..]) {
                            *total += usize::from(v);
                        }
                        n += 1;
                    }
                }
                out.extend(sum.map(|total| (total / n) as u8));
            }
        }
        let png = encode_png(&out, nw as u32, nh as u32);
        if (png.len() <= MAX_BYTES && nw.max(nh) <= max_side as usize) || nw.max(nh) == 1 {
            return (png, factor);
        }
        factor += 1;
    }
}

fn encode_png(rgba: &[u8], width: u32, height: u32) -> Vec<u8> {
    fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend((data.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend(kind);
        out.extend(data);
        let crc = !out[start..].iter().fold(!0u32, |c, &b| (0..8).fold(c ^ u32::from(b), |c, _| (c >> 1) ^ (0xedb8_8320 & (c & 1).wrapping_neg())));
        out.extend(crc.to_be_bytes());
    }
    let mut raw = Vec::with_capacity(rgba.len() + height as usize);
    for row in rgba.chunks_exact(width as usize * 4) {
        raw.push(0);
        raw.extend(row);
    }
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    chunk(&mut out, b"IHDR", &[&width.to_be_bytes()[..], &height.to_be_bytes(), &[8, 6, 0, 0, 0]].concat());
    chunk(&mut out, b"IDAT", &miniz_oxide::deflate::compress_to_vec_zlib(&raw, 6));
    chunk(&mut out, b"IEND", &[]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pixels that do not compress, so the PNG is over the cap.
    fn noise(w: u32, h: u32) -> Vec<u8> {
        let mut x = 1u32;
        (0..w * h * 4).map(|i| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            if i % 4 == 3 { 255 } else { x as u8 }
        }).collect()
    }

    #[test]
    fn a_png_round_trips_and_a_large_one_is_downscaled_for_a_vision_route() {
        let pixels = noise(700, 500);
        let big = encode_png(&pixels, 700, 500);
        assert!(big.len() > MAX_BYTES);
        assert_eq!(decode_png(&big).unwrap(), pixels);
        let out: Value = serde_json::from_str(&read("big.png", &big, true).unwrap()).unwrap();
        assert_eq!((out["width"].as_u64(), out["downscaled"].as_bool()), (Some(700), Some(true)));
        let sent = base64::engine::general_purpose::STANDARD.decode(&attached(out["image_id"].as_str().unwrap())[0].data).unwrap();
        assert!(sent.len() <= MAX_BYTES);
        assert_eq!(header(&sent), Some(("image/png", 350, 250)));
    }

    #[test]
    fn jpeg_and_webp_give_dimensions_and_are_refused_when_too_large() {
        let mut jpeg = vec![0xff, 0xd8, 0xff, 0xe0, 0, 4, 0, 0, 0xff, 0xc0, 0, 11, 8, 0, 20, 0, 30, 1, 1, 0x11, 0];
        assert_eq!(header(&jpeg), Some(("image/jpeg", 30, 20)));
        jpeg.resize(MAX_BYTES + 1, 0);
        let err: Value = serde_json::from_str(&read("a.jpg", &jpeg, true).unwrap_err()).unwrap();
        assert_eq!((err["error"].as_str(), err["dominant_colours"].is_null()), (Some("IMAGE_TOO_LARGE"), true), "{err}");
        let webp = b"RIFF\0\0\0\0WEBPVP8X\x0a\0\0\0\0\0\0\0\x1d\0\0\x13\0\0";
        assert_eq!(header(webp), Some(("image/webp", 30, 20)));
        assert!(read("a.png", b"not an image", true).unwrap_err().contains("BAD_IMAGE"));
        // Cut short anywhere, nothing panics.
        for n in 0..jpeg.len().min(40) {
            header(&jpeg[..n]);
            header(&webp[..n.min(webp.len())]);
        }
    }
}
