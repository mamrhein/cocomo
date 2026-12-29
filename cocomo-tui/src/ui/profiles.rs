// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Connection-profile manager modal (issue #96, phase 1 of #178).
//!
//! The modal edits the app-level
//! [`ProfilesState`](crate::state::ProfilesState): a list page over the
//! stored profiles, an editor page over one draft, and a delete
//! confirmation page. `Esc` backs out one page at a time and closes the
//! modal from the list; the list page keys (`j`/`k` select, `Enter`
//! edit, `n` new, `x` delete) and the editor rows (`Tab` focus, `Ctrl+s`
//! or `Enter` save, the arrows cycle the provider on its row) resolve
//! through [`dispatch_profiles_key`](crate::controller::dispatch_profiles_key).
//!
//! Like [`NewSessionModal`](super::new_session::NewSessionModal) the
//! component is mounted for the app's whole lifetime and returns a
//! zero-sized `Modal` while closed, so its exclusive input layer is
//! open from the first open frame. The editor's text rows are
//! render-only `Input`s (controlled `tui_input` displays): the handler
//! above owns the keys and the focused row's input carries the cursor,
//! which [`move_focus`](crate::state::ProfileEditorDraft::move_focus)
//! parks at the value end. Secrets are never rendered in clear — each
//! value row shows one bullet per character.

use ratatui_kit::{
    crossterm::event::{Event, KeyEventKind},
    prelude::*,
    ratatui::{
        layout::{Constraint, Direction},
        style::{Modifier, Style},
        text::{Line, Span},
        widgets::Padding,
    },
};

use super::{frame::hint_line, theme::CocomoTheme};
use crate::{
    controller::dispatch_profiles_key,
    state::{
        APP_STATE, ProfileEditorDraft, ProfileEditorFocus, ProfilesPage,
        ProfilesState,
    },
};

/// Modal width: wide enough for the widest editor label and value.
const MODAL_WIDTH: u16 = 64;

/// One rendered row of a page: a plain line or a render-only text
/// input. The modal renders one row per element, so the fixed modal
/// height is four (two border rows and the padding) plus the row
/// count.
enum Row {
    Text(Line<'static>),
    Input {
        value: String,
        cursor: usize,
        hide_cursor: bool,
        placeholder: String,
    },
}

/// Profile manager rendered above the active view.
#[component]
pub(super) fn ProfilesModal(
    mut hooks: Hooks,
) -> impl Into<AnyElement<'static>> {
    let app_handle = hooks.use_atom(&APP_STATE);
    let theme = hooks.use_component_theme::<CocomoTheme>();

    // Resolve the modal state; cloning it keeps the read guard from
    // living into the render below.
    let profiles = app_handle.read().profiles.clone();
    let open = profiles.is_some();

    let layer = hooks.use_input_layer(open, true);
    hooks.use_event_handler(
        EventScope::Layer(layer),
        EventPriority::High,
        move |event| {
            let Event::Key(key) = event else {
                return EventResult::Ignored;
            };
            if key.kind != KeyEventKind::Press {
                return EventResult::Ignored;
            }
            // The modal owns its keys; anything it does not claim
            // falls through.
            if dispatch_profiles_key(key) {
                EventResult::Consumed
            } else {
                EventResult::Ignored
            }
        },
    );

    let Some(profiles) = profiles else {
        // Closed: a zero-sized `Modal` instead of a `Fragment` whose
        // default `Fill(1)` height would steal the main view's rows (as
        // in `NewSessionModal`).
        return element!(Modal(open: false)).into_any();
    };

    let (title, hints, rows) = match profiles.page {
        ProfilesPage::List => list_page(&profiles, &theme),
        ProfilesPage::Editor => match profiles.editor.as_ref() {
            // The controller keeps a draft on the editor page; without
            // one the page falls back to the list.
            Some(draft) => editor_page(draft, &profiles, &theme),
            None => list_page(&profiles, &theme),
        },
        ProfilesPage::ConfirmDelete => confirm_page(&profiles, &theme),
    };
    // Two border rows and the padding, plus one row per element.
    let height = 4 + rows.len() as u16;

