// Copyright (C) 2026 The TTFM Project Contributors
// See the CONTRIBUTORS file at the top-level directory of this distribution
// for a list of copyright holders.
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU General Public License for more details.
//
// You should have received a copy of the GNU General Public License
// along with this program. If not, see <https://www.gnu.org/licenses/>.

use anyhow::{bail, Context, Result};
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

/// Maximum decompressed / plaintext bytes loaded for `itemdata:` (16 MiB).
pub const MAX_ITEMDATA_BYTES: usize = 16 * 1024 * 1024;

const DETECT_BUF_SIZE: usize = 64 * 1024;
const MAX_RESULT_STEM_CHARS: usize = 100;

static TEMP_NONCE: AtomicU64 = AtomicU64::new(0);

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    strum::Display,
    strum::EnumString,
    strum::IntoStaticStr,
)]
#[strum(serialize_all = "snake_case")]
pub enum ItemfileType {
    Text,
    Gztext,
    Binary,
}

impl ItemfileType {
    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

/// Streams the whole file to check for NUL bytes or invalid UTF-8.
/// Empty (0-byte) files are classified as `ItemfileType::Text`.
pub fn detect_itemfile_type(path: &Path) -> Result<ItemfileType> {
    let mut file = File::open(path).with_context(|| {
        format!("failed to open itemfile {}", path.display())
    })?;
    let mut buf = [0u8; DETECT_BUF_SIZE];
    let mut pending = Vec::<u8>::new();

    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        let chunk = &buf[..n];
        if chunk.contains(&0) {
            return Ok(ItemfileType::Binary);
        }
        pending.extend_from_slice(chunk);
        match std::str::from_utf8(&pending) {
            Ok(_) => pending.clear(),
            Err(e) => {
                if e.error_len().is_some() {
                    return Ok(ItemfileType::Binary);
                }
                let valid = e.valid_up_to();
                pending.drain(..valid);
            }
        }
    }

    if !pending.is_empty() {
        return Ok(ItemfileType::Binary);
    }
    Ok(ItemfileType::Text)
}

/// Reads UTF-8 text from an `Itemfile`, bounding read/decompressed bytes.
pub fn read_itemdata(
    path: &Path,
    is_gz: bool,
    max_bytes: usize,
) -> Result<String> {
    let file = File::open(path).with_context(|| {
        format!("failed to open itemfile {}", path.display())
    })?;
    let limit = (max_bytes as u64).saturating_add(1);
    let mut bytes = Vec::new();
    if is_gz {
        let decoder = GzDecoder::new(file);
        decoder
            .take(limit)
            .read_to_end(&mut bytes)
            .with_context(|| {
                format!("failed to decompress gztext {}", path.display())
            })?;
    } else {
        file.take(limit).read_to_end(&mut bytes).with_context(|| {
            format!("failed to read itemfile {}", path.display())
        })?;
    }
    if bytes.len() > max_bytes {
        bail!(
            "itemdata exceeds size limit ({} bytes): {}",
            max_bytes,
            path.display()
        );
    }
    String::from_utf8(bytes).with_context(|| {
        format!("itemfile is not valid UTF-8: {}", path.display())
    })
}

/// Ensures UTF-8 `itemdata` does not exceed `MAX_ITEMDATA_BYTES`.
pub fn ensure_itemdata_size(data: &str) -> Result<()> {
    if data.len() > MAX_ITEMDATA_BYTES {
        bail!(
            "itemdata exceeds size limit ({} bytes, got {})",
            MAX_ITEMDATA_BYTES,
            data.len()
        );
    }
    Ok(())
}

/// Ensures UTF-8 `itemdata` does not exceed `MAX_ITEMDATA_BYTES`
/// and contains no NUL bytes (which would reclassify `text` as `binary`).
pub fn validate_itemdata_content(data: &str) -> Result<()> {
    ensure_itemdata_size(data)?;
    if data.as_bytes().contains(&0) {
        bail!("itemdata cannot contain NUL bytes");
    }
    Ok(())
}

/// Compresses UTF-8 text with gzip after validating `itemdata`.
pub fn compress_gz(data: &str) -> Result<Vec<u8>> {
    validate_itemdata_content(data)?;
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(data.as_bytes())?;
    Ok(encoder.finish()?)
}

/// Returns `<itemfile_root>` for a slot file `<itemfile_root>/<id>/<filename>`.
pub fn itemfile_root_for_slot(slot_file: &Path) -> Option<&Path> {
    slot_file.parent()?.parent()
}

