// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

use cocomo_lib::{TextDifference, text::TextDiff};

use super::truncate;

// ---------------------------------------------------------------------------
// Text diff rendering
// ---------------------------------------------------------------------------

pub(super) fn print_text_diff_table(
    diff: &TextDiff,
    left_name: &str,
    right_name: &str,
) {
    // Column layout adapted to the TUI's text main area:
    //   Num | marker | content | Num | marker | content
    // Widths: [7, 2, 60, 7, 2, 60] with 2-space gaps between groups.
    println!(
        "{:<6}  {:<2} {:<60}  {:<6}  {:<2} {:<60}",
        "Num", "", left_name, "Num", "", right_name
    );
    println!(
        "{:<6}  {:<2} {:<60}  {:<6}  {:<2} {:<60}",
        "----", "--", "", "----", "--", ""
    );

    for difference in &diff.differences {
        match difference {
            TextDifference::LineDifferent(left, right) => {
                println!(
                    "{:<6}  {:<2} {:<60}  {:<6}  {:<2} {:<60}",
                    left.number,
                    "▶ ",
                    truncate(&left.content, 60),
                    right.number,
                    "▶ ",
                    truncate(&right.content, 60),
                );
            }
            TextDifference::LinesAdded(_start, lines) => {
                for line in lines {
                    println!(
                        "{:<6}  {:<2} {:<60}  {:<6}  {:<2} {:<60}",
                        "-",
                        "  ",
                        "",
                        line.number,
                        "▶ ",
                        truncate(&line.content, 60),
                    );
                }
            }
            TextDifference::LinesRemoved(_start, lines) => {
                for line in lines {
                    println!(
                        "{:<6}  {:<2} {:<60}  {:<6}  {:<2} {:<60}",
                        line.number,
                        "▶ ",
                        truncate(&line.content, 60),
                        "-",
                        "  ",
                        "",
                    );
                }
            }
            TextDifference::LinesChanged(_start, removed, added) => {
                for line in removed {
                    println!(
                        "{:<6}  {:<2} {:<60}  {:<6}  {:<2} {:<60}",
                        line.number,
                        "▶ ",
                        truncate(&line.content, 60),
                        "-",
                        "  ",
                        "",
                    );
                }
                for line in added {
                    println!(
                        "{:<6}  {:<2} {:<60}  {:<6}  {:<2} {:<60}",
                        "-",
                        "  ",
                        "",
                        line.number,
                        "▶ ",
                        truncate(&line.content, 60),
                    );
                }
            }
            TextDifference::BlankLine => {
                println!(
                    "{:<6}  {:<2} {:<60}  {:<6}  {:<2} {:<60}",
                    "-", "  ", "(blank)", "-", "  ", ""
                );
            }
        }
    }
}
