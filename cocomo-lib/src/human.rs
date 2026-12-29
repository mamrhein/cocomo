// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Human-readable formatting shared by the frontends.
//!
//! The TUI, GUI, and CLI all render byte counts, modification timestamps and
//! untrusted text the same way; keeping the helpers here removes the
//! per-frontend copies and guarantees the three surfaces never drift apart.

use std::{borrow::Cow, fmt::Write};

use thiserror::Error;

/// Format a byte count as a human-readable size string using binary units.
///
/// Values below 1 KiB are shown verbatim with a `B` suffix; larger values are
/// scaled to `K`, `M`, or `G` with one fractional digit.
pub fn format_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes}B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1}K", bytes as f64 / 1024.0)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1}M", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.1}G", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}

/// Error returned by [`parse_size`] for malformed size strings.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum ParseSizeError {
    /// The string is empty or carries only whitespace.
    #[error("empty size")]
    Empty,
    /// The string starts with something that is not a number.
    #[error("invalid number {0:?}")]
    InvalidNumber(String),
    /// The unit suffix is not one of B, K/KB, M/MB, G/GB, or T/TB.
    #[error("unknown size unit {0:?}")]
    UnknownUnit(String),
    /// The resulting byte count does not fit into a `u64`.
    #[error("size out of range: {0:?}")]
    OutOfRange(String),
}

/// Parse a human-readable size string into a byte count.
///
/// Accepts a decimal number with an optional unit suffix, matched case
/// insensitively: a bare number (or a `B` suffix) denotes bytes, and the
/// `K`, `M`, `G`, and `T` units — with an optional trailing `B` —
/// multiply by powers of 1024, mirroring the binary units
/// [`format_size`] renders. Whitespace between number and unit and
/// around the whole string is ignored, and a fractional number is
/// truncated to whole bytes (`1.5MB` yields 1572864).
pub fn parse_size(s: &str) -> Result<u64, ParseSizeError> {
    let s = s.trim();
    if s.is_empty() {
        return Err(ParseSizeError::Empty);
    }
    let cut = s
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(s.len());
    let (number, unit) = s.split_at(cut);
    let value: f64 = number
        .parse()
        .map_err(|_| ParseSizeError::InvalidNumber(s.to_string()))?;
    let unit = unit.trim();
    let factor: u64 = match unit.to_ascii_uppercase().as_str() {
        "" | "B" => 1,
        "K" | "KB" => 1024,
        "M" | "MB" => 1024 * 1024,
        "G" | "GB" => 1024 * 1024 * 1024,
        "T" | "TB" => 1024u64.pow(4),
        _ => return Err(ParseSizeError::UnknownUnit(unit.to_string())),
    };
    // f64 arithmetic keeps fractions lossless well past realistic file
    // sizes; only the extremes need an explicit range guard.
    let bytes = value * factor as f64;
    if !bytes.is_finite() || bytes >= 18446744073709551616.0 {
        return Err(ParseSizeError::OutOfRange(s.to_string()));
    }
    Ok(bytes as u64)
}

/// Truncate an ISO-8601 date string to `"YYYY-MM-DD HH:MM"`.
///
/// Strings at or below the `YYYY-MM-DDTHH:MM` length pass through unchanged
/// (only the `T` separator is replaced with a space when the string is long
/// enough to carry a time component). Longer strings are cut at the last
/// character boundary at or below 16 bytes, so arbitrary multibyte input
/// cannot panic on a split code point.
pub fn format_date(date_str: &str) -> String {
    if date_str.len() > 16 {
        // `str::floor_char_boundary` is still unstable; scan char starts
        // instead and keep the last one at or below the cut.
        let mut cut = 0;
        for (i, _) in date_str.char_indices() {
            if i > 16 {
                break;
            }
            cut = i;
        }
        date_str[..cut].replace('T', " ")
    } else {
        date_str.to_string()
    }
}