    element!(
        Modal(
            open: true,
            // Reuse this component's layer; see `FilterPanel`.
            layer: Some(layer),
            width: Constraint::Length(MODAL_WIDTH),
            height: Constraint::Length(height),
        ) {
            Border(
                flex_direction: Direction::Vertical,
                border_style: theme.border,
                top_title: Line::from(format!(" {title} "))
                    .style(theme.title)
                    .centered(),
                bottom_title: hint_line(hints).style(theme.dim).centered(),
                padding: Padding::uniform(1),
            ) {
                for (index, row) in rows.into_iter().enumerate() {
                    match row {
                        Row::Text(line) => {
                            Text(key: index, text: line)
                        }
                        Row::Input {
                            value,
                            cursor,
                            hide_cursor,
                            placeholder,
                        } => {
                            Input(
                                key: index,
                                input: tui_input::Input::new(value)
                                    .with_cursor(cursor),
                                placeholder: placeholder,
                                hide_cursor: hide_cursor,
                            )
                        }
                    }
                }
            }
        }
    )
    .into_any()
}

/// The bottom-border key hints of each page.
fn page_hints(page: ProfilesPage) -> &'static [(&'static str, &'static str)] {
    match page {
        ProfilesPage::List => &[
            ("j/k", "select"),
            ("Enter", "edit"),
            ("n", "new"),
            ("x", "delete"),
            ("Esc", "close"),
        ],
        ProfilesPage::Editor => &[
            ("Tab", "next row"),
            ("Ctrl+s", "save"),
            ("Ctrl+a/x", "secret +/-"),
            ("Esc", "back"),
        ],
        ProfilesPage::ConfirmDelete => {
            &[("y", "delete"), ("n", "cancel"), ("Esc", "back")]
        }
    }
}

/// The inline error line shown above a page's rows, in red like the
/// filter panel's field errors.
fn error_row(error: &str, theme: &CocomoTheme) -> Row {
    Row::Text(Line::from(Span::styled(
        error.to_string(),
        Style::new()
            .fg(theme.status.different)
            .add_modifier(Modifier::BOLD),
    )))
}

/// A row label with the `>` pointer while the row owns the keys (the
/// [`focus_line`](super::filter_panel::focus_line) idiom, over a
/// runtime-built label).
fn label_line(label: &str, focused: bool, theme: &CocomoTheme) -> Row {
    let marker = if focused {
        Span::styled("> ", theme.title)
    } else {
        Span::styled("  ", theme.dim)
    };
    Row::Text(Line::from(vec![marker, Span::raw(format!("{label}:"))]))
}

/// A value line; `dim` renders a row that does not own the keys.
fn value_row(value: String, dim: bool, theme: &CocomoTheme) -> Row {
    let line = if dim {
        Line::styled(value, theme.dim)
    } else {
        Line::raw(value)
    };
    Row::Text(line)
}

/// The list page: one row per profile, the selected one carrying the
/// `>` pointer.
fn list_page(
    profiles: &ProfilesState,
    theme: &CocomoTheme,
) -> (
    &'static str,
    &'static [(&'static str, &'static str)],
    Vec<Row>,
) {
    let mut rows = Vec::new();
    if let Some(error) = &profiles.error {
        rows.push(error_row(error, theme));
    }
    if profiles.profiles.is_empty() {
        rows.push(Row::Text(Line::styled(
            "No profiles yet. Press n to add one.",
            theme.dim,
        )));
    } else {
        for (i, profile) in profiles.profiles.iter().enumerate() {
            let marker = if i == profiles.selected {
                Span::styled("> ", theme.title)
            } else {
                Span::styled("  ", theme.dim)
            };
            rows.push(Row::Text(Line::from(vec![
                marker,
                Span::raw(profile.id.clone()),
                Span::styled(
                    format!(
                        "  {}",
                        cocomo_lib::profile::profile_summary(profile)
                    ),
                    theme.dim,
                ),
            ])));
        }
    }
    ("Connection profiles", page_hints(ProfilesPage::List), rows)
}

