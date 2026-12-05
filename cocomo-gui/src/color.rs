// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Semantic row coloring for the comparison views.
//!
//! The UI spec (section 4.3) colors rows by *meaning*, not by raw status:
//! the newer side of an important content difference is red, the older
//! side gray; a minor difference uses yellow; orphans are blue; identical
//! or ignored rows stay neutral. [`ColorRole`] centralizes that mapping so
//! the folder panes and every later view (text, table, hex) resolve colors
//! through one place. Roles resolve to theme tokens, with per-session hex
//! overrides from [`ColorOverrides`] taking precedence (the personalization
//! hook of spec section 7.1).

use cocomo_lib::{ColorOverrides, DirEntry, DirEntryStatus, StatusColor};
use gpui::{
    App, Entity, Hsla, IntoElement, Rgba, Window,
    component::{
        Sizable as _, h_flex,
        input::{Input, InputState},
        label::Label,
        v_flex,
    },
    div,
    prelude::*,
    transparent_black,
};

use crate::state::status_category;

/// A fill that paints nothing.
///
/// Used where a "same" section contributes no change bar or strip segment;
/// it is a no-fill sentinel, not a theme color choice.
pub(crate) const NO_FILL: Hsla = transparent_black();

/// One side of a comparison.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    /// The left pane's side.
    Left,
    /// The right pane's side.
    Right,
}

/// Semantic color role for one side of a row.
///
/// Statuses map onto a small set of roles instead of a fixed RGB palette,
/// so colors follow the active theme unless the session overrides them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorRole {
    /// Newer side of an important content difference (spec: red).
    Important,
    /// Newer side of a minor difference (spec: yellow).
    Minor,
    /// Entry that exists on only one side (spec: blue).
    Orphan,
    /// Older side of a difference (spec: gray).
    OtherSide,
    /// Identical, ignored, or otherwise neutral row content.
    Neutral,
}

impl ColorRole {
    /// Resolve this role to a color: the session override when set and
    /// parseable, otherwise the matching theme token.
    pub fn resolve(
        self,
        theme: &gpui::component::Theme,
        overrides: &ColorOverrides,
    ) -> Hsla {
        let override_hex = match self {
            Self::Important => overrides.important.as_deref(),
            Self::Minor => overrides.minor.as_deref(),
            Self::Orphan => overrides.orphan.as_deref(),
            Self::OtherSide => overrides.other_side.as_deref(),
            Self::Neutral => None,
        };
        if let Some(hex) = override_hex
            && let Ok(rgba) = Rgba::try_from(hex)
        {
            return Hsla::from(rgba);
        }
        match self {
            Self::Important => theme.danger,
            Self::Minor => theme.warning,
            Self::Orphan => theme.info,
            Self::OtherSide | Self::Neutral => theme.muted_foreground,
        }
    }
}

/// Merge a session's color overrides over the global ones.
///
/// The session is the more specific scope, so its colors win; a role the
/// session leaves unset inherits the user's global choice from the Options
/// dialog, and only then falls back to the theme (spec section 7.1).
pub fn merge_overrides(session: &ColorOverrides, cx: &App) -> ColorOverrides {
    let global = &cx.global::<crate::options::AppOptions>().colors;
    ColorOverrides {
        important: session
            .important
            .clone()
            .or_else(|| global.important.clone()),
        minor: session.minor.clone().or_else(|| global.minor.clone()),
        orphan: session.orphan.clone().or_else(|| global.orphan.clone()),
        other_side: session
            .other_side
            .clone()
            .or_else(|| global.other_side.clone()),
    }
}

/// The side the status marks as newer, if any.
///
/// The `LeftNewer`/`RightNewer` bits carry the comparison's verdict, so no
/// timestamp parsing is needed here. The exact `DIFFERENT` combination
/// (differing content with equal dates) and every equal or orphan bitmap
/// yield `None`: the coloring then treats both sides alike.
pub fn newer_side(status: &DirEntryStatus) -> Option<Side> {
    let left_newer = status.contains(DirEntryStatus::LeftNewer);
    let right_newer = status.contains(DirEntryStatus::RightNewer);
    match (left_newer, right_newer) {
        (true, false) => Some(Side::Left),
        (false, true) => Some(Side::Right),
        _ => None,
    }
}

