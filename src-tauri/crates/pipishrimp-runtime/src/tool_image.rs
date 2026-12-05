//! Images that tools return (MCP image blocks such as browser screenshots), checked before
//! they reach a model. An image a provider rejects would stay in the session history and
//! fail every later request, so anything unusual is left out with a note instead.

use base64::Engine as _;
use pipishrimp_core::ToolImage;

/// Images kept from one tool result.
pub const MAX_RESULT_IMAGES: usize = 2;
/// Largest base64 payload kept (~2.6 MB decoded); providers cap images at about 5 MB.
pub const MAX_IMAGE_BASE64: usize = 3_500_000;
/// Longest side providers accept (Anthropic rejects more than 8000 px).
pub const MAX_IMAGE_SIDE: u32 = 8_000;

/// The image, with its type taken from its bytes, or why it was left out.
pub fn check(data: &str) -> Result<ToolImage, String> {
    if data.len() > MAX_IMAGE_BASE64 {
        return Err(format!(
            "{} KB is over the {} KB limit",
            data.len() / 1024,
            MAX_IMAGE_BASE64 / 1024
        ));
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data.trim())
        .map_err(|_| "not valid base64".to_string())?;
    let (mime, size) = sniff(&bytes).ok_or("not a PNG, JPEG, GIF or WebP image")?;
    match size {
        Some((w, h)) if w > 0 && h > 0 && w <= MAX_IMAGE_SIDE && h <= MAX_IMAGE_SIDE => {
            Ok(ToolImage {
                mime_type: mime.into(),
                data: data.trim().into(),
            })
        }
        Some((w, h)) => Err(format!(
            "{w}x{h} px is larger than models accept (max {MAX_IMAGE_SIDE} px a side)"
        )),
        None => Err("its size could not be read".into()),
    }
}

/// The image's type and, when the header shows it, its width and height in pixels.
fn sniff(b: &[u8]) -> Option<(&'static str, Option<(u32, u32)>)> {
    let be32 = |i: usize| Some(u32::from_be_bytes(b.get(i..i + 4)?.try_into().ok()?));
    let le16 = |i: usize| Some(u16::from_le_bytes(b.get(i..i + 2)?.try_into().ok()?) as u32);
    let le24 = |i: usize| {
        let s = b.get(i..i + 3)?;
        Some(s[0] as u32 | (s[1] as u32) << 8 | (s[2] as u32) << 16)
    };
    if b.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some(("image/png", be32(16).zip(be32(20))));
    }
    if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        return Some(("image/gif", le16(6).zip(le16(8))));
    }
    if b.starts_with(b"\xff\xd8") {
        return Some(("image/jpeg", jpeg_size(b)));
    }
    if b.len() >= 30 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        let size = match &b[12..16] {
            b"VP8X" => le24(24).zip(le24(27)).map(|(w, h)| (w + 1, h + 1)),
            b"VP8 " => le16(26)
                .zip(le16(28))
                .map(|(w, h)| (w & 0x3fff, h & 0x3fff)),
            b"VP8L" => {
                let v = u32::from_le_bytes(b[21..25].try_into().ok()?);
                Some(((v & 0x3fff) + 1, ((v >> 14) & 0x3fff) + 1))
            }
            _ => None,
        };
        return Some(("image/webp", size));
    }
    None
}

/// Width and height from the first SOF segment of a JPEG.
fn jpeg_size(b: &[u8]) -> Option<(u32, u32)> {
    let mut i = 2;
    while i + 9 < b.len() {
        if b[i] != 0xff {
            return None;
        }
        let marker = b[i + 1];
        if marker == 0xff {
            i += 1;
            continue;
        }
        let len = u16::from_be_bytes([b[i + 2], b[i + 3]]) as usize;
        let sof = matches!(marker, 0xc0..=0xcf) && !matches!(marker, 0xc4 | 0xc8 | 0xcc);
        if sof {
            let h = u16::from_be_bytes([b[i + 5], b[i + 6]]) as u32;
            let w = u16::from_be_bytes([b[i + 7], b[i + 8]]) as u32;
            return Some((w, h));
        }
        i += 2 + len;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b64(bytes: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    fn png(w: u32, h: u32) -> Vec<u8> {
        let mut b = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        b.extend(w.to_be_bytes());
        b.extend(h.to_be_bytes());
        b.extend([8, 6, 0, 0, 0]);
        b
    }

    #[test]
    fn reads_type_and_size_from_the_bytes() {
        let img = check(&b64(&png(1280, 720))).unwrap();
        assert_eq!(img.mime_type, "image/png");

        let mut gif = b"GIF89a".to_vec();
        gif.extend([0x10, 0x00, 0x20, 0x00]);
        assert_eq!(sniff(&gif), Some(("image/gif", Some((16, 32)))));

        // SOI, an APP0 segment, then SOF0 with height 600 and width 800.
        let mut jpeg = vec![0xff, 0xd8, 0xff, 0xe0, 0x00, 0x04, 0x00, 0x00];
        jpeg.extend([0xff, 0xc0, 0x00, 0x11, 0x08, 0x02, 0x58, 0x03, 0x20, 0x03]);
        assert_eq!(sniff(&jpeg), Some(("image/jpeg", Some((800, 600)))));

        let mut webp = b"RIFF\0\0\0\0WEBPVP8X".to_vec();
        webp.extend([0; 8]);
        webp.extend([0xff, 0x04, 0x00, 0x7f, 0x02, 0x00]); // 1280 x 640
        assert_eq!(sniff(&webp), Some(("image/webp", Some((1280, 640)))));
    }

    #[test]
    fn leaves_out_what_a_provider_would_reject() {
        assert!(check(&b64(&png(1280, 9000)))
            .unwrap_err()
            .contains("1280x9000"));
        assert!(check(&b64(b"hello")).unwrap_err().contains("not a PNG"));
        assert!(check("%%%").unwrap_err().contains("base64"));
        assert!(check(&"A".repeat(MAX_IMAGE_BASE64 + 4))
            .unwrap_err()
            .contains("limit"));
        let mut jpeg_without_sof = vec![0xff, 0xd8];
        jpeg_without_sof.extend([0; 16]);
        assert!(check(&b64(&jpeg_without_sof)).unwrap_err().contains("size"));
    }
}