/// Writes `data` atomically via a temp file directly under `itemfile_root`
/// (outside the `$item_id/` slot) and renames it over `slot_file`.
pub fn write_itemdata_atomic(
    itemfile_root: &Path,
    slot_file: &Path,
    data: &str,
    gz: bool,
) -> Result<()> {
    validate_itemdata_content(data)?;
    let bytes = if gz {
        compress_gz(data)?
    } else {
        data.as_bytes().to_vec()
    };
    write_bytes_atomic(itemfile_root, slot_file, &bytes)
}

/// Writes raw bytes atomically via a temp file directly under `itemfile_root`.
pub fn write_bytes_atomic(
    itemfile_root: &Path,
    slot_file: &Path,
    bytes: &[u8],
) -> Result<()> {
    fs::create_dir_all(itemfile_root)?;
    if let Some(slot_dir) = slot_file.parent() {
        fs::create_dir_all(slot_dir)?;
    }
    let nonce = TEMP_NONCE.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(".tmp_itemdata_{}_{}", std::process::id(), nonce);
    let tmp_path = itemfile_root.join(tmp_name);

    let write_res = (|| -> Result<()> {
        let mut f = File::create(&tmp_path)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    if let Err(e) = fs::rename(&tmp_path, slot_file) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e).with_context(|| {
            format!("failed to replace itemfile {}", slot_file.display())
        });
    }
    Ok(())
}

/// Converts an `Itemfile` between `text` and `gztext` atomically,
/// keeping its slot filename unchanged.
pub fn convert_itemfile_type_atomic(
    itemfile_root: &Path,
    slot_file: &Path,
    to_gz: bool,
) -> Result<()> {
    let text = read_itemdata(slot_file, !to_gz, MAX_ITEMDATA_BYTES)?;
    write_itemdata_atomic(itemfile_root, slot_file, &text, to_gz)
}

/// Produces a safe `.txt.gz` filename for a saved Projection/Nest/calc result.
pub fn sanitize_result_filename(query: &str) -> String {
    let cleaned: String = query
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('_');
    let mut end = 0;
    for (idx, ch) in trimmed.char_indices() {
        let next = idx + ch.len_utf8();
        if next > MAX_RESULT_STEM_CHARS {
            break;
        }
        end = next;
    }
    let stem = &trimmed[..end];
    let stem = if stem.is_empty() {
        "result"
    } else {
        stem.trim()
    };
    format!("{stem}.txt.gz")
}

/// Escapes `text` for use inside double quotes in an EditQuery `itemdata:"..."`
/// so glob metacharacters and capture braces are treated as literals.
pub fn escape_itemdata_literal(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '\\' | '"' | '*' | '?' | '[' | ']' | '{' | '}') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Reversibly escapes `itemdata` values for single-line `--short` output.
pub fn escape_short_value(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\\' => out.push_str(r"\\"),
            '\n' => out.push_str(r"\n"),
            '\r' => out.push_str(r"\r"),
            '\t' => out.push_str(r"\t"),
            _ => out.push(c),
        }
    }
    out
}

/// Converts backslash-escaped glob metacharacters into `glob::Pattern`
/// literals because the `glob` crate does not interpret `\` as an escape
/// character. Handles `[...]` character classes and strips `\` before
/// non-metacharacters consistently with `glob_capture::lex`.
fn normalize_glob_escapes(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len());
    let mut chars = pattern.chars().peekable();
    let mut in_class = false;
    let mut class_start = 0usize;
    let mut class_content_start = 0usize;
    while let Some(c) = chars.next() {
        if in_class {
            match c {
                '\\' => {
                    if let Some(next) = chars.next() {
                        if next == ']' {
                            // `glob::Pattern` treats `]` as literal only right
                            // after `[` or `[!`.
                            out.insert(class_content_start, ']');
                        } else {
                            out.push(next);
                        }
                    } else {
                        out.push('\\');
                    }
                }
                ']' if out.len() > class_content_start => {
                    out.push(']');
                    in_class = false;
                }
                '!' if out.len() == class_start + 1 => {
                    out.push('!');
                    class_content_start = out.len();
                }
                _ => out.push(c),
            }
        } else {
            match c {
                '\\' => match chars.next() {
                    Some('*') => out.push_str("[*]"),
                    Some('?') => out.push_str("[?]"),
                    Some('[') => out.push_str("[[]"),
                    Some(']') => out.push_str("[]]"),
                    Some('\\') => out.push('\\'),
                    Some(other) => out.push(other),
                    None => out.push('\\'),
                },
                '[' => {
                    class_start = out.len();
                    out.push('[');
                    class_content_start = out.len();
                    in_class = true;
                }
                _ => out.push(c),
            }
        }
    }
    out
}

