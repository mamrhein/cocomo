// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Application options: the personalization layer of spec section 7.
//!
//! [`AppOptions`] is a gpui global holding the user's preferences — startup
//! behavior, global row-color overrides, and per-command visibility and
//! key bindings. It persists as JSON next to the workspace file, and the
//! Tools → Options dialog edits a working copy that is only applied when
//! the user confirms.

use std::{collections::HashMap, path::PathBuf};

use anyhow::{Context as _, Result};
use cocomo_lib::{
    ColorOverrides, CopyOptions, compare_defaults, copy_defaults,
    create_private_dir, set_compare_defaults, set_copy_defaults,
};
use gpui::{
    AnyElement, App, AppContext as _, ElementId, Entity, FontWeight, Rgba,
    SharedString, TestSupportExt as _, Window,
    base::Selectable as _,
    component::{
        ActiveTheme, Sizable as _, Theme, WindowExt as _,
        button::{Button, ButtonVariants as _},
        checkbox::Checkbox,
        h_flex,
        input::{Input, InputState},
        label::Label,
        switch::Switch,
        v_flex,
    },
    div,
    prelude::*,
};
use serde::{Deserialize, Serialize};

use crate::{commands, log, menus};

// ---------------------------------------------------------------------------
// Options model
// ---------------------------------------------------------------------------

/// How one command appears to the user.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CommandSetting {
    /// Whether the command's menu item and toolbar button are shown.
    #[serde(default = "default_true")]
    pub visible: bool,
    /// The user's key binding, when it replaces the default.
    #[serde(default)]
    pub binding: Option<String>,
}

impl Default for CommandSetting {
    fn default() -> Self {
        Self {
            visible: true,
            binding: None,
        }
    }
}

fn default_true() -> bool {
    true
}

/// Which light/dark mode the app uses.
///
/// gpui-component's `ThemeMode` has only `Light` and `Dark`; following
/// the OS is resolved by the application against the platform
/// appearance (see [`crate::theme`]).
#[derive(
    Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize,
)]
#[serde(rename_all = "lowercase")]
pub enum ThemePreference {
    /// Follow the operating system's light/dark setting.
    #[default]
    System,
    /// Always light, regardless of the OS.
    Light,
    /// Always dark, regardless of the OS.
    Dark,
}

impl ThemePreference {
    /// Display label for the Options dialog.
    pub fn label(self) -> &'static str {
        match self {
            Self::System => "Follow system",
            Self::Light => "Light",
            Self::Dark => "Dark",
        }
    }
}

/// The theme preferences in display order.
const THEME_PREFERENCES: [ThemePreference; 3] = [
    ThemePreference::System,
    ThemePreference::Light,
    ThemePreference::Dark,
];

/// What a window does once its last tab has closed.
///
/// A window is never left showing the closed tab's view under an empty tab
/// bar; the preference decides which of the two honest outcomes it takes
/// instead (see [`crate::session_manager::GuiSessionManager`]).
#[derive(
    Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum LastTabAction {
    /// Keep the window open and show the Home launcher.
    #[default]
    ShowHome,
    /// Close the window. Since the app quits when its last window closes,
    /// this ends the run when the window was the only one.
    CloseWindow,
}

impl LastTabAction {
    /// Display label for the Options dialog.
    pub fn label(self) -> &'static str {
        match self {
            Self::ShowHome => "Show Home",
            Self::CloseWindow => "Close the window",
        }
    }
}

/// The last-tab actions in display order.
const LAST_TAB_ACTIONS: [LastTabAction; 2] =
    [LastTabAction::ShowHome, LastTabAction::CloseWindow];

/// The persisted application preferences.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AppOptions {
    /// Reopen the last workspace's windows and tabs at launch.
    #[serde(default = "default_true")]
    pub restore_workspace_on_launch: bool,
    /// Snapshot dirty sessions periodically so a crash loses little work.
    #[serde(default = "default_true")]
    pub auto_save_sessions: bool,
    /// Merge the shared toolbar row and the view's row 2 into a single
    /// horizontal row instead of stacking them.
    #[serde(default)]
    pub single_row_toolbar: bool,
    /// What happens when the last tab of a window closes.
    #[serde(default)]
    pub last_tab_action: LastTabAction,
    /// Which light/dark mode to use.
    #[serde(default)]
    pub theme: ThemePreference,
    /// Global row-color overrides (spec section 7.1).
    #[serde(default)]
    pub colors: ColorOverrides,
    /// Per-command personalization, keyed by command id.
    #[serde(default)]
    pub commands: HashMap<String, CommandSetting>,
    /// Named folder-sync presets, run from the sync view's toolbar.
    #[serde(default)]
    pub sync_presets: Vec<crate::sync_presets::SyncPreset>,
}