/// The editor page: the id, the provider, the provider's fields, and
/// the secret rows for providers that have secrets. Every row is a
/// label line plus a value line; the focused text row's input carries
/// the cursor.
fn editor_page(
    draft: &ProfileEditorDraft,
    profiles: &ProfilesState,
    theme: &CocomoTheme,
) -> (
    &'static str,
    &'static [(&'static str, &'static str)],
    Vec<Row>,
) {
    let mut rows = Vec::new();
    if let Some(error) = &profiles.error {
        rows.push(error_row(error, theme));
    }

    // The id row: editable for a new profile, read-only once stored
    // (the store keys everything, including the secret encryption, by
    // id), so a stored id never shows a cursor.
    let id_focused = draft.focus == ProfileEditorFocus::Id && !draft.existing;
    rows.push(label_line("Id", id_focused, theme));
    if draft.existing {
        rows.push(value_row(draft.id.clone(), false, theme));
    } else {
        rows.push(Row::Input {
            value: draft.id.clone(),
            cursor: draft.id_cursor,
            hide_cursor: !id_focused,
            placeholder: "(required)".to_string(),
        });
    }

    // The provider row: the arrow keys cycle the kind while it is
    // focused.
    let provider_focused = draft.focus == ProfileEditorFocus::Provider;
    rows.push(label_line("Provider", provider_focused, theme));
    rows.push(Row::Text(Line::styled(
        format!("< {} >", draft.provider_type),
        if provider_focused {
            theme.title
        } else {
            Style::default()
        },
    )));

    // The provider's field rows: text values as inputs, switches as
    // `[ true ]` lines the arrows toggle.
    for (i, field) in draft.fields.iter().enumerate() {
        let focused = draft.focus == ProfileEditorFocus::Field(i);
        rows.push(label_line(field.label, focused, theme));
        match field.kind {
            cocomo_lib::profile::FieldKind::Text => {
                rows.push(Row::Input {
                    value: field.value.clone(),
                    cursor: field.cursor,
                    hide_cursor: !focused,
                    placeholder: String::new(),
                });
            }
            cocomo_lib::profile::FieldKind::Bool { .. } => {
                rows.push(Row::Text(Line::styled(
                    format!("[ {} ]", field.value),
                    if focused {
                        theme.title
                    } else {
                        Style::default()
                    },
                )));
            }
        }
    }

    // The secret rows, values never in clear: the value input shows
    // one bullet per character, so its cursor lands on the right
    // bullet. Names are free-form text (the provider's suggestions
    // are pre-filled); the value row keeps its own cursor.
    if !draft.secrets.is_empty() {
        for (i, secret) in draft.secrets.iter().enumerate() {
            let name_focused =
                draft.focus == ProfileEditorFocus::SecretName(i);
            rows.push(label_line(
                &format!("Secret {} name", i + 1),
                name_focused,
                theme,
            ));
            rows.push(Row::Input {
                value: secret.name.clone(),
                cursor: secret.name_cursor,
                hide_cursor: !name_focused,
                placeholder: "(name)".to_string(),
            });
            let value_focused =
                draft.focus == ProfileEditorFocus::SecretValue(i);
            rows.push(label_line(
                &format!("Secret {} value", i + 1),
                value_focused,
                theme,
            ));
            let masked: String =
                std::iter::repeat_n('•', secret.value.chars().count())
                    .collect();
            rows.push(Row::Input {
                cursor: secret.cursor.min(masked.chars().count()),
                hide_cursor: !value_focused,
                placeholder: "(not set)".to_string(),
                value: masked,
            });
        }
    }

    let title = if draft.existing {
        "Edit profile"
    } else {
        "New profile"
    };
    (title, page_hints(ProfilesPage::Editor), rows)
}

