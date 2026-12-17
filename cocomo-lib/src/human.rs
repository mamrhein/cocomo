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
//! The TUI, GUI, and CLI all render byte counts and modification timestamps
//! the same way; keeping the helpers here removes the per-frontend copies and
//! guarantees the three surfaces never drift apart.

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

#[cfg(test)]
mod tests {
    use super::*;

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
