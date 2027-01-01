// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Converting a [`SessionView`] into a serializable [`SessionConfig`].
//!
//! The session-file location and listing helpers live in `cocomo-lib`
//! ([`cocomo_lib::default_session_dir`], [`cocomo_lib::list_saved_sessions`])
//! so all frontends share them; only the TUI-specific view-to-config mapping
//! stays here.
//!
//! Both session kinds round-trip through the shared lib format: folder
//! sessions persist as `DirCompare`, text sessions as `TextCompare` with
//! their rule toggles in [`SessionSettings`], so a session file saved by
//! the TUI opens in the GUI (and vice versa). Both frontends derive the
//! file name from the session name with
//! [`cocomo_lib::sanitize_session_file_name`], so the same session
//! lands under the same `{name}.toml` file in either one.

use cocomo_lib::{
    SessionConfig, SessionSettings, SessionType as LibSessionType,
};

use crate::state::{FilterDef, SessionContent, SessionView, file_type_name};

/// Convert a comparison session to a serializable config.
///
/// Folder sessions map to `DirCompare` with their comparison and display
/// settings — including the full session filter in the GUI-compatible
/// `name_filter`/`filter_rules` fields plus the typed criteria —; text
/// sessions map to `TextCompare` with their rule toggles (see
/// [`crate::state::TextRules`]).
pub fn session_to_config(session: &SessionView) -> SessionConfig {
    let (session_type, settings) = match &session.content {
        SessionContent::Dir(dir) => {
            let empty = FilterDef::default();
            let def = session
                .ui
                .name_filter
                .as_ref()
                .map(|f| &f.def)
                .unwrap_or(&empty);
            (
                LibSessionType::DirCompare,
                SessionSettings {
                    compare_files: dir.compare_content,
                    compare_structure: true,
                    // The quick pattern is the newest (and only) history
                    // entry the GUI reads back with `last()`; the rule
                    // tokens go to `filter_rules`, one per entry.
                    name_filter: if def.pattern.is_empty() {
                        Vec::new()
                    } else {
                        vec![def.pattern.clone()]
                    },
                    filter_rules: def.rules.clone(),
                    file_type: file_type_name(def.file_type).to_string(),
                    ignore_system: def.ignore_system,
                    size_min: def.size_min,
                    size_max: def.size_max,
                    // Dates persist as RFC 3339 strings, like the GUI's
                    // own settings round trip.
                    date_after: def.date_after.map(|ts| ts.to_rfc3339()),
                    date_before: def.date_before.map(|ts| ts.to_rfc3339()),
                    content_filter: def.content.clone(),
                    ignore_whitespace: false,
                    skip_blank_lines: false,
                    skip_comments: false,
                    show_hidden: dir.display.show_hidden,
                    // The per-session copy overrides; `None` fields are
                    // omitted from the TOML so the session keeps following
                    // the global copy defaults.
                    copy_preserve_links: dir.copy_preserve_links,
                    copy_preserve_mode: dir.copy_preserve_mode,
                    copy_preserve_timestamps: dir.copy_preserve_timestamps,
                    // Same for the follow-links override.
                    follow_links: dir.follow_links,
                    // The shown status bits by name, so the TOML stays
                    // human-readable like the old coarse booleans.
                    show_statuses: dir
                        .display
                        .show_statuses
                        .iter()
                        .map(|bit| bit.bit_name().to_string())
                        .collect(),
                    ..SessionSettings::default()
                },
            )
        }
        SessionContent::Text(text) => (
            LibSessionType::TextCompare,
            SessionSettings {
                compare_files: true,
                ignore_whitespace: text.source.rules.ignore_whitespace,
                skip_blank_lines: text.source.rules.skip_blank_lines,
                skip_comments: text.source.rules.skip_comments,
                ..SessionSettings::default()
            },
        ),
    };
    SessionConfig {
        name: session.core.name.clone(),
        session_type,
        left: session.core.left.to_provider_ref(),
        right: session.core.right.to_provider_ref(),
        center: None,
        settings,
    }
}

#[cfg(test)]
mod tests {
    use chrono::{DateTime, Utc};
    use cocomo_lib::{
        Grammar, LocalEndpoints, compare_texts, filter::FileTypeFilter,
    };

    use super::*;
    use crate::state::{TextRules, TextSource};

    fn dir_session() -> SessionView {
        let local = LocalEndpoints::new();
        SessionView::new_dir_compare(
            local.endpoint("/left"),
            local.endpoint("/right"),
            true,
        )
    }

    fn text_session(rules: TextRules) -> SessionView {
        let local = LocalEndpoints::new();
        let left = "a\n\n  b\n";
        let right = "a\nb\n";
        let settings = rules.compare_settings(&Grammar::plain_text());
        let diff = compare_texts(left, right, &settings);
        SessionView::new_text_compare(
            local.endpoint("/left/a.txt"),
            local.endpoint("/right/a.txt"),
            diff,
            Grammar::plain_text(),
            TextSource {
                left: left.to_string(),
                right: right.to_string(),
                rules,
            },
        )
    }

    #[test]
    fn dir_session_maps_to_dir_compare_config() {
        let config = session_to_config(&dir_session());
        assert_eq!(config.session_type, LibSessionType::DirCompare);
        assert_eq!(config.left.path, std::path::PathBuf::from("/left"));
        assert_eq!(config.right.path, std::path::PathBuf::from("/right"));
        assert!(config.settings.compare_files);
    }

