// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Session rules dialog for a folder compare session.

use cocomo_lib::CopyOptions;
use gpui::{
    App, Context, Entity, Render, Window,
    component::{
        ActiveTheme, Sizable as _, WindowExt as _,
        button::{Button, ButtonVariants as _},
        checkbox::Checkbox,
        h_flex,
        input::{Input, InputState},
        v_flex,
    },
    div,
    prelude::*,
    rems,
};

use crate::{color::ColorFields, state::AppState};

// ---------------------------------------------------------------------------
// Session rules dialog
// ---------------------------------------------------------------------------

/// Body of the folder session's rules dialog. A `Render` entity so the
/// checkboxes repaint as they are toggled.
struct FolderRulesBody {
    state: Entity<AppState>,
    compare_files: bool,
    compare_structure: bool,
    ignore_whitespace: bool,
    skip_blank_lines: bool,
    skip_comments: bool,
    /// Drafted copy checkbox states, seeded with the resolved values.
    copy_preserve_links: bool,
    copy_preserve_mode: bool,
    copy_preserve_timestamps: bool,
    /// The resolved copy options when the dialog opened: a copy checkbox
    /// whose draft differs from them on Apply records an explicit
    /// per-session override; an untouched one keeps inheriting.
    copy_resolved: CopyOptions,
    /// Drafted "follow symbolic links" comparison option, seeded with
    /// the resolved value. Only written into
    /// `SessionSettings::follow_links` on Apply once it differs from
    /// that, so an untouched dialog keeps inheriting the global
    /// default.
    follow_links: bool,
    follow_links_resolved: bool,
    name_filter: Entity<InputState>,
    colors: ColorFields,
    /// A validation problem to show above the Apply button, if any.
    error: Option<String>,
}

impl FolderRulesBody {
    fn new(
        state: Entity<AppState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let settings = state.read(cx).settings().clone();
        // The checkboxes show the effective copy options (session
        // override, else the global defaults from the shared
        // `config.toml`), so the user sees what a transfer will do.
        let copy_resolved = state.read(cx).resolved_copy_options();
        let follow_links_resolved = state.read(cx).resolved_follow_links();
        Self {
            compare_files: settings.compare_files,
            compare_structure: settings.compare_structure,
            ignore_whitespace: settings.ignore_whitespace,
            skip_blank_lines: settings.skip_blank_lines,
            skip_comments: settings.skip_comments,
            copy_preserve_links: copy_resolved.preserve_links,
            copy_preserve_mode: copy_resolved.preserve_mode,
            copy_preserve_timestamps: copy_resolved.preserve_timestamps,
            copy_resolved,
            follow_links: follow_links_resolved,
            follow_links_resolved,
            name_filter: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("Name filters (comma-separated globs)")
                    .default_value(settings.name_filter.join(", "))
            }),
            colors: ColorFields::new(&settings.color_overrides, window, cx),
            error: None,
            state,
        }
    }

    /// Push the drafted rules into the session and re-compare.
    fn apply(&mut self, cx: &mut Context<Self>) {
        let colors = match self.colors.collect(cx) {
            Ok(colors) => colors,
            Err(e) => {
                self.error = Some(e);
                cx.notify();
                return;
            }
        };
        let mut settings = self.state.read(cx).settings().clone();
        settings.compare_files = self.compare_files;
        settings.compare_structure = self.compare_structure;
        settings.ignore_whitespace = self.ignore_whitespace;
        settings.skip_blank_lines = self.skip_blank_lines;
        settings.skip_comments = self.skip_comments;
        // A moved copy checkbox records an explicit override; an
        // untouched one keeps whatever the session stored (typically
        // `None`, i.e. follow the global defaults).
        if self.copy_preserve_links != self.copy_resolved.preserve_links {
            settings.copy_preserve_links = Some(self.copy_preserve_links);
        }
        if self.copy_preserve_mode != self.copy_resolved.preserve_mode {
            settings.copy_preserve_mode = Some(self.copy_preserve_mode);
        }
        if self.copy_preserve_timestamps
            != self.copy_resolved.preserve_timestamps
        {
            settings.copy_preserve_timestamps =
                Some(self.copy_preserve_timestamps);
        }
        // Likewise, a moved "follow links" checkbox records an
        // explicit override; an untouched one keeps inheriting the
        // global default.
        if self.follow_links != self.follow_links_resolved {
            settings.follow_links = Some(self.follow_links);
        }
        settings.color_overrides = colors;
        settings.name_filter = self
            .name_filter
            .read(cx)
            .value()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        self.error = None;
        self.state
            .update(cx, |state, cx| state.update_settings(settings, cx));
    }
}