/// Neutralize terminal control sequences in untrusted text.
///
/// Entry names and file content lines from local trees, archives or remote
/// FTP/SFTP servers are attacker controlled: an ESC or C1 byte can start an
/// escape sequence that moves the cursor, sets the window title or injects a
/// hyperlink, and a CR or LF overwrites or hides the rest of the line.
/// Rendering every control character (C0, DEL and C1, per
/// [`char::is_control`]) as a visible escape keeps the output at one line per
/// value and shows the byte instead of acting on it. Printable characters,
/// including non-ASCII text, pass through unchanged.
pub fn sanitize_name(name: &str) -> Cow<'_, str> {
    if !name.chars().any(char::is_control) {
        return Cow::Borrowed(name);
    }
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        match c {
            c if !c.is_control() => out.push(c),
            '\0' => out.push_str("\\0"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\u{1b}' => out.push_str("\\e"),
            // C1 controls (U+0080..=U+009F) can start sequences on some
            // terminals too; DEL is the 0x7f C0 neighbor.
            c if (c as u32) < 0x100 => {
                write!(out, "\\x{:02x}", c as u32).unwrap();
            }
            c => write!(out, "\\u{{{:x}}}", c as u32).unwrap(),
        }
    }
    Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_name_passes_plain_names_through() {
        assert!(matches!(
            sanitize_name("café-Foto.jpg"),
            Cow::Borrowed("café-Foto.jpg")
        ));
    }

    #[test]
    fn sanitize_name_escapes_control_characters() {
        assert_eq!(
            sanitize_name("\u{1b}[31mRED\u{1b}[0m"),
            "\\e[31mRED\\e[0m"
        );
        assert_eq!(sanitize_name("a\nb\r"), "a\\nb\\r");
        assert_eq!(sanitize_name("tab\there"), "tab\\there");
        assert_eq!(sanitize_name("nul\0end"), "nul\\0end");
        assert_eq!(sanitize_name("del\x7f"), "del\\x7f");
        // C1 control (CSI) is escaped as well.
        assert_eq!(sanitize_name("\u{9b}0m"), "\\x9b0m");
    }

    #[test]
    fn format_size_uses_binary_units() {
        assert_eq!(format_size(0), "0B");
        assert_eq!(format_size(999), "999B");
        assert_eq!(format_size(1024), "1.0K");
        assert_eq!(format_size(1536), "1.5K");
        assert_eq!(format_size(3 * 1024 * 1024), "3.0M");
        assert_eq!(format_size(2 * 1024 * 1024 * 1024), "2.0G");
    }

    #[test]
    fn parse_size_accepts_bare_bytes() {
        assert_eq!(parse_size("0"), Ok(0));
        assert_eq!(parse_size("1024"), Ok(1024));
        assert_eq!(parse_size("42B"), Ok(42));
        assert_eq!(parse_size("  7 b  "), Ok(7));
    }

    #[test]
    fn parse_size_units_are_binary_and_case_insensitive() {
        assert_eq!(parse_size("10k"), Ok(10 * 1024));
        assert_eq!(parse_size("10K"), Ok(10 * 1024));
        assert_eq!(parse_size("10kb"), Ok(10 * 1024));
        assert_eq!(parse_size("10KB"), Ok(10 * 1024));
        assert_eq!(parse_size("1.5MB"), Ok(1572864));
        assert_eq!(parse_size("1.5 mb"), Ok(1572864));
        assert_eq!(parse_size("2G"), Ok(2 * 1024 * 1024 * 1024));
        assert_eq!(parse_size("1t"), Ok(1024u64.pow(4)));
        // Fractions are truncated to whole bytes.
        assert_eq!(parse_size("1.9"), Ok(1));
    }

    #[test]
    fn parse_size_round_trips_with_format_size() {
        assert_eq!(parse_size(&format_size(1024)), Ok(1024));
        // Only the truncated rendering round-trips exactly; the parsed
        // value lands within one displayed digit for the rest.
        let parsed = parse_size(&format_size(1536)).unwrap();
        assert!((1500..1600).contains(&parsed));
    }

    #[test]
    fn parse_size_rejects_malformed_input() {
        assert_eq!(parse_size(""), Err(ParseSizeError::Empty));
        assert_eq!(parse_size("   "), Err(ParseSizeError::Empty));
        assert_eq!(
            parse_size("abc"),
            Err(ParseSizeError::InvalidNumber("abc".to_string()))
        );
        assert_eq!(
            parse_size("-5"),
            Err(ParseSizeError::InvalidNumber("-5".to_string()))
        );
        assert_eq!(
            parse_size("1.2.3"),
            Err(ParseSizeError::InvalidNumber("1.2.3".to_string()))
        );
        assert_eq!(
            parse_size("10x"),
            Err(ParseSizeError::UnknownUnit("x".to_string()))
        );
        // Scientific notation is not a unit suffix.
        assert_eq!(
            parse_size("1e3"),
            Err(ParseSizeError::UnknownUnit("e3".to_string()))
        );
    }

    #[test]
    fn parse_size_rejects_out_of_range() {
        assert!(matches!(
            parse_size("999999999999T"),
            Err(ParseSizeError::OutOfRange(_))
        ));
    }

    #[test]
    fn format_date_truncates_to_minutes() {
        assert_eq!(
            format_date("2026-10-22T09:47:08+02:00"),
            "2026-10-22 09:47"
        );
        // Strings at or below the cut length pass through unchanged.
        assert_eq!(format_date("2026-10-22T09:47"), "2026-10-22T09:47");
        assert_eq!(format_date(""), "");
    }

    #[test]
    fn format_date_truncates_at_char_boundary() {
        // Regression test for issue #137: a multibyte character crossing
        // byte offset 16 must not panic; the cut falls back to the last
        // character boundary at or below 16 bytes.
        //
        // "2026-10-22T09:4" is 15 bytes, 'ä' occupies bytes 15..17.
        assert_eq!(
            format_date("2026-10-22T09:4ä:08+02:00"),
            "2026-10-22 09:4"
        );
        // A 4-byte character straddling the cut behaves the same way.
        assert_eq!(format_date("2026-10-22T09:😀4:08"), "2026-10-22 09:");
        // A multibyte character fully before the cut is kept verbatim.
        assert_eq!(format_date("2026-10-22Tä9:47:08"), "2026-10-22 ä9:4");
    }

    #[test]
    fn format_date_passes_through_short_and_malformed_input() {
        // Malformed but short input passes through unchanged.
        assert_eq!(format_date("not a date"), "not a date");
        // Multibyte input past the cut length is truncated to the last
        // character boundary at or below 16 bytes.
        assert_eq!(format_date("2026-10-22T09:4ä"), "2026-10-22 09:4");
    }
}