/// Validates glob syntax for an `itemdata:` pattern.
pub(crate) fn validate_itemdata_pattern(pattern: &str) -> Result<()> {
    if pattern.is_empty()
        || pattern.bytes().all(|b| b == b'*')
        || !crate::util::is_glob_pattern(pattern)
    {
        return Ok(());
    }
    let candidate = if pattern.contains('\\') {
        std::borrow::Cow::Owned(normalize_glob_escapes(pattern))
    } else {
        std::borrow::Cow::Borrowed(pattern)
    };
    glob::Pattern::new(&candidate).map_err(|e| {
        anyhow::anyhow!("invalid glob pattern {:?}: {}", pattern, e)
    })?;
    Ok(())
}

/// Checks if `text` matches a glob pattern (or exact string if no wildcards).
/// Empty body `""` does NOT match `itemdata:*` (or `**`, etc.).
/// Empty pattern `""` matches only an empty body `""`.
pub(crate) fn matches_itemdata_pattern(
    pattern: &str,
    text: &str,
) -> Result<bool> {
    if pattern.is_empty() {
        return Ok(text.is_empty());
    }
    if pattern.bytes().all(|b| b == b'*') {
        return Ok(!text.is_empty());
    }
    if !crate::util::is_glob_pattern(pattern) {
        return Ok(text == pattern);
    }
    let candidate = if pattern.contains('\\') {
        std::borrow::Cow::Owned(normalize_glob_escapes(pattern))
    } else {
        std::borrow::Cow::Borrowed(pattern)
    };
    let pat = glob::Pattern::new(&candidate).map_err(|e| {
        anyhow::anyhow!("invalid glob pattern {:?}: {}", pattern, e)
    })?;
    Ok(pat.matches(text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn detect_classifies_empty_utf8_nul_and_invalid_utf8() {
        let dir = tempdir().unwrap();
        let write = |name: &str, bytes: &[u8]| {
            let p = dir.path().join(name);
            fs::write(&p, bytes).unwrap();
            p
        };
        assert_eq!(
            detect_itemfile_type(&write("empty", b"")).unwrap(),
            ItemfileType::Text
        );
        assert_eq!(
            detect_itemfile_type(&write("utf8", "こんにちは\n".as_bytes()))
                .unwrap(),
            ItemfileType::Text
        );
        // Multi-byte UTF-8 straddling the chunk boundary.
        let mut boundary = vec![b'a'; DETECT_BUF_SIZE - 1];
        boundary.extend_from_slice("あ".as_bytes());
        assert_eq!(
            detect_itemfile_type(&write("boundary", &boundary)).unwrap(),
            ItemfileType::Text
        );
        assert_eq!(
            detect_itemfile_type(&write("nul", b"abc\0def")).unwrap(),
            ItemfileType::Binary
        );
        assert_eq!(
            detect_itemfile_type(&write("bad", &[0xff, 0xfe])).unwrap(),
            ItemfileType::Binary
        );
    }

    #[test]
    fn read_write_and_convert_roundtrip_atomically() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("itemfile");
        let slot = root.join("123").join("note.txt");
        write_itemdata_atomic(&root, &slot, "hello\n世界", false).unwrap();
        assert_eq!(
            read_itemdata(&slot, false, MAX_ITEMDATA_BYTES).unwrap(),
            "hello\n世界"
        );
        // No leftover temp files directly under itemfile_root.
        let root_files: Vec<_> = fs::read_dir(&root)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().is_file())
            .collect();
        assert!(root_files.is_empty());

        convert_itemfile_type_atomic(&root, &slot, true).unwrap();
        assert_eq!(
            read_itemdata(&slot, true, MAX_ITEMDATA_BYTES).unwrap(),
            "hello\n世界"
        );
        assert!(read_itemdata(&slot, false, MAX_ITEMDATA_BYTES).is_err());

        convert_itemfile_type_atomic(&root, &slot, false).unwrap();
        assert_eq!(
            read_itemdata(&slot, false, MAX_ITEMDATA_BYTES).unwrap(),
            "hello\n世界"
        );

        // Empty gztext round-trips cleanly.
        write_itemdata_atomic(&root, &slot, "", true).unwrap();
        assert_eq!(fs::metadata(&slot).unwrap().len() > 0, true);
        assert_eq!(read_itemdata(&slot, true, MAX_ITEMDATA_BYTES).unwrap(), "");
    }

    #[test]
    fn read_itemdata_enforces_size_limit() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("itemfile");
        let slot = root.join("1").join("big.txt");
        write_itemdata_atomic(&root, &slot, "abcdef", true).unwrap();
        assert!(read_itemdata(&slot, true, 5).is_err());
        assert_eq!(read_itemdata(&slot, true, 6).unwrap(), "abcdef");
    }

    #[test]
    fn sanitize_result_filename_strips_slashes_and_caps_length() {
        assert_eq!(
            sanitize_result_filename("project:/a/b:c"),
            "project__a_b_c.txt.gz"
        );
        assert_eq!(sanitize_result_filename("///"), "result.txt.gz");
        let long = "あ".repeat(200);
        let out = sanitize_result_filename(&long);
        assert!(out.ends_with(".txt.gz"));
        assert!(out.len() <= MAX_RESULT_STEM_CHARS + 7);
    }

    #[test]
    fn write_size_limit_rejects_oversized_itemdata() {
        let big = "a".repeat(MAX_ITEMDATA_BYTES + 1);
        assert!(ensure_itemdata_size(&big).is_err());
        assert!(compress_gz(&big).is_err());
    }

    #[test]
    fn escape_itemdata_literal_escapes_globs_braces_and_quotes() {
        assert_eq!(
            escape_itemdata_literal(r#"a*b?c[1]{2}"d\e"#),
            r#"a\*b\?c\[1\]\{2\}\"d\\e"#
        );
    }

    #[test]
    fn validate_itemdata_content_rejects_nul_bytes() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("itemfile");
        let slot = root.join("1").join("nul.txt");
        let data = "abc\0def";
        assert!(validate_itemdata_content(data).is_err());
        assert!(compress_gz(data).is_err());
        assert!(write_itemdata_atomic(&root, &slot, data, false).is_err());
        assert!(write_itemdata_atomic(&root, &slot, data, true).is_err());
    }

    #[test]
    fn validate_itemdata_pattern_checks_glob_syntax() {
        assert!(validate_itemdata_pattern("").is_ok());
        assert!(validate_itemdata_pattern("*").is_ok());
        assert!(validate_itemdata_pattern("*TODO*").is_ok());
        assert!(validate_itemdata_pattern(r#"a\*b\?"#).is_ok());
        assert!(validate_itemdata_pattern(r#"\[literal\]"#).is_ok());
        assert!(validate_itemdata_pattern("[abc").is_err());
    }

    #[test]
    fn matches_itemdata_pattern_handles_empty_escapes_and_globs() {
        assert!(matches_itemdata_pattern("", "").unwrap());
        assert!(!matches_itemdata_pattern("", "abc").unwrap());
        assert!(!matches_itemdata_pattern("*", "").unwrap());
        assert!(!matches_itemdata_pattern("**", "").unwrap());
        assert!(matches_itemdata_pattern("*", "abc").unwrap());
        assert!(matches_itemdata_pattern("*TODO*", "gzipped TODO").unwrap());
        assert!(!matches_itemdata_pattern("*TODO*", "hello").unwrap());
        assert!(matches_itemdata_pattern(r#"a\*b"#, "a*b").unwrap());
        assert!(!matches_itemdata_pattern(r#"a\*b"#, "axxxb").unwrap());
        assert!(matches_itemdata_pattern(r#"\[a\]"#, "[a]").unwrap());
        assert!(matches_itemdata_pattern("[abc", "a").is_err());
        assert!(!matches_itemdata_pattern(r#"a\\b"#, r#"a\b"#).unwrap());
        assert!(matches_itemdata_pattern(r#"a\\b"#, r#"a\\b"#).unwrap());
        assert!(matches_itemdata_pattern(r#"[a\]b]*"#, "]x").unwrap());
        assert!(matches_itemdata_pattern(r#"[a\]b]*"#, "ax").unwrap());
        assert!(matches_itemdata_pattern(r#"[\*]*"#, "*x").unwrap());
        assert!(!matches_itemdata_pattern(r#"[\*]*"#, "ax").unwrap());
        assert!(matches_itemdata_pattern(r#"\a*"#, "abc").unwrap());
    }

    #[test]
    fn escape_short_value_is_reversible_for_multiline_and_special_chars() {
        assert_eq!(escape_short_value(""), "");
        assert_eq!(escape_short_value("plain"), "plain");
        assert_eq!(escape_short_value("a\nb"), r#"a\nb"#);
        assert_eq!(escape_short_value(r#"a\nb"#), r#"a\\nb"#);
        assert_eq!(escape_short_value("a\r\nb\tc"), r#"a\r\nb\tc"#);
        assert_eq!(escape_short_value("日本語\n二行目"), r#"日本語\n二行目"#);
    }
}
