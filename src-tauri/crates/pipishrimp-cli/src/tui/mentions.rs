//! `@path` in a chat message attaches that file (or a folder listing) to what the model gets, so
//! "explain @src/main.rs" needs no read_file round trip. Only a word that starts with `@` and
//! names something that exists counts: `user@example.com` and `@someone` stay plain text.

use std::path::{Path, PathBuf};

/// Most characters attached per file (the start is kept).
pub const MAX_FILE_CHARS: usize = 40_000;
/// Most mentions attached per message.
pub const MAX_MENTIONS: usize = 10;
/// Largest image attached (bigger ones are refused with a note).
pub const MAX_IMAGE_BYTES: u64 = 2_600_000;

/// The image type of a path by its extension, if it is one models read.
pub fn image_mime(path: &Path) -> Option<&'static str> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

/// An image file as a message attachment.
pub fn load_image(path: &Path) -> Result<pipishrimp_protocol::ToolImage, String> {
    use base64::Engine;
    let mime = image_mime(path)
        .ok_or_else(|| format!("{}: not an image (png, jpg, gif or webp)", path.display()))?;
    let meta = std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{}: not a regular file", path.display()));
    }
    if meta.len() > MAX_IMAGE_BYTES {
        // Rounded up, so a file just over never reads as the limit itself.
        return Err(format!(
            "{}: {:.1} MB is over the {:.1} MB limit; scale it down",
            path.display(),
            (meta.len() as f64 / 100_000.0).ceil() / 10.0,
            MAX_IMAGE_BYTES as f64 / 1_000_000.0
        ));
    }
    let _ = mime;
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    // The same checks as tool images: real type from the bytes, size, pixel limits.
    pipishrimp_runtime::tool_image::check(&base64::engine::general_purpose::STANDARD.encode(bytes))
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// The images mentioned in one message.
pub struct Images {
    pub loaded: Vec<pipishrimp_protocol::ToolImage>,
    /// `(mention, why)` for each image that was refused.
    pub refused: Vec<(String, String)>,
}

/// The images mentioned in `text` (`@shot.png`), loaded.
pub fn images(text: &str, cwd: &Path) -> Images {
    let mut out = Images {
        loaded: Vec::new(),
        refused: Vec::new(),
    };
    for (raw, path) in mentioned(text, cwd) {
        if image_mime(&path).is_none() {
            continue;
        }
        match load_image(&path) {
            Ok(img) => out.loaded.push(img),
            Err(e) => {
                let why = e
                    .strip_prefix(&format!("{}: ", path.display()))
                    .unwrap_or(&e);
                out.refused.push((raw, why.to_string()));
            }
        }
    }
    out
}

/// What the mentions of `text` add to a turn.
pub struct Turn {
    /// The names that are attached, for the transcript (refused images are not).
    pub attached: Vec<String>,
    /// To append to the prompt: file contents, and which images the model did not get.
    pub prompt_suffix: String,
    pub images: Images,
}

pub fn for_turn(text: &str, cwd: &Path) -> Turn {
    let images = images(text, cwd);
    let attached = mentioned(text, cwd)
        .into_iter()
        .map(|(raw, _)| raw)
        .filter(|raw| !images.refused.iter().any(|(r, _)| r == raw))
        .collect();
    let mut prompt_suffix = attachments(text, cwd);
    for (raw, why) in &images.refused {
        prompt_suffix.push_str(&format!("\n\n(image {raw} was not attached: {why})"));
    }
    Turn {
        attached,
        prompt_suffix,
        images,
    }
}