impl Render for FolderRulesBody {
    fn render(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let row = |label: &'static str,
                   checked: bool,
                   handler: fn(&mut Self, bool)| {
            Checkbox::new(label)
                .label(label)
                .checked(checked)
                .on_change(cx.listener(move |this, checked, _, cx| {
                    handler(this, *checked);
                    cx.notify();
                }))
        };
        let theme = cx.theme();
        v_flex()
            .w_full()
            .gap_2()
            .child(row(
                "Compare file contents",
                self.compare_files,
                |this, v| this.compare_files = v,
            ))
            .child(row(
                "Compare directory structure",
                self.compare_structure,
                |this, v| this.compare_structure = v,
            ))
            .child(row(
                "Follow symbolic links",
                self.follow_links,
                |this, v| this.follow_links = v,
            ))
            .child(row(
                "Ignore whitespace",
                self.ignore_whitespace,
                |this, v| this.ignore_whitespace = v,
            ))
            .child(row(
                "Skip blank lines",
                self.skip_blank_lines,
                |this, v| this.skip_blank_lines = v,
            ))
            .child(row("Skip comment lines", self.skip_comments, |this, v| {
                this.skip_comments = v
            }))
            .child(Input::new(&self.name_filter).small())
            .child(div().w_full().h_px().bg(theme.border))
            .child(
                div()
                    .text_xs()
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(theme.muted_foreground)
                    .child("Copy"),
            )
            .child(row(
                "Preserve symbolic and hard links",
                self.copy_preserve_links,
                |this, v| this.copy_preserve_links = v,
            ))
            .child(row(
                "Preserve permissions and attributes",
                self.copy_preserve_mode,
                |this, v| this.copy_preserve_mode = v,
            ))
            .child(row(
                "Preserve timestamps",
                self.copy_preserve_timestamps,
                |this, v| this.copy_preserve_timestamps = v,
            ))
            .child(div().w_full().h_px().bg(theme.border))
            .child(
                div()
                    .text_xs()
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(theme.muted_foreground)
                    .child("Colors"),
            )
            .child(self.colors.render())
            .when_some(self.error.clone(), |this, err| {
                this.child(div().text_sm().text_color(theme.danger).child(err))
            })
            .child(
                h_flex().justify_end().child(
                    Button::new("folder_rules_apply")
                        .label("Apply")
                        .primary()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.apply(cx);
                        })),
                ),
            )
    }
}

/// Open the rules dialog for a folder compare session.
pub(crate) fn open_folder_rules_dialog(
    state: Entity<AppState>,
    window: &mut Window,
    cx: &mut App,
) {
    let body = cx.new(|cx| FolderRulesBody::new(state, window, cx));
    window.open_dialog(cx, move |dialog, window, _| {
        // `Dialog::w` takes `Pixels`, so resolve the rem width against
        // the current rem size; the builder re-runs on every layer
        // rebuild, so the dialog follows zoom changes.
        dialog
            .title("Session rules")
            .w(rems(28.75).to_pixels(window.rem_size()))
            .child(body.clone())
    });
}

#[cfg(test)]
mod tests {
    use cocomo_lib::Endpoint;
    use gpui::TestAppContext;

    use super::*;
    use crate::{
        session_manager::{GuiSessionManager, SavedSessionStore},
        ui::FolderCompareView,
    };

    /// UI integration test: the folder rules dialog round-trips the copy
    /// options. The checkboxes open at the resolved values, a moved
    /// checkbox stores an explicit per-session override on Apply, and an
    /// untouched one keeps inheriting the global defaults.
    #[gpui::test]
    fn rules_dialog_round_trips_the_copy_overrides(cx: &mut TestAppContext) {
        use gpui::{Bounds, WindowBounds, WindowOptions};

        // Apply re-runs the comparison over the tokio bridge, whose
        // completion wake lands on a tokio worker thread.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        {
            let _guard = rt.enter();
            crate::runtime::set_handle();
        }
        cx.update(|cx| {
            gpui::init(cx);
            cx.set_global(crate::options::AppOptions::default());
            cx.set_global(crate::log::LogBuffer::default());
        });
        cx.executor().allow_parking();