/// The delete confirmation page.
fn confirm_page(
    profiles: &ProfilesState,
    theme: &CocomoTheme,
) -> (
    &'static str,
    &'static [(&'static str, &'static str)],
    Vec<Row>,
) {
    let mut rows = Vec::new();
    if let Some(error) = &profiles.error {
        rows.push(error_row(error, theme));
    }
    match &profiles.pending_delete {
        Some(id) => {
            rows.push(Row::Text(Line::from(format!(
                "Delete profile \"{id}\"?"
            ))));
            rows.push(Row::Text(Line::styled(
                "This cannot be undone.",
                theme.dim,
            )));
        }
        None => {
            rows.push(Row::Text(Line::styled(
                "Nothing to delete.",
                theme.dim,
            )));
        }
    }
    (
        "Delete profile",
        page_hints(ProfilesPage::ConfirmDelete),
        rows,
    )
}

#[cfg(test)]
mod tests {
    use ratatui_kit::{ratatui::buffer::Buffer, test_util::render_frames};

    use super::*;
    use crate::{
        profiles::ProfileManager,
        state::{AppState, ProfileEditorDraft, ProfilesState},
        ui::theme::cocomo_palette,
    };

    /// A manager backed by a temp file with a known master key; the
    /// store file must outlive the test's renders.
    fn manager() -> (tempfile::TempDir, ProfileManager) {
        let dir = tempfile::tempdir().unwrap();
        let mgr = ProfileManager::new_with_key(
            dir.path().join("profiles.toml"),
            vec![0xaau8; 32],
        );
        (dir, mgr)
    }

