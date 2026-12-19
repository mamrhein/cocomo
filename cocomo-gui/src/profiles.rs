// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Profile management: the Options ▸ Profiles dialog.
//!
//! Profiles are the durable credential store for remote endpoints: the
//! resolver chain (see [`cocomo_lib::resolver`]) consults the profile
//! store before the environment, the keychain, and the interactive
//! credential dialog ([`crate::credentials`]). This page is a CRUD
//! editor over [`ProfileStore`]: each profile carries a provider type,
//! per-type settings, and an optional password secret. Secrets are
//! stored encrypted by the library (master-key derived); on macOS the
//! keychain remains a second read path at resolution time.

use std::{collections::HashMap, path::PathBuf};

use cocomo_lib::{
    Profile, ProfileError, ProfileStore, ProviderType, SecretState,
    default_master_key, default_store_path,
};
use gpui::{
    App, ClickEvent, Context, ElementId, Entity, IntoElement, Render,
    SharedString, TestSupportExt as _, Window,
    component::{
        ActiveTheme, Sizable as _, WindowExt as _,
        button::{Button, ButtonVariant, ButtonVariants as _},
        h_flex,
        input::{Input, InputState},
        label::Label,
        radio::Radio,
        switch::Switch,
        v_flex,
    },
    div,
    prelude::*,
    rems,
};

use crate::log::{self, LogLevel};

/// The provider kinds a profile can configure, in display order. Local
/// endpoints need no profile, so they are not offered.
const KINDS: [ProviderType; 5] = [
    ProviderType::Ftp,
    ProviderType::Sftp,
    ProviderType::S3,
    ProviderType::WebDav,
    ProviderType::Zip,
];

/// The kind of control a settings field is rendered with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FieldKind {
    /// A free-text value.
    Text,
    /// An independent true/false choice. The `default` is the value the
    /// resolver chain uses when the profile carries no such setting, so
    /// that the switch shows what saving would resolve to.
    Bool { default: bool },
}

/// One settings field of a provider kind.
struct FieldSpec {
    /// The profile settings key the field writes.
    key: &'static str,
    /// The form label.
    label: &'static str,
    /// How the field is rendered and stored.
    kind: FieldKind,
}

/// The settings fields of each offered provider kind, in display order.
fn fields_for(kind: ProviderType) -> &'static [FieldSpec] {
    match kind {
        ProviderType::Ftp => &[
            FieldSpec {
                key: "host",
                label: "Host",
                kind: FieldKind::Text,
            },
            FieldSpec {
                key: "port",
                label: "Port",
                kind: FieldKind::Text,
            },
            FieldSpec {
                key: "username",
                label: "Username",
                kind: FieldKind::Text,
            },
            FieldSpec {
                key: "tls",
                label: "TLS",
                // `Provider::ftp_transport_policy` resolves an absent `tls`
                // to false for FTP, which the same policy then refuses as a
                // plaintext endpoint unless the profile opts in with
                // `allow_insecure = true`.
                kind: FieldKind::Bool { default: false },
            },
            FieldSpec {
                key: "root_path",
                label: "Root path",
                kind: FieldKind::Text,
            },
        ],
        ProviderType::Sftp => &[
            FieldSpec {
                key: "host",
                label: "Host",
                kind: FieldKind::Text,
            },
            FieldSpec {
                key: "port",
                label: "Port",
                kind: FieldKind::Text,
            },
            FieldSpec {
                key: "username",
                label: "Username",
                kind: FieldKind::Text,
            },
            FieldSpec {
                key: "key_file",
                label: "Private key file",
                kind: FieldKind::Text,
            },
            FieldSpec {
                key: "root_path",
                label: "Root path",
                kind: FieldKind::Text,
            },
        ],
        ProviderType::S3 => &[
            FieldSpec {
                key: "region",
                label: "Region",
                kind: FieldKind::Text,
            },
            FieldSpec {
                key: "bucket",
                label: "Bucket",
                kind: FieldKind::Text,
            },
            FieldSpec {
                key: "prefix",
                label: "Prefix",
                kind: FieldKind::Text,
            },
        ],
        ProviderType::WebDav => &[
            FieldSpec {
                key: "base_url",
                label: "Base URL",
                kind: FieldKind::Text,
            },
            FieldSpec {
                key: "username",
                label: "Username",
                kind: FieldKind::Text,
            },
            FieldSpec {
                key: "tls",
                label: "TLS",
                // `from_profile` resolves an absent `tls` to true for WebDAV.
                kind: FieldKind::Bool { default: true },
            },
            FieldSpec {
                key: "root_path",
                label: "Root path",
                kind: FieldKind::Text,
            },
        ],
        ProviderType::Zip => &[FieldSpec {
            key: "archive",
            label: "Archive file",
            kind: FieldKind::Text,
        }],
        ProviderType::Local => &[],
    }
}