impl Default for AppOptions {
    fn default() -> Self {
        // A derived `Default` would make the bools `false`, silently
        // disabling restore and auto-save on first launch.
        Self {
            restore_workspace_on_launch: true,
            auto_save_sessions: true,
            single_row_toolbar: false,
            last_tab_action: LastTabAction::default(),
            theme: ThemePreference::default(),
            colors: ColorOverrides::default(),
            commands: HashMap::new(),
            sync_presets: Vec::new(),
        }
    }
}

impl AppOptions {
    /// Whether `id`'s menu item and toolbar button should be shown.
    pub fn command_visible(&self, id: &str) -> bool {
        self.commands.get(id).is_none_or(|c| c.visible)
    }

    /// The effective binding for `id`: the user's override when set.
    ///
    /// `Some("")` means the user explicitly unbound the command.
    pub fn command_binding(&self, id: &str) -> Option<&str> {
        self.commands.get(id)?.binding.as_deref()
    }
}

impl gpui::Global for AppOptions {}

// ---------------------------------------------------------------------------
// Persistence
// ---------------------------------------------------------------------------

/// Path of the options file, next to the workspace file.
///
/// # Errors
///
/// Returns an error when the configuration directory cannot be resolved to
/// a safe path.
pub fn options_path() -> Result<PathBuf> {
    let workspace_path = crate::workspace::workspace_path()?;
    let dir = workspace_path.parent().with_context(|| {
        format!(
            "workspace path {} has no parent directory",
            workspace_path.display()
        )
    })?;
    Ok(dir.join("options.json"))
}

/// Load the persisted options, falling back to the defaults.
///
/// A corrupt file is treated as absent: preferences must never prevent
/// the application from starting.
pub fn load_options() -> AppOptions {
    let Ok(path) = options_path() else {
        return AppOptions::default();
    };
    fs_err::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// Persist `options`, creating the config directory as needed.
pub fn save_options(options: &AppOptions) -> Result<()> {
    let path = options_path()?;
    if let Some(parent) = path.parent() {
        create_private_dir(parent).with_context(|| {
            format!("failed to create config directory: {:?}", parent)
        })?;
    }
    let text = serde_json::to_string_pretty(options)
        .context("failed to serialize the options")?;
    fs_err::write(&path, text)
        .with_context(|| format!("failed to write options: {:?}", path))?;
    Ok(())
}

/// Install the options global, loading it from disk.
pub fn init_global(cx: &mut App) {
    cx.set_global(load_options());
}

/// Whether the command is shown, reading the options global.
pub fn command_visible(id: &str, cx: &App) -> bool {
    cx.global::<AppOptions>().command_visible(id)
}

// ---------------------------------------------------------------------------
// Options dialog
// ---------------------------------------------------------------------------

/// The dialog's page tabs, in order.
const PAGES: [&str; 3] = ["General", "Colors", "Commands"];

/// Index of the Colors page in [`PAGES`].
const COLORS_PAGE: usize = 1;

/// Index of the Commands page in [`PAGES`].
const COMMANDS_PAGE: usize = 2;

/// The color fields of the Colors page, in display order.
const COLOR_FIELDS: [(&str, &str); 4] = [
    ("important", "Important difference"),
    ("minor", "Minor difference"),
    ("orphan", "Orphan entry"),
    ("other_side", "Older side"),
];

/// Working state of an open Options dialog.
///
/// The dialog builder re-runs on every layer rebuild, so the edited values
/// and their input entities live here rather than in the builder closure.
struct OptionsDraft {
    /// Index into [`PAGES`].
    page: usize,
    /// The copy being edited; only applied on OK.
    working: AppOptions,
    /// Drafted global copy defaults. They live in the lib's shared
    /// `config.toml` (the TUI edits the same section), not in
    /// [`AppOptions`], so they are drafted alongside it.
    copy: CopyOptions,
    /// Drafted global "Follow links" comparison default. Like
    /// [`Self::copy`] it lives in the shared `config.toml` under
    /// `[compare]`, so it is drafted alongside the copy defaults.
    follow_links: bool,
    /// Color inputs, created on first visit of the Colors page.
    color_inputs: Option<HashMap<String, Entity<InputState>>>,
    /// Binding inputs, created on first visit of the Commands page.
    binding_inputs: Option<HashMap<String, Entity<InputState>>>,
    /// Validation problems that belong to one field, keyed
    /// `"color:<key>"` for a [`COLOR_FIELDS`] entry or
    /// `"binding:<command id>"`. They render under the row they describe;
    /// [`Self::message`] keeps the dialog-wide summary.
    errors: HashMap<String, SharedString>,
    /// Validation problem to show in the footer, if any.
    message: Option<SharedString>,
}

/// Open the Tools → Options dialog in the given window.
pub fn open_options_dialog(window: &mut Window, cx: &mut App) {
    let working = cx.global::<AppOptions>().clone();
    // An unreadable `config.toml` starts the draft from the built-in
    // defaults; saving still reports a write failure.
    let copy = copy_defaults().unwrap_or_default();
    let follow_links = compare_defaults().unwrap_or_default();
    let draft = cx.new(|_| OptionsDraft {
        page: 0,
        working,
        copy,
        follow_links,
        color_inputs: None,
        binding_inputs: None,
        errors: HashMap::new(),
        message: None,
    });
    window.open_dialog(cx, move |dialog, window, cx| {
        let (page, message) = {
            let d = draft.read(cx);
            (d.page, d.message.clone())
        };

        let tabs = h_flex().gap_1().children(PAGES.iter().enumerate().map(
            |(i, title)| {
                let draft_tab = draft.clone();
                let title: SharedString = (*title).into();
                Button::new(("options_page", i))
                    .label(title.clone())
                    .ghost()
                    .small()
                    .selected(i == page)
                    .accessibility_label(title)
                    .on_click(move |_, _, cx| {
                        draft_tab.update(cx, |d, cx| {
                            d.page = i;
                            d.message = None;
                            d.errors.clear();
                            cx.notify();
                        });
                    })
            },
        ));

        let body = match page {
            COLORS_PAGE => render_colors_page(&draft, window, cx),
            COMMANDS_PAGE => render_commands_page(&draft, window, cx),
            _ => render_general_page(&draft, cx),
        };

        let footer_message = message.map(|text| {
            div()
                .id("options_message")
                .text_xs()
                .text_color(cx.theme().danger)
                .test_support()
                .child(text)
        });

        let draft_ok = draft.clone();
        dialog
            .title("Options")
            .child(v_flex().gap_3().child(tabs).child(body))
            .footer(
                h_flex()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .children(footer_message)
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new("options_cancel")
                                    .label("Cancel")
                                    .on_click(|_, window, cx| {
                                        window.close_dialog(cx);
                                    }),
                            )
                            .child(
                                Button::new("options_ok")
                                    .label("Save")
                                    .primary()
                                    .on_click(move |_, window, cx| {
                                        // A rejected draft keeps the
                                        // dialog open so the inline
                                        // messages next to its rows are
                                        // actually seen.
                                        if apply_options(draft_ok.clone(), cx)
                                        {
                                            window.close_dialog(cx);
                                        }
                                    }),
                            ),
                    ),
            )
    });
}