/// The paths mentioned in `text` that exist under (or relative to) `cwd`, in order, once each.
pub fn mentioned(text: &str, cwd: &Path) -> Vec<(String, PathBuf)> {
    let mut out: Vec<(String, PathBuf)> = Vec::new();
    for word in text.split_whitespace() {
        let Some(raw) = word.strip_prefix('@') else {
            continue;
        };
        // The whole word first (a name may hold full-width characters), then up to the first
        // full-width punctuation: Chinese text has no space after it.
        let cut = word[1..]
            .split([
                '，', '。', '；', '：', '！', '？', '、', '）', '」', '』', '】', '》', '”', '’',
            ])
            .next()
            .unwrap_or_default();
        let found = [raw, cut].into_iter().find_map(|w| {
            let w = trim_ascii_tail(w);
            existing(w, cwd).map(|p| (w, p))
        });
        let Some((raw, path)) = found else {
            continue;
        };
        if out.iter().any(|(r, _)| r == raw) {
            continue;
        }
        out.push((raw.to_string(), path));
        if out.len() == MAX_MENTIONS {
            break;
        }
    }
    out
}

fn trim_ascii_tail(word: &str) -> &str {
    word.trim_end_matches([',', '.', ';', ':', ')', '!', '?', '"', '\''])
}

fn existing(raw: &str, cwd: &Path) -> Option<PathBuf> {
    if raw.is_empty() {
        return None;
    }
    let path = match raw.strip_prefix("~/") {
        Some(rest) => dirs::home_dir()?.join(rest),
        None => cwd.join(raw),
    };
    path.exists().then_some(path)
}

/// The message with the mentioned files' contents appended.
pub fn expand(text: &str, cwd: &Path) -> String {
    format!("{text}{}", attachments(text, cwd))
}