    /// Flatten a rendered buffer to text, for `contains` assertions.
    fn buf_text(buf: &Buffer) -> String {
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    /// Render the modal into a buffer sized to a generous terminal.
    fn render(profiles: ProfilesState) -> Buffer {
        let mut app = AppState::new();
        app.profiles = Some(profiles);
        APP_STATE.set(app);
        render_frames(
            element!(PaletteProvider(palette: cocomo_palette()) {
                ProfilesModal()
            }),
            80,
            30,
            1,
        )
    }

    #[test]
    fn the_closed_modal_renders_nothing() {
        let mut app = AppState::new();
        app.profiles = None;
        APP_STATE.set(app);
        let text = buf_text(&render_frames(
            element!(PaletteProvider(palette: cocomo_palette()) {
                ProfilesModal()
            }),
            80,
            30,
            1,
        ));
        assert!(
            !text.contains("Connection profiles"),
            "closed modal must not render:\n{text}"
        );
    }

    #[test]
    fn the_list_page_shows_the_profiles_and_hints() {
        let (_dir, mgr) = manager();
        let mut profile =
            cocomo_lib::Profile::new("dev", cocomo_lib::ProviderType::Ftp);
        profile.set_setting("host".to_string(), "dev.example.com".to_string());
        mgr.add(profile).unwrap();
        let state = ProfilesState::new(mgr).unwrap();
        let text = buf_text(&render(state));
        assert!(
            text.contains("Connection profiles"),
            "title missing:\n{text}"
        );
        assert!(text.contains("> dev"), "selection marker missing:\n{text}");
        assert!(text.contains("dev.example.com"), "summary missing:\n{text}");
        assert!(text.contains("select"), "key hints missing:\n{text}");
    }

    #[test]
    fn the_empty_list_page_shows_the_hint() {
        let (_dir, mgr) = manager();
        let state = ProfilesState::new(mgr).unwrap();
        let text = buf_text(&render(state));
        assert!(
            text.contains("No profiles yet"),
            "empty hint missing:\n{text}"
        );
    }

    #[test]
    fn the_editor_page_shows_the_draft_rows() {
        let mut draft = ProfileEditorDraft::new(cocomo_lib::ProviderType::S3);
        draft.id = "store".into();
        let (_dir, mgr) = manager();
        let mut state = ProfilesState::new(mgr).unwrap();
        state.page = ProfilesPage::Editor;
        state.editor = Some(draft);
        let text = buf_text(&render(state));
        assert!(text.contains("New profile"), "title missing:\n{text}");
        assert!(
            text.contains("> Id:") && text.contains("store"),
            "focused id row missing:\n{text}"
        );
        assert!(text.contains("< s3 >"), "provider display missing:\n{text}");
        assert!(text.contains("Bucket"), "bucket row missing:\n{text}");
        // S3 has no secrets, so no secret rows.
        assert!(
            !text.contains("Secret 1"),
            "S3 must not show secret rows:\n{text}"
        );
    }

    #[test]
    fn the_editor_page_shows_suggested_secret_rows() {
        let mut draft =
            ProfileEditorDraft::new(cocomo_lib::ProviderType::Sftp);
        draft.id = "srv".into();
        let (_dir, mgr) = manager();
        let mut state = ProfilesState::new(mgr).unwrap();
        state.page = ProfilesPage::Editor;
        state.editor = Some(draft);
        let text = buf_text(&render(state));
        // SFTP suggests both secret names, each as a name row and a
        // value row.
        assert!(
            text.contains("Secret 1 name") && text.contains("Secret 2 name"),
            "suggested secret rows missing:\n{text}"
        );
        assert!(text.contains("password"), "password row missing:\n{text}");
        assert!(text.contains("key_file"), "key_file row missing:\n{text}");
        assert!(
            text.contains("(not set)"),
            "empty secret value placeholder missing:\n{text}"
        );
    }

    #[test]
    fn the_editor_page_masks_the_secret_values() {
        let mut draft = ProfileEditorDraft::new(cocomo_lib::ProviderType::Ftp);
        draft.id = "dev".into();
        draft.secrets[0].value = "sup3r-s3cr3t".into();
        let (_dir, mgr) = manager();
        let mut state = ProfilesState::new(mgr).unwrap();
        state.page = ProfilesPage::Editor;
        state.editor = Some(draft);
        let text = buf_text(&render(state));
        assert!(
            text.contains("Secret 1 value"),
            "value row missing:\n{text}"
        );
        assert!(text.contains("••••••••••••"), "mask missing:\n{text}");
        assert!(
            !text.contains("sup3r-s3cr3t"),
            "the secret must never render in clear:\n{text}"
        );
    }

    #[test]
    fn the_editor_page_keeps_a_stored_id_read_only() {
        let profile =
            cocomo_lib::Profile::new("dev", cocomo_lib::ProviderType::Local);
        let (_dir, mgr) = manager();
        mgr.add(profile).unwrap();
        let stored = mgr.get_decrypted("dev").unwrap();
        let mut state = ProfilesState::new(mgr).unwrap();
        state.editor = Some(ProfileEditorDraft::from_profile(stored));
        state.page = ProfilesPage::Editor;
        let text = buf_text(&render(state));
        assert!(text.contains("Edit profile"), "title missing:\n{text}");
        assert!(
            text.contains("  Id:"),
            "the stored id row must not carry the pointer:\n{text}"
        );
        assert!(text.contains("dev"), "stored id missing:\n{text}");
    }

    #[test]
    fn the_confirm_page_names_the_pending_profile() {
        let (_dir, mgr) = manager();
        let mut state = ProfilesState::new(mgr).unwrap();
        state.pending_delete = Some("dev".into());
        state.page = ProfilesPage::ConfirmDelete;
        let text = buf_text(&render(state));
        assert!(
            text.contains("Delete profile \"dev\""),
            "confirmation text missing:\n{text}"
        );
        assert!(
            text.contains("cannot be undone"),
            "warning missing:\n{text}"
        );
    }
}