/// Page 1: startup and persistence behavior.
fn render_general_page(draft: &Entity<OptionsDraft>, cx: &App) -> AnyElement {
    let restore = draft.read(cx).working.restore_workspace_on_launch;
    let auto_save = draft.read(cx).working.auto_save_sessions;
    let single_row = draft.read(cx).working.single_row_toolbar;

    let restore_switch = {
        let draft_restore = draft.clone();
        Switch::new("options_restore_workspace")
            .label("Restore the last workspace at launch")
            .checked(restore)
            .on_click(move |checked, _, cx| {
                let checked = *checked;
                draft_restore.update(cx, |d, cx| {
                    d.working.restore_workspace_on_launch = checked;
                    cx.notify();
                });
            })
    };
    let auto_save_switch = {
        let draft_save = draft.clone();
        Switch::new("options_auto_save")
            .label("Auto-save unsaved sessions")
            .checked(auto_save)
            .on_click(move |checked, _, cx| {
                let checked = *checked;
                draft_save.update(cx, |d, cx| {
                    d.working.auto_save_sessions = checked;
                    cx.notify();
                });
            })
    };

    let single_row_switch = {
        let draft_row = draft.clone();
        Switch::new("options_single_row_toolbar")
            .label("Show toolbars in a single row")
            .checked(single_row)
            .on_click(move |checked, _, cx| {
                let checked = *checked;
                draft_row.update(cx, |d, cx| {
                    d.working.single_row_toolbar = checked;
                    cx.notify();
                });
            })
    };

    let theme = draft.read(cx).working.theme;
    let theme_row = {
        let draft_theme = draft.clone();
        h_flex()
            .items_center()
            .gap_2()
            .child(Label::new("Theme:").text_sm())
            .children(THEME_PREFERENCES.iter().enumerate().map(|(i, pref)| {
                let pref = *pref;
                let draft_btn = draft_theme.clone();
                Button::new(("options_theme", i))
                    .label(pref.label())
                    .ghost()
                    .small()
                    .selected(pref == theme)
                    .accessibility_label(pref.label())
                    .on_click(move |_, _, cx| {
                        draft_btn.update(cx, |d, cx| {
                            d.working.theme = pref;
                            cx.notify();
                        });
                    })
            }))
    };

    let last_tab_action = draft.read(cx).working.last_tab_action;
    let last_tab_row = {
        let draft_action = draft.clone();
        h_flex()
            .items_center()
            .gap_2()
            .child(Label::new("When the last tab closes:").text_sm())
            .children(LAST_TAB_ACTIONS.iter().enumerate().map(
                |(i, action)| {
                    let action = *action;
                    let draft_btn = draft_action.clone();
                    Button::new(("options_last_tab_action", i))
                        .label(action.label())
                        .ghost()
                        .small()
                        .selected(action == last_tab_action)
                        .accessibility_label(action.label())
                        .on_click(move |_, _, cx| {
                            draft_btn.update(cx, |d, cx| {
                                d.working.last_tab_action = action;
                                cx.notify();
                            });
                        })
                },
            ))
    };

    // The global comparison defaults, shared with the TUI through the
    // lib's `config.toml`. Folder sessions override them in their rules.
    let follow_links = draft.read(cx).follow_links;
    let compare_heading = div()
        .text_xs()
        .font_weight(FontWeight::BOLD)
        .text_color(cx.theme().muted_foreground)
        .child("Compare");
    let follow_links_switch = {
        let draft_links = draft.clone();
        Switch::new("options_compare_follow_links")
            .label("Follow symbolic links")
            .checked(follow_links)
            .on_click(move |checked, _, cx| {
                let checked = *checked;
                draft_links.update(cx, |d, cx| {
                    d.follow_links = checked;
                    cx.notify();
                });
            })
    };

    // The global copy defaults, shared with the TUI through the lib's
    // `config.toml`. Folder sessions override them in their rules.
    let copy = draft.read(cx).copy;
    let copy_switch = |id: &'static str,
                       label: &'static str,
                       checked: bool,
                       field: fn(&mut CopyOptions, bool),
                       draft: &Entity<OptionsDraft>| {
        let draft_switch = draft.clone();
        Switch::new(id).label(label).checked(checked).on_click(
            move |checked, _, cx| {
                let checked = *checked;
                draft_switch.update(cx, |d, cx| {
                    field(&mut d.copy, checked);
                    cx.notify();
                });
            },
        )
    };
    let copy_heading = div()
        .text_xs()
        .font_weight(FontWeight::BOLD)
        .text_color(cx.theme().muted_foreground)
        .child("Copy");
    let preserve_links_switch = copy_switch(
        "options_copy_preserve_links",
        "Preserve symbolic and hard links",
        copy.preserve_links,
        |options, checked| options.preserve_links = checked,
        draft,
    );
    let preserve_mode_switch = copy_switch(
        "options_copy_preserve_mode",
        "Preserve permissions and attributes",
        copy.preserve_mode,
        |options, checked| options.preserve_mode = checked,
        draft,
    );
    let preserve_timestamps_switch = copy_switch(
        "options_copy_preserve_timestamps",
        "Preserve timestamps",
        copy.preserve_timestamps,
        |options, checked| options.preserve_timestamps = checked,
        draft,
    );

    v_flex()
        .gap_3()
        .child(restore_switch)
        .child(auto_save_switch)
        .child(
            div()
                .id("options_auto_save_help")
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .test_support()
                .child(
                    "Auto-save writes a snapshot of open sessions so an \
                     unexpected quit can be recovered at the next launch.",
                ),
        )
        .child(single_row_switch)
        .child(theme_row)
        .child(last_tab_row)
        .child(div().w_full().h_px().bg(cx.theme().border))
        .child(compare_heading)
        .child(follow_links_switch)
        .child(
            div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(
                    "Followed links are compared as the nodes they finally \
                     point to; a folder session overrides this in its rules \
                     dialog.",
                ),
        )
        .child(div().w_full().h_px().bg(cx.theme().border))
        .child(copy_heading)
        .child(preserve_links_switch)
        .child(preserve_mode_switch)
        .child(preserve_timestamps_switch)
        .child(
            div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(
                    "A folder session overrides these defaults in its rules \
                     dialog.",
                ),
        )
        .into_any_element()
}