    #[test]
    fn dir_copy_overrides_round_trip_through_toml() {
        // Cross-frontend portability: per-session copy overrides must
        // survive the shared TOML format; an unset override must stay
        // unset so the session keeps following the global copy defaults.
        let mut session = dir_session();
        if let Some(dir) = session.dir_mut() {
            dir.copy_preserve_links = Some(false);
            dir.copy_preserve_mode = Some(true);
            dir.follow_links = Some(true);
        }
        let config = session_to_config(&session);
        let loaded =
            SessionConfig::from_toml(&config.to_toml().unwrap()).unwrap();
        assert_eq!(loaded.settings.copy_preserve_links, Some(false));
        assert_eq!(loaded.settings.copy_preserve_mode, Some(true));
        assert_eq!(loaded.settings.copy_preserve_timestamps, None);
        assert_eq!(loaded.settings.follow_links, Some(true));
    }

    #[test]
    fn text_session_maps_to_text_compare_config() {
        let rules = TextRules {
            ignore_whitespace: true,
            skip_blank_lines: false,
            skip_comments: true,
        };
        let config = session_to_config(&text_session(rules));
        assert_eq!(config.session_type, LibSessionType::TextCompare);
        assert_eq!(config.left.path, std::path::PathBuf::from("/left/a.txt"));
        assert!(config.settings.ignore_whitespace);
        assert!(!config.settings.skip_blank_lines);
        assert!(config.settings.skip_comments);
    }

    #[test]
    fn text_session_rules_round_trip_through_toml() {
        // Cross-frontend portability: the rules must survive the shared
        // TOML format so a TUI-saved text session opens identically in
        // the GUI (and the other way around).
        let rules = TextRules {
            ignore_whitespace: true,
            skip_blank_lines: true,
            skip_comments: false,
        };
        let config = session_to_config(&text_session(rules));
        let loaded =
            SessionConfig::from_toml(&config.to_toml().unwrap()).unwrap();
        assert_eq!(loaded.session_type, LibSessionType::TextCompare);
        assert_eq!(TextRules::from_settings(&loaded.settings), rules);
    }

    #[test]
    fn default_rules_round_trip_too() {
        // A text session with no rules set (endpoints as files) must
        // serialize without extra fields.
        let config = session_to_config(&text_session(TextRules::default()));
        let loaded =
            SessionConfig::from_toml(&config.to_toml().unwrap()).unwrap();
        assert_eq!(
            TextRules::from_settings(&loaded.settings),
            TextRules::default()
        );
    }

    #[test]
    fn dir_filter_round_trips_through_settings() {
        // Persistence and GUI compatibility: the filter's tokens land in
        // the `name_filter`/`filter_rules` fields the GUI reads (quick
        // pattern as the newest history entry, one rule token per entry)
        // and the typed criteria in canonical form, so `from_settings`
        // reads back the identical criteria through the shared TOML.
        let def = FilterDef {
            pattern: "*.rs re:archive".into(),
            rules: vec!["!vendor/*".into()],
            file_type: FileTypeFilter::Files,
            ignore_system: true,
            size_min: Some(10),
            size_max: Some(9_000),
            date_after: DateTime::parse_from_rfc3339("2026-01-02T03:04:05Z")
                .map(|ts| ts.with_timezone(&Utc))
                .ok(),
            date_before: DateTime::parse_from_rfc3339("2026-06-07T08:09:10Z")
                .map(|ts| ts.with_timezone(&Utc))
                .ok(),
            content: Some("TODO".into()),
        };
        let mut session = dir_session();
        session.ui.name_filter =
            Some(def.clone().compile().expect("tokens compile"));
        let config = session_to_config(&session);
        let loaded =
            SessionConfig::from_toml(&config.to_toml().unwrap()).unwrap();
        assert_eq!(loaded.settings.name_filter, ["*.rs re:archive"]);
        assert_eq!(loaded.settings.filter_rules, ["!vendor/*"]);
        assert_eq!(loaded.settings.file_type, "files");
        assert!(loaded.settings.ignore_system);
        assert_eq!(loaded.settings.size_min, Some(10));
        assert_eq!(loaded.settings.size_max, Some(9_000));
        assert_eq!(
            loaded.settings.date_after.as_deref(),
            Some("2026-01-02T03:04:05+00:00")
        );
        assert_eq!(
            loaded.settings.date_before.as_deref(),
            Some("2026-06-07T08:09:10+00:00")
        );
        assert_eq!(loaded.settings.content_filter.as_deref(), Some("TODO"));
        assert_eq!(FilterDef::from_settings(&loaded.settings), def);
    }

    #[test]
    fn empty_filter_leaves_the_filter_settings_unset() {
        // A session without filter must not write any filter fields, so
        // the TOML stays as a GUI without a filter would leave it.
        let config = session_to_config(&dir_session());
        assert!(config.settings.name_filter.is_empty());
        assert!(config.settings.filter_rules.is_empty());
        assert_eq!(config.settings.file_type, "all");
        assert!(!config.settings.ignore_system);
        assert_eq!(config.settings.size_min, None);
        assert_eq!(config.settings.size_max, None);
        assert_eq!(config.settings.date_after, None);
        assert_eq!(config.settings.date_before, None);
        assert_eq!(config.settings.content_filter, None);
    }
}