/// Whether the kind authenticates with a password secret.
fn has_secret(kind: ProviderType) -> bool {
    matches!(
        kind,
        ProviderType::Ftp | ProviderType::Sftp | ProviderType::WebDav
    )
}

/// A short one-line summary of a profile for the list rows.
///
/// Generic over the secrets state: the summary reads settings only, so it
/// works both for the stored profiles the list shows and for the decrypted
/// profile the editor is filled from.
fn profile_summary<S: SecretState>(profile: &Profile<S>) -> String {
    let endpoint = ["host", "base_url", "bucket", "archive"]
        .iter()
        .find_map(|key| profile.setting(key))
        .unwrap_or("");
    if endpoint.is_empty() {
        profile.provider_type.to_string()
    } else {
        format!("{} · {}", profile.provider_type, endpoint)
    }
}

/// The dialog body: the profile list plus the editor for the selected
/// profile.
struct ProfilesBody {
    /// The profile store file this body reads and writes. Injectable so
    /// tests can point the body at a temporary store.
    store_path: PathBuf,
    /// The store snapshot shown in the list (never carries decrypted
    /// secrets).
    profiles: Vec<Profile>,
    /// The id of the profile being edited, `None` while creating.
    selected: Option<String>,
    /// Whether the editor holds a not-yet-stored new profile.
    creating: bool,
    provider_type: ProviderType,
    id_input: Entity<InputState>,
    /// Settings inputs keyed by settings key, created per provider kind
    /// on first use.
    field_inputs: HashMap<&'static str, Entity<InputState>>,
    /// Boolean settings keyed by settings key. The switches are stateless,
    /// so this map owns their values.
    bool_values: HashMap<&'static str, bool>,
    secret_input: Entity<InputState>,
    error: Option<String>,
}