/// Page 2: the global row-color overrides.
fn render_colors_page(
    draft: &Entity<OptionsDraft>,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let inputs = ensure_color_inputs(draft, window, cx);
    let errors = draft.read(cx).errors.clone();
    let theme = cx.theme();

    v_flex()
        .gap_2()
        .child(div().text_xs().text_color(theme.muted_foreground).child(
            "Hex colors (#rrggbb) that override the theme for every view. A \
             session's own colors take precedence. Leave a field empty to \
             keep the theme color.",
        ))
        .children(COLOR_FIELDS.iter().map(|(key, label)| {
            let input = inputs
                .get(*key)
                .cloned()
                .expect("color inputs created above");
            let error =
                errors.get(&format!("color:{key}")).cloned().map(|text| {
                    // The message belongs under the input, not under the
                    // label, so it repeats the label column as a spacer
                    // instead of hardcoding its width.
                    h_flex()
                        .gap_2()
                        .child(div().w_40().flex_shrink_0())
                        .child(div().flex_1().min_w_0().child(inline_error(
                            format!("options_color_error_{key}"),
                            text,
                            theme,
                        )))
                        .into_any_element()
                });
            v_flex()
                .gap_1()
                .child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .w_40()
                                .flex_shrink_0()
                                .child(Label::new(*label)),
                        )
                        .child(div().flex_1().min_w_0().child(
                            Input::new(&input).small().id(ElementId::Name(
                                format!("options_color_{key}").into(),
                            )),
                        )),
                )
                .children(error)
                .into_any_element()
        }))
        .into_any_element()
}