/// Color role for `side` of `entry`.
///
/// Ignored entries are neutral on both sides. Orphans color the existing
/// side blue. Differences color the newer side red and the older side
/// gray; without a determinable newer side both sides take the severity
/// color.
pub fn side_role(entry: &DirEntry, side: Side, ignored: bool) -> ColorRole {
    if ignored {
        return ColorRole::Neutral;
    }
    match status_category(&entry.status) {
        crate::state::StatusCategory::Same => ColorRole::Neutral,
        crate::state::StatusCategory::Orphan => {
            let present = match side {
                Side::Left => entry.left.is_some(),
                Side::Right => entry.right.is_some(),
            };
            if present {
                ColorRole::Orphan
            } else {
                ColorRole::Neutral
            }
        }
        crate::state::StatusCategory::Different => {
            match newer_side(&entry.status) {
                Some(newer) if newer == side => ColorRole::Important,
                Some(_) => ColorRole::OtherSide,
                None => ColorRole::Important,
            }
        }
    }
}

/// Status glyph and color role for a row's status lane.
///
/// The glyph and color follow the lib's [`DirEntryStatus::symbol`], the
/// mapping shared with the TUI and the CLI, so every frontend shows the
/// same marker for a status bitmap (`≡`/`=` gray, `▶`/`◀`/`?`/`!` red,
/// `▶`/`◀` blue for orphans). The two GUI-only states override it: an
/// ignored entry shows `*` in the neutral color and a name clash shows
/// `≠` in the difference color, neither of which the bitmap carries.
pub fn status_glyph(
    entry: &DirEntry,
    ignored: bool,
) -> (&'static str, ColorRole) {
    if ignored {
        return ("*", ColorRole::Neutral);
    }
    if entry.name_conflict {
        return ("≠", ColorRole::Important);
    }
    let (glyph, color) = entry.status.symbol();
    let role = match color {
        StatusColor::Equal => ColorRole::Neutral,
        StatusColor::Different => ColorRole::Important,
        StatusColor::Orphan => ColorRole::Orphan,
    };
    (glyph, role)
}

// ---------------------------------------------------------------------------
// Per-session color override editor
// ---------------------------------------------------------------------------

/// The four semantic color fields, shared by the Options dialog and the
/// per-session rules dialogs (spec section 7.1: colors configurable
/// globally and per session).
///
/// The inputs are `RenderOnce`-hosted `InputState` entities so a dialog
/// that rebuilds its body keeps the edited values; validation and
/// extraction live here so every surface parses hex the same way.
pub struct ColorFields {
    fields: Vec<(&'static str, &'static str, Entity<InputState>)>,
}

/// The `(key, label)` pairs in display order.
const FIELDS: [(&str, &str); 4] = [
    ("important", "Important difference"),
    ("minor", "Minor difference"),
    ("orphan", "Orphan entry"),
    ("other_side", "Older side"),
];

impl ColorFields {
    /// Create the four inputs, seeded from `overrides`.
    pub fn new(
        overrides: &ColorOverrides,
        window: &mut Window,
        cx: &mut App,
    ) -> Self {
        let seed = |key: &str| match key {
            "important" => overrides.important.clone(),
            "minor" => overrides.minor.clone(),
            "orphan" => overrides.orphan.clone(),
            "other_side" => overrides.other_side.clone(),
            _ => None,
        };
        let fields = FIELDS
            .into_iter()
            .map(|(key, label)| {
                let value = seed(key);
                let input = cx.new(|cx| {
                    let mut state =
                        InputState::new(window, cx).placeholder("#rrggbb");
                    if let Some(value) = value {
                        state.set_value(value, window, cx);
                    }
                    state
                });
                (key, label, input)
            })
            .collect();
        Self { fields }
    }