impl ProfilesBody {
    fn new(
        store_path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self {
            store_path,
            profiles: Vec::new(),
            selected: None,
            creating: false,
            provider_type: ProviderType::Ftp,
            id_input: cx
                .new(|cx| InputState::new(window, cx).placeholder("Name")),
            field_inputs: HashMap::new(),
            bool_values: HashMap::new(),
            secret_input: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("Password")
                    .masked(true)
            }),
            error: None,
        };
        this.reload(cx);
        this
    }

    /// Open the store at this body's configured path. The master key is
    /// resolved per call, so an environment override takes effect
    /// without reopening the dialog.
    fn open_store(&self) -> Result<ProfileStore, ProfileError> {
        Ok(ProfileStore::new(
            self.store_path.clone(),
            default_master_key()?,
        ))
    }

    /// Re-read the profile list from the store.
    fn reload(&mut self, cx: &mut Context<Self>) {
        match self.open_store().and_then(|s| s.list()) {
            Ok(profiles) => self.profiles = profiles,
            Err(e) => {
                self.error = Some(format!("Couldn't read the profiles. {e}"));
            }
        }
        cx.notify();
    }

    /// The input for one settings key, created on first use.
    fn field_input(
        &mut self,
        key: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        self.field_inputs.get(key).cloned().unwrap_or_else(|| {
            let input = cx.new(|cx| InputState::new(window, cx));
            self.field_inputs.insert(key, input.clone());
            input
        })
    }

    /// Clear the editor into "new profile" mode.
    fn new_profile(
        &mut self,
        _: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.reset_form(window, cx);
    }

    /// Clear the editor into "new profile" mode.
    fn reset_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.selected = None;
        self.creating = true;
        self.provider_type = ProviderType::Ftp;
        self.error = None;
        self.id_input.update(cx, |input, cx| {
            input.set_value(String::new(), window, cx);
        });
        self.secret_input.update(cx, |input, cx| {
            input.set_value(String::new(), window, cx);
        });
        for input in self.field_inputs.values() {
            input.update(cx, |input, cx| {
                input.set_value(String::new(), window, cx);
            });
        }
        self.bool_values.clear();
        cx.notify();
    }

    /// Load a stored profile (with decrypted secrets) into the editor.
    fn select(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let store = match self.open_store() {
            Ok(store) => store,
            Err(e) => {
                self.error = Some(format!("Couldn't open the store. {e}"));
                cx.notify();
                return;
            }
        };
        let profile = match store.get_decrypted(id) {
            Ok(Some(profile)) => profile,
            Ok(None) => {
                self.error = Some(format!("Profile \"{id}\" is gone."));
                self.reload(cx);
                return;
            }
            Err(e) => {
                self.error = Some(format!("Couldn't read \"{id}\". {e}"));
                cx.notify();
                return;
            }
        };
        self.selected = Some(id.to_string());
        self.creating = false;
        self.provider_type = profile.provider_type;
        self.error = None;
        self.id_input.update(cx, |input, cx| {
            input.set_value(id.to_string(), window, cx);
        });
        self.secret_input.update(cx, |input, cx| {
            input.set_value(
                profile.secrets.get("password").unwrap_or_default(),
                window,
                cx,
            );
        });
        for spec in fields_for(profile.provider_type) {
            match spec.kind {
                FieldKind::Text => {
                    let value = profile.setting(spec.key).unwrap_or_default();
                    let input = self.field_input(spec.key, window, cx);
                    input.update(cx, |input, cx| {
                        input.set_value(value.to_string(), window, cx);
                    });
                }
                FieldKind::Bool { default } => {
                    let value = profile
                        .setting(spec.key)
                        .map_or(default, |value| value == "true");
                    self.bool_values.insert(spec.key, value);
                }
            }
        }
        cx.notify();
    }

    /// Validate the editor and store the profile (add or update).
    fn save(
        &mut self,
        _: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = self.id_input.read(cx).value().trim().to_string();
        if id.is_empty() {
            self.error = Some("Enter a name for the profile.".into());
            cx.notify();
            return;
        }
        let mut profile = Profile::new(id.clone(), self.provider_type);
        for spec in fields_for(self.provider_type) {
            match spec.kind {
                FieldKind::Text => {
                    let Some(input) = self.field_inputs.get(spec.key) else {
                        continue;
                    };
                    let value = input.read(cx).value().trim().to_string();
                    if !value.is_empty() {
                        profile.set_setting(spec.key.to_string(), value);
                    }
                }
                // A switch always has a value, so the setting is always
                // written, matching exactly what the form displayed.
                FieldKind::Bool { default } => {
                    let value = self
                        .bool_values
                        .get(spec.key)
                        .copied()
                        .unwrap_or(default);
                    profile
                        .set_setting(spec.key.to_string(), value.to_string());
                }
            }
        }
        if has_secret(self.provider_type) {
            let secret = self.secret_input.read(cx).value().to_string();
            if !secret.is_empty() {
                profile.secrets.set("password".into(), secret);
            }
        }
        let result = self.open_store().and_then(|store| {
            if self.creating {
                store.add(profile).map(|_| ())
            } else {
                store.update(profile).map(|_| ())
            }
        });
        if let Err(e) = result {
            self.error = Some(match e {
                ProfileError::AlreadyExists(profile) => {
                    format!("A profile named \"{profile}\" exists.")
                }
                other => format!("Couldn't save the profile. {other}"),
            });
            cx.notify();
            return;
        }
        self.error = None;
        self.creating = false;
        self.selected = Some(id);
        self.reload(cx);
    }

    /// Ask for confirmation before deleting the selected profile.
    /// Removal is destructive and irreversible, so it goes through a
    /// danger alert that names the profile (mirrors `home.rs`
    /// `open_delete_confirm`).
    fn request_delete(
        &mut self,
        _: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = self.selected.clone() else {
            return;
        };
        let this = cx.entity().clone();
        window.open_alert_dialog(cx, move |alert, _, _| {
            // Clone per builder call: the builder is an `Fn` closure that
            // may run on every layer rebuild.
            let this = this.clone();
            let delete_id = id.clone();
            alert
                .confirm()
                .title(format!("Delete \"{id}\"?"))
                .description(
                    "The profile is removed from the store. This cannot be \
                     undone.",
                )
                .ok_text("Delete")
                .ok_variant(ButtonVariant::Danger)
                .on_ok(move |_, window, cx| {
                    this.update(cx, |this, cx| {
                        this.confirm_delete(&delete_id, window, cx);
                    });
                    true
                })
        });
    }

    /// Remove a confirmed profile from the store.
    fn confirm_delete(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.open_store().and_then(|store| store.remove(id)) {
            Ok(_) => {
                log::push(
                    LogLevel::Info,
                    format!("Profile \"{id}\" deleted."),
                    cx,
                );
                self.reset_form(window, cx);
            }
            Err(e) => {
                self.error = Some(format!("Couldn't delete \"{id}\". {e}"));
                cx.notify();
            }
        }
        self.reload(cx);
    }

    /// Switch the provider kind, clearing field values that belong to
    /// no field of the new kind.
    fn set_kind(
        &mut self,
        kind: ProviderType,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.provider_type == kind {
            return;
        }
        self.provider_type = kind;
        for input in self.field_inputs.values() {
            input.update(cx, |input, cx| {
                input.set_value(String::new(), window, cx);
            });
        }
        self.bool_values.clear();
        cx.notify();
    }
}