/// Page 3: command visibility and key bindings.
fn render_commands_page(
    draft: &Entity<OptionsDraft>,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let inputs = ensure_binding_inputs(draft, window, cx);
    let errors = draft.read(cx).errors.clone();
    let theme = cx.theme();
    let specs = commands::all_commands();

    let mut rows: Vec<gpui::AnyElement> = Vec::new();
    let mut category: Option<&str> = None;
    for spec in specs {
        if category != Some(spec.category) {
            category = Some(spec.category);
            rows.push(
                div()
                    .pt_2()
                    .text_xs()
                    .font_weight(FontWeight::BOLD)
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(spec.category))
                    .into_any_element(),
            );
        }
        let visible = draft.read(cx).working.command_visible(spec.id);
        let draft_row = draft.clone();
        let id = spec.id;
        let checkbox = Checkbox::new(ElementId::Name(
            format!("options_visible_{}", spec.id).into(),
        ))
        .checked(visible)
        .accessibility_label(format!("Show {}", spec.label))
        .on_click(move |checked, _, cx| {
            let checked = *checked;
            draft_row.update(cx, |d, cx| {
                d.working
                    .commands
                    .entry(id.to_string())
                    .or_default()
                    .visible = checked;
                cx.notify();
            });
        });

        let binding_cell = if let Some(input) = inputs.get(spec.id) {
            div()
                .w_32()
                .flex_shrink_0()
                .child(Input::new(input).small().id(ElementId::Name(
                    format!("options_binding_{}", spec.id).into(),
                )))
        } else {
            div().w_32().flex_shrink_0()
        };

        let row = h_flex()
            .items_center()
            .gap_2()
            .child(checkbox)
            .child(div().flex_1().min_w_0().child(Label::new(spec.label)))
            .child(binding_cell)
            .into_any_element();
        // A rejected sequence is shown under the row that carries it,
        // inside the scroll container, so the message travels with the
        // command it belongs to.
        match errors.get(&format!("binding:{}", spec.id)).cloned() {
            Some(text) => rows.push(
                v_flex()
                    .gap_0p5()
                    .child(row)
                    .child(inline_error(
                        format!("options_binding_error_{}", spec.id),
                        text,
                        theme,
                    ))
                    .into_any_element(),
            ),
            None => rows.push(row),
        }
    }

    v_flex()
        .gap_1()
        .child(div().text_xs().text_color(theme.muted_foreground).child(
            "Hide commands you never use, or rebind them. Press Enter in a \
             binding field to apply it; an invalid sequence is reported when \
             you click OK.",
        ))
        .child(
            div()
                .id("options-commands-scroll")
                .h_80()
                .overflow_y_scroll()
                .pr_2()
                .child(v_flex().gap_0p5().children(rows)),
        )
        .into_any_element()
}

/// Create the color inputs once, seeded from the working options.
fn ensure_color_inputs(
    draft: &Entity<OptionsDraft>,
    window: &mut Window,
    cx: &mut App,
) -> HashMap<String, Entity<InputState>> {
    let existing = draft.read(cx).color_inputs.clone();
    if let Some(inputs) = existing {
        return inputs;
    }
    let seeded = color_values(&draft.read(cx).working.colors);
    let inputs: HashMap<String, Entity<InputState>> = seeded
        .into_iter()
        .map(|(key, value)| {
            let input = cx.new(|cx| {
                let mut state =
                    InputState::new(window, cx).placeholder("#rrggbb");
                if !value.is_empty() {
                    state.set_value(value, window, cx);
                }
                state
            });
            (key, input)
        })
        .collect();
    draft.update(cx, |d, _| d.color_inputs = Some(inputs.clone()));
    inputs
}

/// Create the binding inputs once, seeded from the effective bindings.
fn ensure_binding_inputs(
    draft: &Entity<OptionsDraft>,
    window: &mut Window,
    cx: &mut App,
) -> HashMap<String, Entity<InputState>> {
    let existing = draft.read(cx).binding_inputs.clone();
    if let Some(inputs) = existing {
        return inputs;
    }
    let seeds: Vec<(String, String)> = commands::all_commands()
        .into_iter()
        .filter(|spec| spec.is_bindable())
        .map(|spec| {
            let value = draft
                .read(cx)
                .working
                .command_binding(spec.id)
                .or(spec.default_binding)
                .unwrap_or_default()
                .to_string();
            (spec.id.to_string(), value)
        })
        .collect();
    let inputs: HashMap<String, Entity<InputState>> = seeds
        .into_iter()
        .map(|(id, value)| {
            let input = cx.new(|cx| {
                let mut state =
                    InputState::new(window, cx).placeholder("Unbound");
                if !value.is_empty() {
                    state.set_value(value, window, cx);
                }
                state
            });
            (id, input)
        })
        .collect();
    draft.update(cx, |d, _| d.binding_inputs = Some(inputs.clone()));
    inputs
}

