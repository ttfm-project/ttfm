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
use flate2::read::MultiGzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// Maximum decompressed / plaintext bytes loaded for `itemdata:` (16 MiB).
pub const MAX_ITEMDATA_BYTES: usize = 16 * 1024 * 1024;

const DETECT_BUF_SIZE: usize = 64 * 1024;
const MAX_RESULT_STEM_CHARS: usize = 100;
const PREVIEW_CHARS: usize = 20;
pub(crate) const TEMP_PREFIX: &str = ".tmp_itemdata_";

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

const GZ_ENDING: &str = ".gz";
const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];

/// Streams all of `reader` and rejects NUL bytes and invalid UTF-8.
fn is_text(mut reader: impl Read) -> std::io::Result<bool> {
    let mut buf = [0u8; DETECT_BUF_SIZE];
    let mut pending = Vec::<u8>::new();
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            return Ok(pending.is_empty());
        }
        let chunk = &buf[..n];
        if chunk.contains(&0) {
            return Ok(false);
        }
        pending.extend_from_slice(chunk);
        match std::str::from_utf8(&pending) {
            Ok(_) => pending.clear(),
            Err(e) if e.error_len().is_some() => return Ok(false),
            Err(e) => {
                pending.drain(..e.valid_up_to());
            }
        }
    }
}

fn open_itemfile(path: &Path) -> Result<File> {
    File::open(path)
        .with_context(|| format!("failed to open itemfile {}", path.display()))
}

/// Tells `text` from `binary`; a gzip file is always `binary` here.
/// Empty (0-byte) files are classified as `ItemfileType::Text`.
pub fn detect_itemfile_type(path: &Path) -> Result<ItemfileType> {
    Ok(match is_text(open_itemfile(path)?)? {
        true => ItemfileType::Text,
        false => ItemfileType::Binary,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DataBody {
    Bytes(Arc<[u8]>),
    File(PathBuf),
}

impl From<Vec<u8>> for DataBody {
    fn from(bytes: Vec<u8>) -> Self {
        Self::Bytes(bytes.into())
    }
}

impl DataBody {
    pub fn open(&self) -> Result<Box<dyn Read + '_>> {
        Ok(match self {
            Self::Bytes(bytes) => Box::new(&bytes[..]),
            Self::File(path) => {
                Box::new(File::open(path).with_context(|| {
                    format!("failed to open {}", path.display())
                })?)
            }
        })
    }

    pub fn size(&self) -> Result<u64> {
        Ok(match self {
            Self::Bytes(bytes) => bytes.len() as u64,
            Self::File(path) => fs::metadata(path)?.len(),
        })
    }

    fn is_gzip(&self) -> Result<bool> {
        let mut head = Vec::new();
        self.open()?
            .take(GZIP_MAGIC.len() as u64)
            .read_to_end(&mut head)?;
        Ok(head == GZIP_MAGIC)
    }

    pub fn same_as(&self, file: &Path) -> Result<bool> {
        let other = Self::File(file.to_path_buf());
        Ok(self.size()? == other.size()?
            && same_bytes(self.open()?, other.open()?)?)
    }
}

fn same_bytes(left: impl Read, right: impl Read) -> std::io::Result<bool> {
    let (mut a, mut b) = (BufReader::new(left), BufReader::new(right));
    loop {
        let (left, right) = (a.fill_buf()?, b.fill_buf()?);
        let n = left.len().min(right.len());
        if left[..n] != right[..n] {
            return Ok(false);
        }
        if n == 0 {
            return Ok(left.len() == right.len());
        }
        a.consume(n);
        b.consume(n);
    }
}

fn is_broken_gzip(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        ErrorKind::InvalidInput
            | ErrorKind::InvalidData
            | ErrorKind::UnexpectedEof
    )
}

/// Classifies contents, telling a gzip that expands to text as `gztext`.
pub fn classify(body: &DataBody) -> Result<ItemfileType> {
    if !body.is_gzip()? {
        return Ok(match is_text(body.open()?)? {
            true => ItemfileType::Text,
            false => ItemfileType::Binary,
        });
    }
    match is_text(MultiGzDecoder::new(body.open()?)) {
        Ok(true) => Ok(ItemfileType::Gztext),
        Ok(false) => Ok(ItemfileType::Binary),
        Err(e) if is_broken_gzip(&e) => Ok(ItemfileType::Binary),
        Err(e) => Err(e.into()),
    }
}

/// How bytes change on the way to their destination.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Recode {
    #[default]
    Keep,
    Compress,
    Expand,
}