impl Render for ProfilesBody {
    fn render(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let danger = theme.danger;
        // Copy the tokens up front; the field-input closure below needs
        // `cx` mutably while the theme borrow would still be alive.
        let (muted_bg, accent, stripe, border) =
            (theme.muted, theme.accent, theme.table_even, theme.border);

        // The list rows.
        let list = if self.profiles.is_empty() {
            div()
                .text_sm()
                .text_color(muted)
                .child("No profiles yet. Create one below.")
                .into_any_element()
        } else {
            v_flex()
                .gap_1()
                .children(self.profiles.clone().into_iter().enumerate().map(
                    |(ix, profile)| {
                        let name: SharedString = profile.id.clone().into();
                        let selected = !self.creating
                            && self.selected.as_deref()
                                == Some(profile.id.as_str());
                        let row_id = profile.id.clone();
                        div()
                            .id(ElementId::Name(
                                format!("profile-{name}").into(),
                            ))
                            // Test target for the delete-confirmation
                            // regression test (issue #63); a no-op
                            // outside test-support builds.
                            .test_support()
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .cursor_pointer()
                            .hover(|style| style.bg(muted_bg))
                            .when(selected, |row| row.bg(accent))
                            .when(ix % 2 == 1 && !selected, |row| {
                                row.bg(stripe)
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .child(Label::new(name).text_sm()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .flex_shrink_0()
                                    .text_color(muted)
                                    .child(profile_summary(&profile)),
                            )
                            .on_click(cx.listener(
                                move |this, _, window: &mut Window, cx| {
                                    this.select(&row_id, window, cx);
                                },
                            ))
                    },
                ))
                .into_any_element()
        };

        // The editor: name + kind + per-kind fields + secret.
        let kind_radios =
            div().flex().flex_wrap().items_center().gap_4().children(
                KINDS.iter().copied().map(|kind| {
                    Radio::new(format!("profile-kind-{kind}"))
                        .label(kind.to_string())
                        .checked(self.provider_type == kind)
                        .on_change(cx.listener(
                            move |this, checked, window, cx| {
                                if *checked {
                                    this.set_kind(kind, window, cx);
                                }
                            },
                        ))
                }),
            );

        let field_rows = v_flex().gap_2().children(
            fields_for(self.provider_type).iter().map(|spec| {
                h_flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .w_40()
                            .flex_shrink_0()
                            .child(Label::new(spec.label).text_sm()),
                    )
                    .child(match spec.kind {
                        FieldKind::Text => {
                            let input = self.field_input(spec.key, window, cx);
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(Input::new(&input).small())
                        }
                        // The switch is stateless: `ProfilesBody` owns the
                        // value, the same pattern as the options dialog.
                        FieldKind::Bool { default } => {
                            let checked = self
                                .bool_values
                                .get(spec.key)
                                .copied()
                                .unwrap_or(default);
                            div().flex_1().min_w_0().child(
                                Switch::new(format!(
                                    "profile-field-{}",
                                    spec.key
                                ))
                                .small()
                                .checked(checked)
                                // The switch is drawn without a
                                // visible label, so it needs an
                                // accessible name of its own.
                                .accessibility_label(spec.label)
                                .on_change(
                                    cx.listener(
                                        move |this, checked, _, cx| {
                                            this.bool_values
                                                .insert(spec.key, *checked);
                                            cx.notify();
                                        },
                                    ),
                                ),
                            )
                        }
                    })
            }),
        );

        let secret_row = has_secret(self.provider_type).then(|| {
            h_flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .w_40()
                        .flex_shrink_0()
                        .child(Label::new("Password").text_sm()),
                )
                .child(div().flex_1().min_w_0().child(
                    Input::new(&self.secret_input).small().mask_toggle(),
                ))
        });

        let buttons = h_flex()
            .gap_2()
            .child(
                Button::new("profile-new")
                    .label("New profile")
                    .on_click(cx.listener(Self::new_profile)),
            )
            .child(
                Button::new("profile-save")
                    .label("Save profile")
                    .primary()
                    .on_click(cx.listener(Self::save)),
            )
            .when_some(self.selected.clone(), |this, id| {
                this.child(
                    Button::new("profile-delete")
                        .label(format!("Delete \"{id}\""))
                        .danger()
                        .on_click(cx.listener(Self::request_delete)),
                )
            });

        v_flex()
            .w_full()
            .gap_3()
            .child(
                div()
                    .id("profiles-list")
                    // Test target for the rem-scaling regression test
                    // (issue #75); a no-op outside test-support builds.
                    .test_support()
                    .max_h(rems(12.))
                    .overflow_y_scroll()
                    .pr_1()
                    .child(list),
            )
            .child(div().w_full().h_px().bg(border))
            .child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .w_40()
                            .flex_shrink_0()
                            .child(Label::new("Name").text_sm()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&self.id_input).small()),
                    ),
            )
            .child(kind_radios)
            .child(field_rows)
            .children(secret_row)
            .child(div().text_xs().text_color(muted).child(
                "Passwords are stored encrypted in the profile file; on \
                 macOS the keychain is consulted as well. Credentials \
                 entered into a prompt are kept for the current run only.",
            ))
            .child(buttons)
            .when_some(self.error.clone(), |this, err| {
                this.child(Label::new(err).text_sm().text_color(danger))
            })
    }
}

