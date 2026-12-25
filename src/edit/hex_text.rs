use anyhow::{bail, Context, Result};
use std::fmt::Write as _;

const ROW_BYTES: usize = 16;
const HEX_COLUMN: usize = 39;
const SHOWN_CHARS: usize = 20;

/// Shows bytes as rows of `<offset>: <hex> |<characters>|`.
pub(super) fn dump(bytes: &[u8]) -> String {
    let mut out = String::new();
    for (i, row) in bytes.chunks(ROW_BYTES).enumerate() {
        let hex: Vec<String> = row
            .chunks(2)
            .map(|pair| pair.iter().map(|b| format!("{b:02x}")).collect())
            .collect();
        let shown: String = row
            .iter()
            .map(|b| match b {
                b' '..=b'~' => *b as char,
                _ => '.',
            })
            .collect();
        let _ = writeln!(
            out,
            "{:08x}: {:<HEX_COLUMN$} |{shown}|",
            i * ROW_BYTES,
            hex.join(" "),
        );
    }
    out
}

/// Reads only the hex column. The offset and the characters may be stale or
/// missing, so bytes can be inserted and removed.
pub(super) fn parse(text: &str) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let hex = line.split('|').next().unwrap_or_default();
        let hex = hex.split_once(':').map_or(hex, |(_, hex)| hex);
        read_digits(hex, &mut bytes)
            .with_context(|| format!("line {}", i + 1))?;
    }
    Ok(bytes)
}

/// Reads pairs of digits. White space may stand only between the pairs.
pub(super) fn read_digits(text: &str, bytes: &mut Vec<u8>) -> Result<()> {
    for word in text.split_whitespace() {
        if let Some(at) = word.find(|c: char| !c.is_ascii_hexdigit()) {
            bail!("{:?} is not hexadecimal", start_of(&word[at..]));
        }
        if !word.len().is_multiple_of(2) {
            bail!(
                "{:?} has {} digits, but each byte needs two",
                start_of(word),
                word.len()
            );
        }
        for at in (0..word.len()).step_by(2) {
            bytes.push(u8::from_str_radix(&word[at..at + 2], 16)?);
        }
    }
    Ok(())
}

fn start_of(word: &str) -> String {
    match word.char_indices().nth(SHOWN_CHARS) {
        Some((end, _)) => format!("{}…", &word[..end]),
        None => word.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_become_rows_and_come_back() {
        let shown = dump(b"\x89PNG\r\n\x1a\n|: \xff0123456");
        assert_eq!(
            shown,
            "00000000: 8950 4e47 0d0a 1a0a 7c3a 20ff 3031 3233 \
             |.PNG....|: .0123|\n\
             00000010: 3435 36                                 |456|\n"
        );
        for size in [0, 1, 15, 16, 17, 255, 256, 4096] {
            let bytes: Vec<u8> = (0..size).map(|n| (n % 256) as u8).collect();
            assert_eq!(parse(&dump(&bytes)).unwrap(), bytes, "{size}");
        }
    }

    #[test]
    fn only_the_hex_column_is_read() {
        for (text, want) in [
            ("", &b""[..]),
            ("\n  \n", b""),
            ("89 50\n4E47", b"\x89PNG"),
            ("00000000: 89  504e47 |wrong|", b"\x89PNG"),
            ("ffffffff: 8950 4e47", b"\x89PNG"),
            ("00000000: 8950 |x|: 4e47|", b"\x89P"),
            ("00000000:\n00000010: 41 |A|\r\n", b"A"),
        ] {
            assert_eq!(parse(text).unwrap(), want, "{text:?}");
        }
        for (text, message) in [
            ("41\n00000000: 41 zz", "line 2: \"zz\""),
            ("00000000: 414", "line 1: \"414\""),
            ("00000000: é1", "line 1"),
            (&"4".repeat(99), "\"44444444444444444444…\" has 99 digits"),
        ] {
            let err = format!("{:#}", parse(text).unwrap_err());
            assert!(err.contains(message), "{text:?}: {err}");
        }
    }
}