        // The re-run comparison touches the pair, so both sides exist.
        let base = std::env::temp_dir().join("cocomo-ui-rules-copy");
        let left = base.join("left");
        let right = base.join("right");
        std::fs::create_dir_all(&left).unwrap();
        std::fs::create_dir_all(&right).unwrap();
        let state = cx.new(|cx| {
            AppState::new(
                Endpoint::local(left),
                Endpoint::local(right),
                "rules-copy".into(),
                cx,
            )
        });
        let store = cx.new(|_| SavedSessionStore::new(std::env::temp_dir()));
        let manager = cx.new(|_| GuiSessionManager::new(store));
        let (window, _view) = cx.update(|cx| {
            gpui::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(
                        Bounds::maximized(None, cx),
                    )),
                    ..Default::default()
                },
                cx,
                |_, cx| {
                    cx.new(|cx| {
                        FolderCompareView::new(
                            state.clone(),
                            manager.clone(),
                            cx,
                        )
                    })
                },
            )
            .expect("failed to open the test window")
        });

        let body = cx
            .update_window(window, |_, window, cx| {
                cx.new(|cx| FolderRulesBody::new(state.clone(), window, cx))
            })
            .expect("failed to build the rules body");

        // The dialog seeds its checkboxes with the same resolved values
        // the transfers use (session override, else the global defaults).
        let global = cocomo_lib::copy_defaults().unwrap_or_default();
        body.update(cx, |body, _| {
            assert_eq!(body.copy_preserve_links, global.preserve_links);
            assert_eq!(body.copy_preserve_mode, global.preserve_mode);
            assert_eq!(
                body.copy_preserve_timestamps,
                global.preserve_timestamps
            );
            // Move exactly one checkbox.
            body.copy_preserve_mode = !global.preserve_mode;
        });
        body.update(cx, |body, cx| body.apply(cx));
        cx.run_until_parked();

        cx.update(|cx| {
            let settings = state.read(cx).settings();
            assert_eq!(
                settings.copy_preserve_mode,
                Some(!global.preserve_mode),
                "the moved checkbox must store an explicit override"
            );
            assert_eq!(
                settings.copy_preserve_links, None,
                "an untouched checkbox must keep inheriting"
            );
            assert_eq!(settings.copy_preserve_timestamps, None);
            // The session config carries the override through a save.
            let config = state.read(cx).to_config("rules-copy".into());
            assert_eq!(
                config.settings.copy_preserve_mode,
                Some(!global.preserve_mode)
            );
        });

        // A freshly opened dialog shows the override as the effective
        // value, so the session visibly stopped following the global
        // default.
        let reopened = cx
            .update_window(window, |_, window, cx| {
                cx.new(|cx| FolderRulesBody::new(state.clone(), window, cx))
            })
            .expect("failed to rebuild the rules body");
        reopened.update(cx, |body, _| {
            assert_eq!(body.copy_preserve_mode, !global.preserve_mode);
        });
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The rules dialog shows the effective "follow symbolic links"
    /// value, stores an explicit override only once the checkbox moved,
    /// and shows the stored override when reopened.
    #[gpui::test]
    fn rules_dialog_round_trips_the_follow_links_override(
        cx: &mut TestAppContext,
    ) {
        use gpui::{Bounds, WindowBounds, WindowOptions};

        // Apply re-runs the comparison over the tokio bridge, whose
        // completion wake lands on a tokio worker thread.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        {
            let _guard = rt.enter();
            crate::runtime::set_handle();
        }
        cx.update(|cx| {
            gpui::init(cx);
            cx.set_global(crate::options::AppOptions::default());
            cx.set_global(crate::log::LogBuffer::default());
        });
        cx.executor().allow_parking();

        // The re-run comparison touches the pair, so both sides exist.
        let base = std::env::temp_dir().join("cocomo-ui-rules-follow");
        let left = base.join("left");
        let right = base.join("right");
        std::fs::create_dir_all(&left).unwrap();
        std::fs::create_dir_all(&right).unwrap();
        let state = cx.new(|cx| {
            AppState::new(
                Endpoint::local(left),
                Endpoint::local(right),
                "rules-follow".into(),
                cx,
            )
        });
        let store = cx.new(|_| SavedSessionStore::new(std::env::temp_dir()));
        let manager = cx.new(|_| GuiSessionManager::new(store));
        let (window, _view) = cx.update(|cx| {
            gpui::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(
                        Bounds::maximized(None, cx),
                    )),
                    ..Default::default()
                },
                cx,
                |_, cx| {
                    cx.new(|cx| {
                        FolderCompareView::new(
                            state.clone(),
                            manager.clone(),
                            cx,
                        )
                    })
                },
            )
            .expect("failed to open the test window")
        });

        let body = cx
            .update_window(window, |_, window, cx| {
                cx.new(|cx| FolderRulesBody::new(state.clone(), window, cx))
            })
            .expect("failed to build the rules body");

        // The checkbox seeds with the global comparison default.
        let global = cocomo_lib::compare_defaults().unwrap_or_default();
        body.update(cx, |body, _| {
            assert_eq!(
                body.follow_links, global,
                "the checkbox must seed with the global default"
            );
            body.follow_links = !global;
        });
        body.update(cx, |body, cx| body.apply(cx));
        cx.run_until_parked();

        cx.update(|cx| {
            let settings = state.read(cx).settings();
            assert_eq!(
                settings.follow_links,
                Some(!global),
                "the moved checkbox must store an explicit override"
            );
            // The session config carries the override through a save.
            let config = state.read(cx).to_config("rules-follow".into());
            assert_eq!(config.settings.follow_links, Some(!global));
        });

        // A freshly opened dialog shows the override as the effective
        // value, so the session visibly stopped following the global
        // default.
        let reopened = cx
            .update_window(window, |_, window, cx| {
                cx.new(|cx| FolderRulesBody::new(state.clone(), window, cx))
            })
            .expect("failed to rebuild the rules body");
        reopened.update(cx, |body, _| {
            assert_eq!(body.follow_links, !global);
        });
        let _ = std::fs::remove_dir_all(&base);
    }
}