/// Open the Profiles dialog (Options menu).
pub(crate) fn open_profiles_dialog(window: &mut Window, cx: &mut App) {
    let body =
        cx.new(|cx| ProfilesBody::new(default_store_path(), window, cx));
    window.open_dialog(cx, move |dialog, window, _| {
        // `Dialog::w` takes `Pixels`, so resolve the rem width against
        // the current rem size; the builder re-runs on every layer
        // rebuild, so the dialog follows zoom changes.
        dialog
            .title("Profiles")
            .w(rems(35.).to_pixels(window.rem_size()))
            .child(body.clone())
    });
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;

    use super::*;

    /// The profile ids currently on disk at `store_path`.
    fn store_ids(store_path: &std::path::Path) -> Vec<String> {
        let store = ProfileStore::new(
            store_path.to_path_buf(),
            default_master_key().expect("master key from env"),
        );
        store
            .list()
            .expect("store must be readable")
            .into_iter()
            .map(|p| p.id)
            .collect()
    }

    /// UI integration test: deleting a profile is destructive and
    /// irreversible, so one click on the danger button may only raise
    /// the confirmation alert; removal happens on confirmation.
    #[gpui::test]
    fn deleting_a_profile_requires_confirmation(cx: &mut TestAppContext) {
        use gpui::{
            Bounds, WindowBounds, WindowOptions, test::TestWindowExt as _,
        };

        // Deterministic master key: `default_master_key` reads the
        // `COCOMO_MASTER_KEY` env var.
        //
        // SAFETY: nextest runs each test in its own process, and no
        // other thread has read the environment at this point.
        unsafe {
            std::env::set_var("COCOMO_MASTER_KEY", "aa".repeat(32));
        }
        let dir = tempfile::tempdir().expect("temp store dir");
        let store_path = dir.path().join("profiles.toml");
        let seed = ProfileStore::new(
            store_path.clone(),
            default_master_key().expect("master key from env"),
        );
        seed.add(Profile::new("alpha", ProviderType::Ftp))
            .expect("seed the store");

        cx.update(|cx| {
            gpui::init(cx);
            // `confirm_delete` logs through the shared buffer.
            cx.set_global(crate::log::LogBuffer::default());
        });

        let (window, _body) = cx.update(|cx| {
            gpui::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(
                        Bounds::maximized(None, cx),
                    )),
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    cx.new(|cx| {
                        ProfilesBody::new(store_path.clone(), window, cx)
                    })
                },
            )
            .expect("failed to open the test window")
        });

        // Select the seeded profile through its list row; only a
        // selected profile offers the Delete button.
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click(ElementId::from("profile-alpha"), cx);
        })
        .expect("failed to click the profile row");

        // One click on Delete may only raise the alert; it must not
        // remove the profile directly (the pre-fix bug).
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click(ElementId::from("profile-delete"), cx);
        })
        .expect("failed to click the delete button");
        assert!(
            cx.update_window(window, |_, window, cx| window
                .has_active_dialog(cx))
                .expect("window is gone"),
            "Delete must open a confirmation alert"
        );
        assert!(
            store_ids(&store_path).contains(&"alpha".to_string()),
            "the profile must survive until the alert is confirmed"
        );

        // Confirming the alert removes the profile and closes the dialog.
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click(ElementId::from("ok"), cx);
        })
        .expect("failed to confirm the alert");
        assert!(
            !store_ids(&store_path).contains(&"alpha".to_string()),
            "confirming the alert must remove the profile"
        );
        assert!(
            !cx.update_window(window, |_, window, cx| window
                .has_active_dialog(cx))
                .expect("window is gone"),
            "confirming the alert must close the dialog"
        );
    }

    #[test]
    fn every_offered_kind_has_fields() {
        for kind in KINDS {
            assert!(
                !fields_for(kind).is_empty(),
                "{kind} must offer at least one settings field"
            );
        }
        assert!(fields_for(ProviderType::Local).is_empty());
    }

    /// The `tls` setting is an independent true/false choice, so it must be
    /// offered as a switch rather than as free text that asks the user to
    /// type `true` or `false` (issue #73).
    #[test]
    fn tls_is_a_switch_and_never_free_text() {
        for kind in [ProviderType::Ftp, ProviderType::WebDav] {
            let tls = fields_for(kind)
                .iter()
                .find(|spec| spec.key == "tls")
                .unwrap_or_else(|| panic!("{kind} must offer a tls field"));
            assert_eq!(
                tls.label, "TLS",
                "{kind} must not hint at true/false in the label"
            );
            assert!(
                matches!(tls.kind, FieldKind::Bool { .. }),
                "{kind} tls must be a boolean field"
            );
        }
        // Everything else is still a free-text value.
        for kind in KINDS {
            for spec in fields_for(kind) {
                if spec.key == "tls" {
                    continue;
                }
                assert_eq!(
                    spec.kind,
                    FieldKind::Text,
                    "{kind} {} must be free text",
                    spec.key
                );
            }
        }
    }

    /// The switch's fallback for a profile without a `tls` key must be the
    /// value `from_profile` resolves, otherwise saving would silently flip
    /// WebDAV from TLS on to TLS off (issue #73).
    #[test]
    fn tls_defaults_match_the_resolver() {
        let default_of = |kind: ProviderType| match fields_for(kind)
            .iter()
            .find(|spec| spec.key == "tls")
            .expect("tls field")
            .kind
        {
            FieldKind::Bool { default } => default,
            FieldKind::Text => panic!("{kind} tls must be boolean"),
        };
        assert!(!default_of(ProviderType::Ftp));
        assert!(default_of(ProviderType::WebDav));
    }

    #[test]
    fn password_kinds_match_the_resolver_chain() {
        assert!(has_secret(ProviderType::Ftp));
        assert!(has_secret(ProviderType::Sftp));
        assert!(has_secret(ProviderType::WebDav));
        assert!(!has_secret(ProviderType::S3));
        assert!(!has_secret(ProviderType::Zip));
    }

    #[test]
    fn summary_prefers_an_endpoint_setting() {
        let mut profile = Profile::new("p", ProviderType::Ftp);
        assert_eq!(profile_summary(&profile), "ftp");
        profile.set_setting("host".into(), "ftp.example.com".into());
        assert_eq!(profile_summary(&profile), "ftp · ftp.example.com");
    }
}