/// The blocks to append for the mentions in `text` (empty when there are none). Only regular
/// files are read, and never more than a few times [`MAX_FILE_CHARS`]; unreadable or binary
/// files are noted, not attached.
pub fn attachments(text: &str, cwd: &Path) -> String {
    let found = mentioned(text, cwd);
    let mut out = String::new();
    for (raw, path) in found {
        if image_mime(&path).is_some() {
            continue; // sent as an image, not as text
        }
        let name = raw.replace('"', "'");
        if path.is_dir() {
            let mut names: Vec<String> = std::fs::read_dir(&path)
                .map(|rd| {
                    rd.flatten()
                        .map(|e| {
                            let n = e.file_name().to_string_lossy().into_owned();
                            if e.path().is_dir() {
                                format!("{n}/")
                            } else {
                                n
                            }
                        })
                        .collect()
                })
                .unwrap_or_default();
            names.sort();
            let more = names.len().saturating_sub(200);
            names.truncate(200);
            let mut listing = names.join("\n");
            if more > 0 {
                listing.push_str(&format!("\n... and {more} more"));
            }
            out.push_str(&format!(
                "\n\n<folder path=\"{name}\">\n{listing}\n</folder>"
            ));
            continue;
        }
        let read = match std::fs::metadata(&path) {
            Ok(m) if !m.is_file() => Err(std::io::Error::other("not a regular file")),
            Ok(_) => std::fs::File::open(&path).and_then(|f| {
                use std::io::Read;
                let mut buf = Vec::new();
                f.take((MAX_FILE_CHARS * 4 + 1) as u64)
                    .read_to_end(&mut buf)?;
                Ok(buf)
            }),
            Err(e) => Err(e),
        };
        match read {
            Ok(bytes) if bytes.contains(&0) => {
                out.push_str(&format!(
                    "\n\n<file path=\"{name}\">(binary file, not attached)</file>"
                ));
            }
            Ok(bytes) => {
                let text = String::from_utf8_lossy(&bytes);
                let n = text.chars().count();
                let (body, note) = if n > MAX_FILE_CHARS {
                    (
                        text.chars().take(MAX_FILE_CHARS).collect::<String>(),
                        format!(
                            "\n... [{} more characters: read_file with offset/limit for the rest]",
                            n - MAX_FILE_CHARS
                        ),
                    )
                } else {
                    (text.into_owned(), String::new())
                };
                out.push_str(&format!(
                    "\n\n<file path=\"{name}\">\n{}{note}\n</file>",
                    body.trim_end()
                ));
            }
            Err(e) => {
                out.push_str(&format!(
                    "\n\n<file path=\"{name}\">(could not read: {e})</file>"
                ));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_files_and_folders_are_attached_others_stay_text() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("src")).unwrap();
        std::fs::write(d.path().join("src/main.rs"), "fn main() {}\n").unwrap();
        let t = "explain @src/main.rs, and mail me@example.com or ping @someone about @src";
        let out = expand(t, d.path());
        assert!(out.starts_with(t));
        assert!(
            out.contains("<file path=\"src/main.rs\">\nfn main() {}\n</file>"),
            "{out}"
        );
        assert!(
            out.contains("<folder path=\"src\">\nmain.rs\n</folder>"),
            "{out}"
        );
        assert!(
            !out.contains("someone\">") && !out.contains("example.com\">"),
            "{out}"
        );
        assert_eq!(expand("no mentions here", d.path()), "no mentions here");
    }

    #[test]
    fn full_width_punctuation_ends_a_mention() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("main.rs"), "").unwrap();
        std::fs::write(d.path().join("注，一.txt"), "").unwrap();
        let names = |t: &str| -> Vec<String> {
            mentioned(t, d.path()).into_iter().map(|(r, _)| r).collect()
        };
        for t in [
            "看一下 @main.rs，解释这个函数",
            "解释 @main.rs。",
            "（见 @main.rs）。",
            "@main.rs)。 @main.rs",
        ] {
            assert_eq!(names(t), ["main.rs"], "{t}");
        }
        // A real name with full-width punctuation is kept whole.
        assert_eq!(names("@注，一.txt"), ["注，一.txt"]);
    }

    #[test]
    fn duplicates_large_and_binary_files() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("big.txt"), "x".repeat(MAX_FILE_CHARS + 10)).unwrap();
        std::fs::write(d.path().join("img.bin"), [0u8, 1, 2]).unwrap();
        let out = expand("@big.txt @big.txt @img.bin", d.path());
        assert_eq!(out.matches("<file path=\"big.txt\">").count(), 1);
        assert!(
            out.contains("[10 more characters"),
            "{}",
            &out[out.len() - 200..]
        );
        assert!(out.contains("<file path=\"img.bin\">(binary file, not attached)</file>"));
    }

    #[cfg(unix)]
    #[test]
    fn special_files_are_not_read() {
        let d = tempfile::tempdir().unwrap();
        let out = attachments("@/dev/zero", d.path());
        assert!(out.contains("could not read: not a regular file"), "{out}");
        assert_eq!(attachments("nothing here", d.path()), "");
    }

    #[test]
    fn image_mentions_become_images_not_text() {
        let d = tempfile::tempdir().unwrap();
        use base64::Engine;
        let png = base64::engine::general_purpose::STANDARD
            .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==")
            .unwrap();
        std::fs::write(d.path().join("shot.png"), png).unwrap();
        let found = images("look at @shot.png please", d.path());
        assert_eq!(found.loaded.len(), 1);
        assert_eq!(found.loaded[0].mime_type, "image/png");
        assert!(found.refused.is_empty());
        assert_eq!(
            attachments("look at @shot.png", d.path()),
            "",
            "not attached as text"
        );
    }

    #[test]
    fn a_refused_image_is_not_called_attached_and_the_model_is_told() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(
            d.path().join("huge.png"),
            vec![0u8; MAX_IMAGE_BYTES as usize + 1],
        )
        .unwrap();
        std::fs::write(d.path().join("a.txt"), "hello").unwrap();
        let turn = for_turn("compare @huge.png with @a.txt", d.path());
        assert_eq!(turn.attached, ["a.txt"]);
        assert!(turn.images.loaded.is_empty());
        assert_eq!(
            turn.images.refused,
            [(
                "huge.png".to_string(),
                "2.7 MB is over the 2.6 MB limit; scale it down".to_string()
            )]
        );
        assert!(
            turn.prompt_suffix.ends_with(
                "(image huge.png was not attached: 2.7 MB is over the 2.6 MB limit; scale it down)"
            ),
            "{}",
            turn.prompt_suffix
        );
    }
}