    /// Render the labeled hex-color rows.
    pub fn render(&self) -> impl IntoElement {
        v_flex().gap_2().children(self.fields.iter().map(
            |(_, label, input)| {
                h_flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .w_40()
                            .flex_shrink_0()
                            .child(Label::new(*label).text_sm()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(input).small()),
                    )
            },
        ))
    }

    /// Validate the fields and collect them into overrides. An empty field
    /// clears that role (falls back to the theme); a malformed hex is an
    /// error so a typo never silently drops a color.
    pub fn collect(&self, cx: &App) -> Result<ColorOverrides, String> {
        let mut out = ColorOverrides::default();
        for (key, _, input) in &self.fields {
            let value = input.read(cx).value().trim().to_string();
            if value.is_empty() {
                continue;
            }
            Rgba::try_from(value.as_str()).map_err(|e| {
                format!("\"{value}\" is not a valid color. {e}")
            })?;
            match *key {
                "important" => out.important = Some(value),
                "minor" => out.minor = Some(value),
                "orphan" => out.orphan = Some(value),
                "other_side" => out.other_side = Some(value),
                _ => {}
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use cocomo_lib::EntryInfo;

    use super::*;

    fn info(path: &str, modified: &str) -> EntryInfo {
        EntryInfo {
            name: path.to_string(),
            path: path.to_string(),
            size: 1,
            modified: modified.to_string(),
            is_dir: false,
            is_symlink: false,
            hash: None,
        }
    }

    fn make_entry(
        status: DirEntryStatus,
        left: Option<EntryInfo>,
        right: Option<EntryInfo>,
    ) -> DirEntry {
        DirEntry {
            name: "a.txt".to_string(),
            status,
            left,
            right,
            center: None,
            sub_entries: None,
            name_conflict: false,
        }
    }

    #[test]
    fn newer_side_reads_the_newer_bits() {
        assert_eq!(newer_side(&DirEntryStatus::LeftNewer), Some(Side::Left));
        assert_eq!(newer_side(&DirEntryStatus::RightNewer), Some(Side::Right));
        // Differing content with equal dates carries both newer bits and
        // therefore has no single newer side.
        assert_eq!(newer_side(&DirEntryStatus::DIFFERENT), None);
        // Equal and orphan bitmaps carry no newer-side signal.
        assert_eq!(newer_side(&DirEntryStatus::Same), None);
        assert_eq!(newer_side(&DirEntryStatus::Equal), None);
        assert_eq!(newer_side(&DirEntryStatus::LeftOrphan), None);
    }

    #[test]
    fn side_role_colors_the_newer_side() {
        let left_newer = make_entry(
            DirEntryStatus::LeftNewer,
            Some(info("a.txt", "2026-10-28T21:00:00+01:00")),
            Some(info("a.txt", "2026-10-27T21:00:00+01:00")),
        );
        assert_eq!(
            side_role(&left_newer, Side::Left, false),
            ColorRole::Important
        );
        assert_eq!(
            side_role(&left_newer, Side::Right, false),
            ColorRole::OtherSide
        );

        let right_newer = DirEntry {
            status: DirEntryStatus::RightNewer,
            ..left_newer.clone()
        };
        assert_eq!(
            side_role(&right_newer, Side::Left, false),
            ColorRole::OtherSide
        );
        assert_eq!(
            side_role(&right_newer, Side::Right, false),
            ColorRole::Important
        );

        // Without a determinable newer side both sides take the severity
        // color.
        let undirected = DirEntry {
            status: DirEntryStatus::DIFFERENT,
            ..left_newer.clone()
        };
        assert_eq!(
            side_role(&undirected, Side::Left, false),
            ColorRole::Important
        );
        assert_eq!(
            side_role(&undirected, Side::Right, false),
            ColorRole::Important
        );
    }

    #[test]
    fn side_role_marks_orphans_and_neutral_rows() {
        let orphan = make_entry(
            DirEntryStatus::LeftOrphan,
            Some(info("a.txt", "2026-10-27T21:00:00+01:00")),
            None,
        );
        assert_eq!(side_role(&orphan, Side::Left, false), ColorRole::Orphan);
        assert_eq!(side_role(&orphan, Side::Right, false), ColorRole::Neutral);

        let same = make_entry(
            DirEntryStatus::Same,
            Some(info("a.txt", "2026-10-27T21:00:00+01:00")),
            Some(info("a.txt", "2026-10-27T21:00:00+01:00")),
        );
        assert_eq!(side_role(&same, Side::Left, false), ColorRole::Neutral);
        // Ignoring overrides every other role.
        assert_eq!(side_role(&orphan, Side::Left, true), ColorRole::Neutral);
    }

    #[test]
    fn status_glyph_follows_the_lib_symbols() {
        let different = make_entry(
            DirEntryStatus::DIFFERENT,
            Some(info("a.txt", "")),
            Some(info("a.txt", "")),
        );
        assert_eq!(
            status_glyph(&different, false),
            ("?", ColorRole::Important)
        );
        assert_eq!(status_glyph(&different, true), ("*", ColorRole::Neutral));

        let same = DirEntry {
            status: DirEntryStatus::Same,
            ..different.clone()
        };
        assert_eq!(status_glyph(&same, false), ("≡", ColorRole::Neutral));

        let equal = DirEntry {
            status: DirEntryStatus::Equal,
            ..different.clone()
        };
        assert_eq!(status_glyph(&equal, false), ("=", ColorRole::Neutral));

        let left_newer = DirEntry {
            status: DirEntryStatus::LeftNewer,
            ..different.clone()
        };
        assert_eq!(
            status_glyph(&left_newer, false),
            ("▶", ColorRole::Important)
        );

        let right_newer = DirEntry {
            status: DirEntryStatus::RightNewer,
            ..different.clone()
        };
        assert_eq!(
            status_glyph(&right_newer, false),
            ("◀", ColorRole::Important)
        );

        // The orphan arrows reuse the newer-side glyphs but take the
        // orphan color.
        let left_orphan = DirEntry {
            status: DirEntryStatus::LeftOrphan,
            right: None,
            ..different.clone()
        };
        assert_eq!(
            status_glyph(&left_orphan, false),
            ("▶", ColorRole::Orphan)
        );

        let right_orphan = DirEntry {
            status: DirEntryStatus::RightOrphan,
            left: None,
            ..different.clone()
        };
        assert_eq!(
            status_glyph(&right_orphan, false),
            ("◀", ColorRole::Orphan)
        );

        // An unresolvable link shows its own marker in the difference
        // color.
        let unresolvable = DirEntry {
            status: DirEntryStatus::Unresolvable,
            ..different.clone()
        };
        assert_eq!(
            status_glyph(&unresolvable, false),
            ("¿", ColorRole::Important)
        );

        // An aggregated multi-bit bitmap resolves to the generic marker.
        let aggregated = DirEntry {
            status: DirEntryStatus::Equal | DirEntryStatus::LeftOrphan,
            ..different.clone()
        };
        assert_eq!(
            status_glyph(&aggregated, false),
            ("!", ColorRole::Important)
        );

        let clash = DirEntry {
            name_conflict: true,
            ..different
        };
        assert_eq!(status_glyph(&clash, false), ("≠", ColorRole::Important));
    }

    #[test]
    fn overrides_parse_hex_before_theme_fallback() {
        let overrides = ColorOverrides {
            important: Some("#ff0000".to_string()),
            orphan: Some("not-a-color".to_string()),
            ..ColorOverrides::default()
        };

        let theme = gpui::component::Theme::default();
        let important = ColorRole::Important.resolve(&theme, &overrides);
        let expected = Hsla::from(Rgba::try_from("#ff0000").unwrap());
        assert_eq!(important, expected);

        // An unparseable override falls back to the theme token.
        let orphan = ColorRole::Orphan.resolve(&theme, &overrides);
        assert_eq!(orphan, theme.info);
    }
}