/// Validate the draft, then persist and apply it.
///
/// Returns whether the draft was applied. Every invalid color and every
/// invalid binding is reported before anything is written, so a typo
/// never silently drops a preference and one bad field cannot hide
/// another.
fn apply_options(draft: Entity<OptionsDraft>, cx: &mut App) -> bool {
    let (working, copy, follow_links, color_inputs, binding_inputs) = {
        let d = draft.read(cx);
        (
            d.working.clone(),
            d.copy,
            d.follow_links,
            d.color_inputs.clone(),
            d.binding_inputs.clone(),
        )
    };

    let mut errors: HashMap<String, SharedString> = HashMap::new();
    // The page and text of the first problem, in display order. The
    // footer quotes that text and its page comes into view, so a user
    // who clicked Save from elsewhere still sees why nothing was saved.
    let mut first: Option<(usize, SharedString)> = None;

    let mut colors = ColorOverrides::default();
    if let Some(inputs) = &color_inputs {
        // `COLOR_FIELDS` rather than the inputs' map order, so the
        // reported "first" problem is stable.
        for (key, _) in COLOR_FIELDS {
            let Some(input) = inputs.get(key) else {
                continue;
            };
            let value = input.read(cx).value().trim().to_string();
            if value.is_empty() {
                continue;
            }
            if let Err(e) = Rgba::try_from(value.as_str()) {
                let text: SharedString =
                    format!("\"{value}\" is not a valid color. {e}").into();
                first.get_or_insert((COLORS_PAGE, text.clone()));
                errors.insert(format!("color:{key}"), text);
                continue;
            }
            match key {
                "important" => colors.important = Some(value),
                "minor" => colors.minor = Some(value),
                "orphan" => colors.orphan = Some(value),
                "other_side" => colors.other_side = Some(value),
                _ => {}
            }
        }
    }

    let mut options = working;
    options.colors = colors;
    if let Some(inputs) = &binding_inputs {
        for spec in commands::all_commands() {
            let Some(input) = inputs.get(spec.id) else {
                continue;
            };
            let value = input.read(cx).value().trim().to_string();
            if value.is_empty() {
                // An empty field means "unbound". The sentinel empty
                // override tells the keymap rebuild to drop the default
                // binding without adding a replacement.
                options
                    .commands
                    .entry(spec.id.to_string())
                    .or_default()
                    .binding = Some(String::new());
                continue;
            }
            if let Err(message) = commands::parse_binding(&spec, &value, cx) {
                let text: SharedString = message.into();
                first.get_or_insert((COMMANDS_PAGE, text.clone()));
                errors.insert(format!("binding:{}", spec.id), text);
                continue;
            }
            options
                .commands
                .entry(spec.id.to_string())
                .or_default()
                .binding = Some(value);
        }
    }

    if !errors.is_empty() {
        let (page, message) =
            first.expect("a non-empty error map carries its first message");
        draft.update(cx, |d, cx| {
            d.errors = errors;
            d.message = Some(message);
            d.page = page;
            cx.notify();
        });
        return false;
    }

    if let Err(e) = save_options(&options) {
        set_message(&draft, format!("Couldn't save the options. {e}"), cx);
        return false;
    }
    // The copy defaults go to the lib's shared `config.toml`; a failed
    // write keeps the dialog open so the change is not silently lost.
    if let Err(e) = set_copy_defaults(&copy) {
        set_message(
            &draft,
            format!("Couldn't save the copy defaults. {e}"),
            cx,
        );
        return false;
    }
    // The "Follow links" default shares the same `config.toml`.
    if let Err(e) = set_compare_defaults(follow_links) {
        set_message(
            &draft,
            format!("Couldn't save the comparison defaults. {e}"),
            cx,
        );
        return false;
    }
    cx.set_global(options);
    // The theme global is set from the just-saved preference; `Theme`
    // changes refresh every window, so no extra repaint is needed.
    crate::theme::apply(cx);
    commands::rebuild_keymap(cx);
    menus::rebuild_menus(cx);
    crate::windows::refresh_all_windows(cx);
    log::push(log::LogLevel::Info, "Options updated".to_string(), cx);
    true
}

/// Show a dialog-wide problem in the footer.
///
/// Used for failures that belong to no single field, chiefly a refused
/// write; the per-field messages are dropped because their fields are
/// all valid by then.
fn set_message(
    draft: &Entity<OptionsDraft>,
    message: impl Into<SharedString>,
    cx: &mut App,
) {
    let message = message.into();
    draft.update(cx, |d, cx| {
        d.errors.clear();
        d.message = Some(message);
        cx.notify();
    });
}

