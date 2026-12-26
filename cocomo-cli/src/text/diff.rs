// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

use std::{fmt::Write, io::IsTerminal};

use cocomo_lib::{TextDifference, human::sanitize_name, text::TextDiff};

use super::truncate;

// ---------------------------------------------------------------------------
// Text diff rendering
// ---------------------------------------------------------------------------

/// Print the side-by-side diff table.
///
/// Line content comes from untrusted files: when stdout is a terminal,
/// control characters are escaped so a crafted file cannot drive the
/// terminal (issue #151). Piped or redirected output stays verbatim so
/// downstream tools see the actual bytes.
pub(super) fn print_text_diff_table(
    diff: &TextDiff,
    left_name: &str,
    right_name: &str,
) {
    let mut buf = String::new();
    format_text_diff_table(
        &mut buf,
        diff,
        left_name,
        right_name,
        std::io::stdout().is_terminal(),
    );
    print!("{buf}");
}

fn format_text_diff_table(
    buf: &mut String,
    diff: &TextDiff,
    left_name: &str,
    right_name: &str,
    sanitize: bool,
) {
    // Render one line of content for display: truncate to the column width
    // first, then escape, so the escape expansion (`ESC` becomes `\e`) does
    // not consume the display budget.
    let cell = |content: &str| -> String {
        let cut = truncate(content, 60);
        if sanitize {
            sanitize_name(&cut).into_owned()
        } else {
            cut
        }
    };

    // Column layout adapted to the TUI's text main area:
    //   Num | marker | content | Num | marker | content
    // Widths: [7, 2, 60, 7, 2, 60] with 2-space gaps between groups.
    writeln!(
        buf,
        "{:<6}  {:<2} {:<60}  {:<6}  {:<2} {:<60}",
        "Num", "", left_name, "Num", "", right_name
    )
    .ok();
    writeln!(
        buf,
        "{:<6}  {:<2} {:<60}  {:<6}  {:<2} {:<60}",
        "----", "--", "", "----", "--", ""
    )
    .ok();

    for difference in &diff.differences {
        match difference {
            TextDifference::LineDifferent(left, right) => {
                writeln!(
                    buf,
                    "{:<6}  {:<2} {:<60}  {:<6}  {:<2} {:<60}",
                    left.number,
                    "▶ ",
                    cell(&left.content),
                    right.number,
                    "▶ ",
                    cell(&right.content),
                )
                .ok();
            }
            TextDifference::LinesAdded(_start, lines) => {
                for line in lines {
                    writeln!(
                        buf,
                        "{:<6}  {:<2} {:<60}  {:<6}  {:<2} {:<60}",
                        "-",
                        "  ",
                        "",
                        line.number,
                        "▶ ",
                        cell(&line.content),
                    )
                    .ok();
                }
            }
            TextDifference::LinesRemoved(_start, lines) => {
                for line in lines {
                    writeln!(
                        buf,
                        "{:<6}  {:<2} {:<60}  {:<6}  {:<2} {:<60}",
                        line.number,
                        "▶ ",
                        cell(&line.content),
                        "-",
                        "  ",
                        "",
                    )
                    .ok();
                }
            }
            TextDifference::LinesChanged(_start, removed, added) => {
                for line in removed {
                    writeln!(
                        buf,
                        "{:<6}  {:<2} {:<60}  {:<6}  {:<2} {:<60}",
                        line.number,
                        "▶ ",
                        cell(&line.content),
                        "-",
                        "  ",
                        "",
                    )
                    .ok();
                }
                for line in added {
                    writeln!(
                        buf,
                        "{:<6}  {:<2} {:<60}  {:<6}  {:<2} {:<60}",
                        "-",
                        "  ",
                        "",
                        line.number,
                        "▶ ",
                        cell(&line.content),
                    )
                    .ok();
                }
            }
            TextDifference::BlankLine => {
                writeln!(
                    buf,
                    "{:<6}  {:<2} {:<60}  {:<6}  {:<2} {:<60}",
                    "-", "  ", "(blank)", "-", "  ", ""
                )
                .ok();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use cocomo_lib::{LineInfo, TextDifference, text::TextDiff};

    use super::format_text_diff_table;

    fn diff_with_controls() -> TextDiff {
        TextDiff {
            differences: vec![TextDifference::LineDifferent(
                LineInfo::new(1, "\u{1b}[31mred\u{1b}[0m".to_string()),
                LineInfo::new(1, "plain\nvalue\r".to_string()),
            )],
            left_line_count: 1,
            right_line_count: 1,
            ..Default::default()
        }
    }

    #[test]
    fn table_escapes_control_chars_for_terminals() {
        let diff = diff_with_controls();
        let mut buf = String::new();
        format_text_diff_table(&mut buf, &diff, "l", "r", true);
        assert!(buf.contains("\\e[31mred\\e[0m"));
        assert!(buf.contains("plain\\nvalue\\r"));
        assert!(!buf.contains('\u{1b}'));
        assert!(!buf.contains('\r'));
    }

    #[test]
    fn table_keeps_raw_content_when_not_a_terminal() {
        let diff = diff_with_controls();
        let mut buf = String::new();
        format_text_diff_table(&mut buf, &diff, "l", "r", false);
        assert!(buf.contains("\u{1b}[31mred\u{1b}[0m"));
        assert!(buf.contains("plain\nvalue\r"));
    }
}
