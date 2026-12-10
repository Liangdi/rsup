//! Cargo's user-level configuration file.

use std::path::{Path, PathBuf};

use gpui_kit::{
    AnyElement, App, Context, Entity, Focusable as _, IntoElement, Render, Subscription, Window,
    component::{
        ActiveTheme, Disableable as _, Icon, IconName, Sizable as _,
        button::{Button, ButtonVariants as _},
        clipboard::Clipboard,
        h_flex,
        input::{Editor, EditorState, InputEvent},
        menu::{DropdownMenu as _, PopupMenuItem},
        separator::Separator,
        tag::Tag,
        v_flex,
    },
    div,
    prelude::*,
};

use super::{
    state::RustState,
    widgets::{self, code, reveal_button},
};
use crate::core::{CargoConfig, Choice, RegistrySource, config_toml};
use crate::tr;

pub struct ConfigPage {
    state: Entity<RustState>,
    editor: Entity<EditorState>,
    /// The text the editor holds, to tell whether the file behind it has changed.
    shown: Option<String>,
    /// Whether the editor takes changes to the file.
    editing: bool,
    /// Why the text in the editor was last refused; shown until it changes.
    rejected: Option<String>,
    #[allow(dead_code)]
    subscriptions: Vec<Subscription>,
}

impl ConfigPage {
    pub fn new(state: &Entity<RustState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let editor = cx.new(|cx| EditorState::new(window, cx).line_number(true));
        // Cargo's settings are TOML, and the page is often the first place one reads it: keys,
        // tables and values are painted apart.
        editor.update(cx, |editor, cx| editor.set_highlighter("toml", cx));
        let mut this = Self {
            state: state.clone(),
            editor: editor.clone(),
            shown: None,
            editing: false,
            rejected: None,
            subscriptions: Vec::new(),
        };
        this.subscriptions
            .push(cx.observe_in(state, window, |this, state, window, cx| {
                this.show_file(Self::file_text(state.read(cx)), window, cx);
                cx.notify();
            }));
        this.subscriptions
            .push(cx.subscribe(&editor, |this, _, event: &InputEvent, cx| {
                // Saving is offered once the text differs from the file, and text that was
                // refused is tried again once it changes.
                if let InputEvent::Change = event {
                    this.rejected = None;
                    cx.notify();
                }
            }));
        this.show_file(Self::file_text(state.read(cx)), window, cx);
        this
    }

    /// The configuration file's text; `None` while there is none to show.
    fn file_text(state: &RustState) -> Option<String> {
        state
            .snapshot
            .as_ref()?
            .config
            .as_ref()
            .ok()?
            .as_ref()
            .map(|config| config.content.clone())
    }

    /// Puts the configuration file's text into the editor whenever that text has changed, unless
    /// the user is editing: their text stays until it is saved or dropped.
    fn show_file(&mut self, content: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        if self.editing {
            return;
        }
        if content == self.shown {
            return;
        }
        let text = content.clone().unwrap_or_default();
        self.editor
            .update(cx, |editor, cx| editor.set_value(text, window, cx));
        self.shown = content;
    }