/// A validation message in the theme's `danger` hue, rendered directly
/// under the row it describes.
///
/// The id is a stable handle for UI integration tests; `test_support`
/// registers the element there and is a no-op in normal builds.
fn inline_error(
    id: impl Into<SharedString>,
    text: SharedString,
    theme: &Theme,
) -> AnyElement {
    div()
        .id(ElementId::Name(id.into()))
        .text_xs()
        .text_color(theme.danger)
        .child(text)
        .test_support()
        .into_any_element()
}

/// The override values keyed by the [`COLOR_FIELDS`] keys.
fn color_values(colors: &ColorOverrides) -> HashMap<String, String> {
    [
        ("important", &colors.important),
        ("minor", &colors.minor),
        ("orphan", &colors.orphan),
        ("other_side", &colors.other_side),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_string(), value.clone().unwrap_or_default()))
    .collect()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use gpui::{px, test::TestWindowExt as _};

    use super::*;

    /// Minimal root view: the Options dialog is an overlay, so the
    /// window content itself is irrelevant.
    struct BareRoot;

    impl gpui::Render for BareRoot {
        fn render(
            &mut self,
            _window: &mut gpui::Window,
            _cx: &mut gpui::Context<Self>,
        ) -> impl gpui::IntoElement {
            div()
        }
    }

    /// Opens a headless window with the Options dialog already up.
    fn open_test_dialog(
        cx: &mut gpui::TestAppContext,
    ) -> gpui::AnyWindowHandle {
        cx.update(|cx| {
            gpui::init(cx);
            // Key dispatch reads the framework binding snapshot, so it
            // must be captured just like at startup.
            crate::commands::capture_framework_bindings(cx);
            cx.set_global(AppOptions::default());
            cx.set_global(crate::log::LogBuffer::default());
        });
        let window = crate::test_support::open_window(
            cx,
            gpui::WindowOptions::default(),
            |_, cx| cx.new(|_| BareRoot),
        )
        .0;
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            open_options_dialog(window, cx);
        })
        .expect("window is gone");
        cx.run_until_parked();
        window
    }

    /// Regression test for issue #66: a rejected color must be reported
    /// under the row it belongs to, not only in the dialog footer, and
    /// every invalid field must be reported rather than just the first.
    #[gpui::test]
    fn an_invalid_color_is_reported_under_its_own_row(
        cx: &mut gpui::TestAppContext,
    ) {
        let window = open_test_dialog(cx);
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click(("options_page", 1usize), cx);
            window.click("options_color_important", cx);
            window.input("not-a-color", cx);
            // A second invalid field: validation must not stop at the
            // first failure.
            window.click("options_color_minor", cx);
            window.input("#zzz", cx);
            window.click("options_ok", cx);
            assert!(
                window.has_active_dialog(cx),
                "an invalid color must keep the dialog open"
            );
            let input = window.find("options_color_important");
            let error = window.find("options_color_error_important");
            assert!(
                error.visible(),
                "the rejected color must be shown under its own field"
            );
            assert!(
                error.bounds().top() >= input.bounds().bottom(),
                "the message must sit below the field it describes"
            );
            assert!(
                window.find("options_color_error_minor").visible(),
                "every rejected color must be shown, not only the first"
            );
            assert!(
                window.try_find("options_color_error_orphan").is_none(),
                "a field the user left alone must not gain a message"
            );
            // The footer keeps its summary message, so the inline
            // messages are an addition rather than a move.
            let footer = window.find("options_message");
            assert!(
                footer.visible(),
                "the footer must still show its summary message"
            );
        })
        .expect("window is gone");
    }

    /// Regression test for issue #66: an unparseable key sequence must
    /// be reported under its own command row. The user may have clicked
    /// Save from another page, so the offending page must come into view.
    #[gpui::test]
    fn an_invalid_binding_is_reported_under_its_own_row(
        cx: &mut gpui::TestAppContext,
    ) {
        let window = open_test_dialog(cx);
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click(("options_page", 2usize), cx);
            window.click("options_binding_session.save", cx);
            // The keystroke parser treats a stray segment after the key
            // (here `-b`) as a dangling modifier chain; everything else
            // it accepts as literal text, so this is the reliably
            // unparseable shape.
            window.input("a-b", cx);
            assert!(
                window
                    .find("options_binding_session.save")
                    .value()
                    .is_some_and(|value| value.ends_with("a-b")),
                "the binding field must hold the typed sequence"
            );
            window.click("options_ok", cx);
            assert!(
                window.has_active_dialog(cx),
                "an invalid binding must keep the dialog open"
            );
            let input = window.find("options_binding_session.save");
            let error = window.find("options_binding_error_session.save");
            assert!(
                error.visible(),
                "the rejected binding must be shown under its own row"
            );
            assert!(
                error.bounds().top() >= input.bounds().bottom(),
                "the message must sit below the binding field"
            );
        })
        .expect("window is gone");
        // Nothing may reach the options global or the keymap when
        // validation fails; the draft is kept for the user to correct.
        cx.update(|cx| {
            assert_eq!(
                cx.global::<AppOptions>().command_binding("session.save"),
                None,
                "a rejected binding must not be applied"
            );
        });
    }

    /// Regression test for issue #74: the auto-save explanation must sit
    /// directly under the "Auto-save unsaved sessions" switch, not after
    /// the theme and last-tab rows.
    #[gpui::test]
    fn the_auto_save_help_sits_directly_under_its_switch(
        cx: &mut gpui::TestAppContext,
    ) {
        let window = open_test_dialog(cx);
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let restore = window.find("options_restore_workspace");
            let switch = window.find("options_auto_save");
            let help = window.find("options_auto_save_help");
            assert!(
                help.bounds().top() >= switch.bounds().bottom(),
                "the help text must sit below the switch it explains"
            );
            // Compare against the gap between two adjacent switches so
            // the assertion survives rem scaling: the help text may add
            // at most one layout gap (gap_3) plus rounding slack.
            let switch_gap = switch.bounds().top() - restore.bounds().bottom();
            let help_gap = help.bounds().top() - switch.bounds().bottom();
            assert!(
                help_gap <= switch_gap + px(2.),
                "the help text sits {} px below the switch, more than the \
                 one layout gap ({} px) that separates adjacent rows",
                help_gap.as_f32(),
                switch_gap.as_f32(),
            );
        })
        .expect("window is gone");
    }

    #[test]
    fn defaults_restore_and_auto_save() {
        let options = AppOptions::default();
        assert!(options.restore_workspace_on_launch);
        assert!(options.auto_save_sessions);
        // A window must never end up with an empty tab bar over a stale
        // view, so a preference is always in effect; Home is the gentle
        // default.
        assert_eq!(options.last_tab_action, LastTabAction::ShowHome);
        assert!(options.command_visible("session.save"));
        assert_eq!(options.command_binding("session.save"), None);
    }

    #[test]
    fn hidden_command_reports_invisible() {
        let mut options = AppOptions::default();
        options.commands.insert(
            "toolbar.home".to_string(),
            CommandSetting {
                visible: false,
                binding: None,
            },
        );
        assert!(!options.command_visible("toolbar.home"));
        assert!(options.command_visible("toolbar.refresh"));
    }

    #[test]
    fn options_round_trip_through_json() {
        let mut options = AppOptions::default();
        options.colors.important = Some("#ff0000".to_string());
        options.commands.insert(
            "session.save".to_string(),
            CommandSetting {
                visible: true,
                binding: Some("cmd-s".to_string()),
            },
        );
        options.theme = ThemePreference::Dark;
        options.last_tab_action = LastTabAction::CloseWindow;
        let text = serde_json::to_string(&options).unwrap();
        let back: AppOptions = serde_json::from_str(&text).unwrap();
        assert_eq!(back.colors.important.as_deref(), Some("#ff0000"));
        assert_eq!(
            back.command_binding("session.save"),
            Some("cmd-s".to_string().as_str())
        );
        assert_eq!(back.theme, ThemePreference::Dark);
        assert_eq!(back.last_tab_action, LastTabAction::CloseWindow);
    }

    #[test]
    fn partial_json_keeps_missing_fields_at_their_defaults() {
        let back: AppOptions =
            serde_json::from_str(r#"{"colors": {}}"#).unwrap();
        assert!(back.restore_workspace_on_launch);
        assert!(back.auto_save_sessions);
        assert_eq!(back.theme, ThemePreference::System);
        assert_eq!(back.last_tab_action, LastTabAction::ShowHome);
    }

    /// The config directory created for the options file must be owner-only.
    #[cfg(unix)]
    #[test]
    fn save_options_creates_private_config_dir() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().display().to_string();
        // The options file lives in the platform config directory, so the
        // test redirects every environment variable that could name it.
        temp_env::with_vars(
            [
                ("HOME", Some(base.as_str())),
                ("XDG_CONFIG_HOME", Some(base.as_str())),
                ("APPDATA", Some(base.as_str())),
            ],
            || {
                let path = options_path().unwrap();
                let config_dir = path.parent().unwrap().to_path_buf();
                assert!(
                    !config_dir.exists(),
                    "the config directory must be created by the save"
                );

                save_options(&AppOptions::default()).unwrap();

                // The directory holds the workspace and the options, which
                // name local paths, so it must be owner-only, regardless of
                // the process umask.
                let mode = fs_err::metadata(&config_dir)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(mode, 0o700);
            },
        );
    }
}