impl Recode {
    /// `None` when `content` cannot be stored as `to`.
    pub fn between(content: ItemfileType, to: ItemfileType) -> Option<Self> {
        use ItemfileType::{Binary, Gztext, Text};
        match (content, to) {
            (_, Binary) | (Text, Text) | (Gztext, Gztext) => Some(Self::Keep),
            (Text, Gztext) => Some(Self::Compress),
            (Gztext, Text) => Some(Self::Expand),
            (Binary, Text | Gztext) => None,
        }
    }
}

/// Text is compressed unless a type is asked for.
pub fn default_type(content: ItemfileType) -> ItemfileType {
    match content {
        ItemfileType::Binary => ItemfileType::Binary,
        ItemfileType::Text | ItemfileType::Gztext => ItemfileType::Gztext,
    }
}

/// Decides how an `Itemfile` leaves for a regular file at `to`.
pub fn recode_for_path(
    body: &DataBody,
    itemfile_type: ItemfileType,
    to: &Path,
) -> Result<Recode> {
    let is_gztext = itemfile_type == ItemfileType::Gztext;
    let is_gz_path = split_gz(&to.to_string_lossy()).is_some();
    Ok(match (is_gz_path, is_gztext) {
        (true, false) if !body.is_gzip()? => Recode::Compress,
        (false, true) => Recode::Expand,
        _ => Recode::Keep,
    })
}

fn split_gz(name: &str) -> Option<&str> {
    let at = name.len().checked_sub(GZ_ENDING.len())?;
    let ending = name.get(at..)?;
    ending
        .eq_ignore_ascii_case(GZ_ENDING)
        .then_some(&name[..at])
}

pub fn without_gz(name: &str) -> &str {
    split_gz(name).filter(|n| !n.is_empty()).unwrap_or(name)
}

