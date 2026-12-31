// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Filter editor dialog for a folder compare session.

use gpui::{
    App, Context, Entity, Render, Window,
    assets::IconName,
    component::{
        ActiveTheme, Sizable as _, WindowExt as _,
        button::{Button, ButtonVariants as _},
        h_flex,
        input::{Input, InputState},
        v_flex,
    },
    div,
    prelude::*,
    rems,
};

use crate::state::AppState;

// ---------------------------------------------------------------------------
// Filter editor dialog
// ---------------------------------------------------------------------------

/// Body of the full filter editor dialog. A `Render` entity so the rule
/// list repaints as rules are added or removed.
///
/// Each rule is one glob token; a `!` prefix marks an exclude rule. The
/// draft is pushed into the session settings on Apply, where it joins
/// the quick toolbar pattern for the displayed rows.
struct FilterEditorBody {
    state: Entity<AppState>,
    /// Draft rules, in list order.
    rules: Vec<String>,
    /// Pattern input for the next rule.
    pattern_input: Entity<InputState>,
}

impl FilterEditorBody {
    fn new(
        state: Entity<AppState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let rules = state.read(cx).filter_rules().to_vec();
        Self {
            state,
            rules,
            pattern_input: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("Glob pattern, e.g. *.rs or vendor/*")
            }),
        }
    }

    /// Add the input's value as an include or exclude rule and clear
    /// the input. Duplicate tokens are ignored.
    fn add_rule(
        &mut self,
        exclude: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let value = self.pattern_input.read(cx).value().trim().to_string();
        if value.is_empty() {
            return;
        }
        let token = if value.starts_with('!') || !exclude {
            value
        } else {
            format!("!{value}")
        };
        if !self.rules.contains(&token) {
            self.rules.push(token);
        }
        self.pattern_input.update(cx, |input, cx| {
            input.set_value("", window, cx);
        });
        cx.notify();
    }

    /// Drop the rule at `index` from the draft.
    fn remove_rule(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.rules.len() {
            self.rules.remove(index);
            cx.notify();
        }
    }

    /// Push the drafted rules into the session and re-apply the filter.
    fn apply(&self, cx: &mut App) {
        let rules = self.rules.clone();
        self.state
            .update(cx, |state, cx| state.set_filter_rules(rules, cx));
    }
}

impl Render for FilterEditorBody {
    fn render(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let rules_row = |(ix, rule): (usize, String)| {
            let (kind, pattern) = match rule.strip_prefix('!') {
                Some(pattern) => ("exclude", pattern.to_string()),
                None => ("include", rule.clone()),
            };
            h_flex()
                .w_full()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .w(rems(3.5))
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(kind),
                )
                .child(
                    div()
                        .flex_1()
                        .text_sm()
                        .text_color(theme.foreground)
                        .child(pattern),
                )
                .child(
                    Button::new(("filter_rule_remove", ix))
                        .icon(IconName::X)
                        .ghost()
                        .xsmall()
                        .tooltip("Remove rule")
                        .accessibility_label(format!("Remove rule {rule}"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.remove_rule(ix, cx);
                        })),
                )
        };
        let list = if self.rules.is_empty() {
            div()
                .w_full()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(
                    "No rules yet. Add include patterns to narrow the rows \
                     and exclude patterns (or the ! prefix) to hide them.",
                )
        } else {
            v_flex().w_full().gap_1().children(
                self.rules.clone().into_iter().enumerate().map(rules_row),
            )
        };
        v_flex()
            .w_full()
            .gap_3()
            .child(list)
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_2()
                    .child(
                        Input::new(&self.pattern_input)
                            .small()
                            .flex_1()
                            .text_color(theme.foreground),
                    )
                    .child(
                        Button::new("filter_rule_add_include")
                            .label("Add include")
                            .small()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.add_rule(false, window, cx);
                            })),
                    )
                    .child(
                        Button::new("filter_rule_add_exclude")
                            .label("Add exclude")
                            .small()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.add_rule(true, window, cx);
                            })),
                    ),
            )
            .child(
                h_flex().justify_end().child(
                    Button::new("filter_editor_apply")
                        .label("Apply")
                        .primary()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.apply(cx);
                        })),
                ),
            )
    }
}

/// Open the full filter editor for a folder compare session.
pub(crate) fn open_filter_editor_dialog(
    state: Entity<AppState>,
    window: &mut Window,
    cx: &mut App,
) {
    let body = cx.new(|cx| FilterEditorBody::new(state, window, cx));
    window.open_dialog(cx, move |dialog, window, _| {
        // `Dialog::w` takes `Pixels`, so resolve the rem width against
        // the current rem size; the builder re-runs on every layer
        // rebuild, so the dialog follows zoom changes.
        dialog
            .title("Filter rules")
            .w(rems(30.).to_pixels(window.rem_size()))
            .child(body.clone())
    });
}