    fn edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editing = true;
        self.rejected = None;
        let editor = self.editor.update(cx, |editor, cx| editor.focus_handle(cx));
        window.focus(&editor, cx);
        cx.notify();
    }

    fn cancel_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editing = false;
        self.rejected = None;
        // Back to what the file holds now, which may have changed while the user was editing.
        self.shown = None;
        let content = Self::file_text(self.state.read(cx));
        self.show_file(content, window, cx);
        cx.notify();
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let text = self.editor.read(cx).value().to_string();
        let saved = self
            .state
            .update(cx, |state, cx| state.save_config(text, cx));
        match saved {
            Ok(()) => {
                self.editing = false;
                self.rejected = None;
            }
            Err(message) => self.rejected = Some(message),
        }
        cx.notify();
    }

    fn switch_registry(&mut self, choice: Choice, cx: &mut Context<Self>) {
        let in_use = self.state.read(cx).snapshot.as_ref().and_then(|snapshot| {
            snapshot
                .config
                .as_ref()
                .ok()
                .and_then(|config| config.as_ref())
                .and_then(|config| Choice::of(&config.registry))
        });
        if in_use == Some(choice) {
            return;
        }
        self.state
            .update(cx, |state, cx| state.switch_registry(choice, cx));
    }

    /// The page for a Cargo home that has no configuration file yet.
    fn missing(&self, cargo_home: &Path, cx: &mut Context<Self>) -> AnyElement {
        let path = config_toml::config_path(cargo_home);
        let state = self.state.clone();
        widgets::empty_state(
            IconName::FileText,
            tr!("config.missing.title"),
            tr!("config.missing.body", path = path.display()),
        )
        .child(
            h_flex()
                .gap_2()
                .child(
                    Button::new("create-config")
                        .primary()
                        .small()
                        .label(tr!("config.create"))
                        .on_click(move |_, _, cx| {
                            state.update(cx, |state, cx| state.create_config(cx))
                        }),
                )
                .child(mirror_menu(None, &tr!("config.choose_mirror"), false, cx)),
        )
        .into_any_element()
    }

    fn render_file(&self, config: &CargoConfig, cx: &mut Context<Self>) -> AnyElement {
        let current = Choice::of(&config.registry);
        let busy = self.state.read(cx).job().is_some();
        let text = self.editor.read(cx).value();
        let unsaved = self.editing && Some(text.as_str()) != self.shown.as_deref();
        let path = config.path.display().to_string();
        let mirror_label = current.map_or_else(
            || config.registry.label(),
            |choice| choice.label().to_string(),
        );

        v_flex()
            .size_full()
            .gap_3()
            .p_4()
            .child(
                h_flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap_2()
                    .child(Tag::secondary().child(if config.legacy {
                        tr!("config.file.legacy")
                    } else {
                        "config.toml".to_string()
                    }))
                    .child(code(path.clone(), cx))
                    .child(
                        Clipboard::new("copy-config-path")
                            .value(path)
                            .tooltip(tr!("common.copy_path")),
                    )
                    .child(reveal_button("reveal-config", &config.path))
                    .child(Separator::vertical().h_4())
                    .child(tr!("config.mirror.label"))
                    .child(mirror_menu(
                        current,
                        &mirror_label,
                        self.editing || busy,
                        cx,
                    ))
                    .child(div().flex_1())
                    .child(self.render_edit_actions(unsaved, cx)),
            )
            .when_some(
                match &config.registry {
                    RegistrySource::Invalid(message) => {
                        Some(alert(tr!("registry.invalid.toml", message = message), cx))
                    }
                    _ => None,
                },
                |this, alert| this.child(alert),
            )
            .when_some(self.rejected.clone(), |this, message| {
                this.child(alert(tr!("config.save_failed", message = message), cx))
            })
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .child(Editor::new(&self.editor).readonly(!self.editing).h_full()),
            )
            .into_any_element()
    }

    fn render_edit_actions(&self, unsaved: bool, cx: &mut Context<Self>) -> AnyElement {
        if !self.editing {
            return Button::new("edit-config")
                .small()
                .label(tr!("config.edit"))
                .on_click(cx.listener(|this, _, window, cx| this.edit(window, cx)))
                .into_any_element();
        }
        h_flex()
            .items_center()
            .gap_2()
            .child(Tag::warning().small().child(tr!("config.editing")))
            .child(
                Button::new("cancel-edit")
                    .small()
                    .label(tr!("common.cancel"))
                    .on_click(cx.listener(|this, _, window, cx| this.cancel_edit(window, cx))),
            )
            .child(
                Button::new("save-config")
                    .small()
                    .primary()
                    .label(tr!("common.save"))
                    .disabled(!unsaved)
                    .on_click(cx.listener(|this, _, _, cx| this.save(cx))),
            )
            .into_any_element()
    }
}

impl Render for ConfigPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        enum Shown {
            Nothing(PathBuf),
            File(CargoConfig),
        }
        let shown = {
            let state = self.state.read(cx);
            let Some(snapshot) = state.snapshot.as_ref() else {
                return widgets::loading(cx);
            };
            match &snapshot.config {
                Err(message) => return widgets::failure(message),
                Ok(None) => Shown::Nothing(snapshot.paths.cargo_home.path.clone()),
                Ok(Some(config)) => Shown::File(config.clone()),
            }
        };
        match shown {
            Shown::Nothing(cargo_home) => self.missing(&cargo_home, cx),
            Shown::File(config) => self.render_file(&config, cx),
        }
    }
}

/// The menu of indexes that can stand in for crates.io, with the one in use ticked.
fn mirror_menu(
    current: Option<Choice>,
    label: &str,
    disabled: bool,
    cx: &mut Context<ConfigPage>,
) -> impl IntoElement {
    let view = cx.entity();
    Button::new("mirror-menu")
        .small()
        .label(label.to_string())
        .disabled(disabled)
        .dropdown_caret(true)
        .dropdown_menu(move |menu, _, _| {
            Choice::ALL.into_iter().fold(menu, |menu, choice| {
                let view = view.clone();
                menu.item(
                    PopupMenuItem::new(choice.label())
                        .checked(Some(choice) == current)
                        .on_click(move |_, _, cx| {
                            view.update(cx, |this, cx| this.switch_registry(choice, cx))
                        }),
                )
            })
        })
}

/// A line in the danger colour saying what is wrong.
pub(super) fn alert(message: impl Into<gpui_kit::SharedString>, cx: &App) -> AnyElement {
    let theme = cx.theme();
    h_flex()
        .flex_shrink_0()
        .items_start()
        .gap_2()
        .p_3()
        .rounded(theme.radius)
        .border_1()
        .border_color(theme.danger)
        .text_color(theme.danger)
        .child(Icon::new(IconName::CircleAlert).small())
        .child(message.into())
        .into_any_element()
}