/// The name an `Itemfile` of `itemfile_type` gets for `name`.
pub fn stored_filename(name: &str, itemfile_type: ItemfileType) -> String {
    match itemfile_type {
        ItemfileType::Gztext if split_gz(name).is_none() => {
            format!("{name}{GZ_ENDING}")
        }
        ItemfileType::Text => without_gz(name).to_string(),
        _ => name.to_string(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DataWrite {
    pub body: DataBody,
    pub recode: Recode,
    pub permissions_of: Option<PathBuf>,
}

impl DataWrite {
    /// Moves the bytes of `from` elsewhere together with its permissions.
    pub fn copy_of(from: &Path, recode: Recode) -> Self {
        Self {
            body: DataBody::File(from.to_path_buf()),
            recode,
            permissions_of: Some(from.to_path_buf()),
        }
    }

    fn write_to(&self, out: &mut impl Write) -> Result<()> {
        let input = self.body.open()?;
        match self.recode {
            Recode::Keep => {
                std::io::copy(&mut BufReader::new(input), out)?;
            }
            Recode::Compress => {
                let mut encoder = GzEncoder::new(out, Compression::default());
                std::io::copy(&mut BufReader::new(input), &mut encoder)?;
                encoder.finish()?;
            }
            Recode::Expand => {
                std::io::copy(&mut MultiGzDecoder::new(input), out)
                    .context("failed to decompress gztext")?;
            }
        }
        Ok(())
    }

    fn fill(&self, mut file: File, path: &Path, sync: bool) -> Result<()> {
        self.write_to(&mut file)?;
        if sync {
            file.sync_all()?;
        }
        if let Some(source) = &self.permissions_of {
            fs::set_permissions(path, fs::metadata(source)?.permissions())?;
        }
        Ok(())
    }

    fn build(&self, to: &Path, sync: bool) -> Result<()> {
        let file = OpenOptions::new().write(true).create_new(true).open(to)?;
        self.fill(file, to, sync).inspect_err(|_| {
            let _ = fs::remove_file(to);
        })
    }

    /// Reads all of the contents once without writing them.
    pub fn check(&self) -> Result<()> {
        self.write_to(&mut std::io::sink())
    }

    /// Whether `file` holds what this write puts there.
    pub fn is_written_to(&self, file: &Path) -> Result<bool> {
        let written = DataBody::File(file.to_path_buf());
        let same = match self.recode {
            Recode::Keep => return self.body.same_as(file),
            Recode::Compress => same_bytes(
                self.body.open()?,
                MultiGzDecoder::new(written.open()?),
            ),
            Recode::Expand => same_bytes(
                MultiGzDecoder::new(self.body.open()?),
                written.open()?,
            ),
        };
        match same {
            Err(e) if is_broken_gzip(&e) => Ok(false),
            same => Ok(same?),
        }
    }

    /// Creates `to`, which must not exist, and leaves nothing on failure.
    pub fn create(&self, to: &Path) -> Result<()> {
        self.build(to, false)
    }

    /// Replaces `slot_file` by `to` in the same slot. The slot never holds two
    /// files: the temporary file is built directly under `itemfile_root`.
    pub fn replace(
        &self,
        itemfile_root: &Path,
        slot_file: &Path,
        to: &Path,
    ) -> Result<()> {
        let nonce = TEMP_NONCE.fetch_add(1, Ordering::Relaxed);
        let tmp = itemfile_root
            .join(format!("{TEMP_PREFIX}{}_{nonce}", std::process::id()));
        self.build(&tmp, true)?;
        let swap = || {
            fs::rename(slot_file, to)?;
            crate::util::rename_over(&tmp, to).inspect_err(|_| {
                let _ = fs::rename(to, slot_file);
            })
        };
        swap()
            .inspect_err(|_| {
                let _ = fs::remove_file(&tmp);
            })
            .with_context(|| {
                format!("failed to replace itemfile {}", slot_file.display())
            })
    }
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
        let decoder = MultiGzDecoder::new(file);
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

/// Reads only the start of an `Itemfile` and renders it on a single line.
pub fn preview_itemdata(
    path: &Path,
    itemfile_type: ItemfileType,
) -> Result<String> {
    let file = open_itemfile(path)?;
    let mut reader: Box<dyn Read> = match itemfile_type {
        ItemfileType::Binary => return Ok("(binary)".to_string()),
        ItemfileType::Text => Box::new(file),
        ItemfileType::Gztext => Box::new(MultiGzDecoder::new(file)),
    };
    let max_bytes = (PREVIEW_CHARS + 1) * char::MAX.len_utf8();
    let mut head = Vec::new();
    reader
        .by_ref()
        .take(max_bytes as u64)
        .read_to_end(&mut head)
        .with_context(|| {
            format!("failed to read itemfile {}", path.display())
        })?;
    let head = String::from_utf8_lossy(&head);
    let mut chars = head.chars();
    let shown: String = chars.by_ref().take(PREVIEW_CHARS).collect();
    let mut out = String::new();
    for c in escape_short_value(&shown).chars() {
        // A terminal would act on raw control characters such as ESC.
        if c.is_control() {
            out.extend(c.escape_unicode());
        } else {
            out.push(c);
        }
    }
    if chars.next().is_some() {
        out.push('…');
    }
    Ok(out)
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

/// Returns `<itemfile_root>` for a slot file `<itemfile_root>/<id>/<filename>`.
pub fn itemfile_root_for_slot(slot_file: &Path) -> Option<&Path> {
    slot_file.parent()?.parent()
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
    fn read_itemdata_enforces_size_limit() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("big.txt.gz");
        fs::write(&file, gz(b"abcdef")).unwrap();
        assert!(read_itemdata(&file, true, 5).is_err());
        assert_eq!(read_itemdata(&file, true, 6).unwrap(), "abcdef");
        assert!(read_itemdata(&file, false, 100).is_err());
        fs::write(&file, [gz(b"one"), gz(b"two")].concat()).unwrap();
        assert_eq!(read_itemdata(&file, true, 6).unwrap(), "onetwo");
    }

    #[test]
    fn a_preview_is_short_and_safe_to_print() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("body");
        let preview = |bytes: &[u8], itemfile_type| {
            fs::write(&path, bytes).unwrap();
            preview_itemdata(&path, itemfile_type)
        };
        let twenty = "あ".repeat(PREVIEW_CHARS);
        let more = format!("{twenty}い");
        for (body, shown) in [
            ("", String::new()),
            ("a\r\n\tb\\", r"a\r\n\tb\\".to_string()),
            ("\x1b[31mred", r"\u{1b}[31mred".to_string()),
            (&twenty, twenty.clone()),
            (&more, format!("{twenty}…")),
            (&more.repeat(1000), format!("{twenty}…")),
        ] {
            let plain = preview(body.as_bytes(), ItemfileType::Text);
            assert_eq!(plain.unwrap(), shown);
            let packed = preview(&gz(body.as_bytes()), ItemfileType::Gztext);
            assert_eq!(packed.unwrap(), shown);
        }
        let binary = preview(&[0, 1, 2], ItemfileType::Binary);
        assert_eq!(binary.unwrap(), "(binary)");
        assert!(preview(b"not gzip", ItemfileType::Gztext).is_err());
        fs::remove_file(&path).unwrap();
        assert!(preview_itemdata(&path, ItemfileType::Text).is_err());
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
    fn itemdata_text_is_limited_in_size_and_has_no_nul() {
        let big = "a".repeat(MAX_ITEMDATA_BYTES + 1);
        assert!(validate_itemdata_content(&big).is_err());
        assert!(validate_itemdata_content("abc\0def").is_err());
        assert!(validate_itemdata_content("abc").is_ok());
    }

    #[test]
    fn escape_itemdata_literal_escapes_globs_braces_and_quotes() {
        assert_eq!(
            escape_itemdata_literal(r#"a*b?c[1]{2}"d\e"#),
            r#"a\*b\?c\[1\]\{2\}\"d\\e"#
        );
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

    fn gz(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn contents_are_classified_through_gzip() {
        use ItemfileType::*;
        let mut truncated = gz(&vec![b'a'; 4096]);
        truncated.truncate(truncated.len() - 6);
        let two_members = [gz(b"one\n"), gz(b"two\n")].concat();
        let late_binary = [gz(b"one\n"), gz(b"\0")].concat();
        let trailing_garbage = [gz(b"one\n"), b"junk".to_vec()].concat();
        for (bytes, want) in [
            (b"".to_vec(), Text),
            ("日本語".as_bytes().to_vec(), Text),
            (b"a\0b".to_vec(), Binary),
            (gz(b""), Gztext),
            (gz(b"text"), Gztext),
            (two_members, Gztext),
            (gz(b"a\0b"), Binary),
            (gz(&gz(b"text")), Binary),
            (late_binary, Binary),
            (trailing_garbage, Binary),
            (truncated, Binary),
            (b"\x1f\x8b".to_vec(), Binary),
        ] {
            let body = DataBody::from(bytes.clone());
            assert_eq!(classify(&body).unwrap(), want, "{bytes:02x?}");
        }
    }

    #[test]
    fn the_gz_ending_follows_the_type() {
        use ItemfileType::*;
        for (name, ty, want) in [
            ("a.txt", Gztext, "a.txt.gz"),
            ("a.txt.gz", Gztext, "a.txt.gz"),
            ("A.TXT.GZ", Gztext, "A.TXT.GZ"),
            ("a.txt.gz", Text, "a.txt"),
            ("a.txt", Text, "a.txt"),
            (".gz", Text, ".gz"),
            ("メモ", Gztext, "メモ.gz"),
            ("a.tar.gz", Binary, "a.tar.gz"),
            ("a.png", Binary, "a.png"),
        ] {
            assert_eq!(stored_filename(name, ty), want, "{name} {ty}");
        }
    }

    #[test]
    fn a_path_decides_how_contents_leave() {
        use ItemfileType::*;
        let packed = DataBody::from(gz(b"tar\0"));
        let plain = DataBody::from(b"x".to_vec());
        for (body, ty, to, want) in [
            (&packed, Gztext, "/a.gz", Recode::Keep),
            (&packed, Gztext, "/a.txt", Recode::Expand),
            (&packed, Binary, "/a.gz", Recode::Keep),
            (&packed, Binary, "/a.bin", Recode::Keep),
            (&plain, Text, "/a.gz", Recode::Compress),
            (&plain, Binary, "/a.GZ", Recode::Compress),
            (&plain, Text, "/a.txt", Recode::Keep),
        ] {
            assert_eq!(
                recode_for_path(body, ty, Path::new(to)).unwrap(),
                want,
                "{ty} {to}"
            );
        }
    }

    #[test]
    fn replacing_a_slot_renames_it_and_leaves_one_file() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("itemfile");
        let slot = root.join("5").join("a.txt");
        let write = |body: DataBody, recode| DataWrite {
            body,
            recode,
            permissions_of: None,
        };
        let files = |dir: &Path| {
            let mut names: Vec<String> = fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        };
        fs::create_dir_all(slot.parent().unwrap()).unwrap();
        write(b"old".to_vec().into(), Recode::Keep)
            .create(&slot)
            .unwrap();
        assert!(
            write(b"again".to_vec().into(), Recode::Keep)
                .create(&slot)
                .is_err(),
            "create never overwrites"
        );

        let packed = slot.with_file_name("a.txt.gz");
        write(DataBody::File(slot.clone()), Recode::Compress)
            .replace(&root, &slot, &packed)
            .unwrap();
        assert_eq!(files(slot.parent().unwrap()), ["a.txt.gz"]);
        assert_eq!(files(&root), ["5"]);
        assert_eq!(read_itemdata(&packed, true, 100).unwrap(), "old");

        let broken = b"\x1f\x8b\x08broken".to_vec();
        assert!(write(broken.into(), Recode::Expand)
            .replace(&root, &packed, &slot)
            .is_err());
        assert_eq!(files(slot.parent().unwrap()), ["a.txt.gz"]);
        assert_eq!(files(&root), ["5"], "no temporary file is left");
        assert_eq!(read_itemdata(&packed, true, 100).unwrap(), "old");

        fs::create_dir(&slot).unwrap();
        fs::write(slot.join("blocker"), b"").unwrap();
        assert!(write(b"new".to_vec().into(), Recode::Keep)
            .replace(&root, &packed, &slot)
            .is_err());
        assert_eq!(read_itemdata(&packed, true, 100).unwrap(), "old");
    }

    #[cfg(unix)]
    #[test]
    fn a_write_copies_permissions() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempdir().unwrap();
        let from = dir.path().join("run.sh");
        fs::write(&from, b"echo").unwrap();
        fs::set_permissions(&from, fs::Permissions::from_mode(0o540)).unwrap();
        let to = dir.path().join("run.sh.gz");
        DataWrite {
            body: DataBody::File(from.clone()),
            recode: Recode::Compress,
            permissions_of: Some(from),
        }
        .create(&to)
        .unwrap();
        let mode = fs::metadata(&to).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o540);
    }
}
