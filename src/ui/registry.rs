//! The registries cargo takes a token for, and the token saved for each.

use std::path::Path;

use gpui_kit::{
    AnyElement, App, Context, ElementId, Entity, Focusable as _, FontWeight, IntoElement, Pixels,
    Render, SharedString, Subscription, TestSupportExt as _, Window,
    assets::IconName as CatalogIcon,
    component::{
        ActiveTheme, Disableable as _, Icon, IconName, Sizable as _, WindowExt,
        button::{Button, ButtonVariant, ButtonVariants as _},
        clipboard::Clipboard,
        h_flex,
        input::{Input, InputEvent, InputState},
        link::Link,
        tag::Tag,
        v_flex,
    },
    div,
    prelude::*,
    px,
};

use super::{
    config::alert,
    state::RustState,
    widgets::{self, Tone, code, ellipsis, note, page, page_body, reveal_button},
};
use crate::core::{Credentials, Registry, RegistrySource, Token, registry};
use crate::tr;

/// Where the name of a registry sits after its icon.
const INDENT: Pixels = px(24.);

/// A form that is open on the page.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Form {
    /// Where the token of a registry is typed; `None` is crates.io.
    Token(Option<String>),
    /// Where a registry that the configuration does not know yet is described.
    Add,
}

pub struct RegistryPage {
    state: Entity<RustState>,
    form: Option<Form>,
    /// The name and the index of the registry to add.
    name: Entity<InputState>,
    index: Entity<InputState>,
    /// The token typed: the one to save, or the one the registry to add starts with.
    token: Entity<InputState>,
    /// Why what was typed was last refused; shown until it changes.
    rejected: Option<String>,
    #[allow(dead_code)]
    subscriptions: Vec<Subscription>,
}

impl RegistryPage {
    pub fn new(state: &Entity<RustState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let name =
            cx.new(|cx| InputState::new(window, cx).placeholder(tr!("registry.name.placeholder")));
        let index =
            cx.new(|cx| InputState::new(window, cx).placeholder(tr!("registry.index.placeholder")));
        let token = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder(tr!("registry.token.placeholder"))
        });
        let mut this = Self {
            state: state.clone(),
            form: None,
            name,
            index,
            token,
            rejected: None,
            subscriptions: Vec::new(),
        };
        this.watch_fields(window, cx);
        this
    }

    /// What the three fields of a form say as they are typed: a refused entry is judged again,
    /// and one that is finished is submitted.
    fn watch_fields(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for input in [self.name.clone(), self.index.clone(), self.token.clone()] {
            self.subscriptions.push(cx.subscribe_in(
                &input,
                window,
                |this, _, event: &InputEvent, window, cx| match event {
                    // A refused entry is judged again once it changes.
                    InputEvent::Change => {
                        this.rejected = None;
                        cx.notify();
                    }
                    InputEvent::PressEnter { .. } => this.submit(window, cx),
                    _ => {}
                },
            ));
        }
    }

    /// Says the fields' placeholders in the language the interface speaks now.
    pub fn relabel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        widgets::relabel(&mut self.name, tr!("registry.name.placeholder"), window, cx);
        widgets::relabel(
            &mut self.index,
            tr!("registry.index.placeholder"),
            window,
            cx,
        );
        widgets::relabel(
            &mut self.token,
            tr!("registry.token.placeholder"),
            window,
            cx,
        );
        // The fields are new, so the old subscriptions are dropped and the new ones listened for.
        self.subscriptions.clear();
        self.watch_fields(window, cx);
    }

    fn typed(&self, input: &Entity<InputState>, cx: &App) -> String {
        input.read(cx).value().to_string()
    }

    /// Brings up a form, with nothing left in it of what was typed before.
    fn open(&mut self, form: Form, window: &mut Window, cx: &mut Context<Self>) {
        self.form = Some(form);
        self.rejected = None;
        let first = match &self.form {
            Some(Form::Token(_)) => self.token.clone(),
            _ => self.name.clone(),
        };
        for input in [self.name.clone(), self.index.clone(), self.token.clone()] {
            input.update(cx, |input, cx| input.set_value("", window, cx));
        }
        let focus = first.update(cx, |input, cx| input.focus_handle(cx));
        window.focus(&focus, cx);
        cx.notify();
    }

    /// Puts the form away. What was typed is not kept, a token least of all.
    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.form = None;
        self.rejected = None;
        self.token
            .update(cx, |input, cx| input.set_value("", window, cx));
        cx.notify();
    }

    /// Whether the form that is open holds what it takes: a token, or a name and an index. Read
    /// as the page is drawn, so that it cannot fall behind what was typed.
    fn filled(&self, cx: &App) -> bool {
        let blank = |input: &Entity<InputState>| input.read(cx).value().trim().is_empty();
        match self.form {
            Some(Form::Token(_)) => !blank(&self.token),
            Some(Form::Add) => !blank(&self.name) && !blank(&self.index),
            None => false,
        }
    }

    /// Saves what the form holds, or says in it why that cannot be done.
    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let token = self.typed(&self.token, cx);
        let saved = match self.form.clone() {
            Some(Form::Token(registry)) => self.state.update(cx, |state, cx| {
                state.save_token(registry.as_deref(), &token, cx)
            }),
            Some(Form::Add) => {
                let name = self.typed(&self.name, cx);
                let index = self.typed(&self.index, cx);
                self.state.update(cx, |state, cx| {
                    state.add_registry(&name, &index, &token, cx)
                })
            }
            None => return,
        };
        match saved {
            Ok(()) => self.close(window, cx),
            Err(message) => {
                self.rejected = Some(message);
                cx.notify();
            }
        }
    }

    /// Asks before a token is removed: crates.io shows a token only once, so one that is not
    /// kept elsewhere has to be made anew.
    fn confirm_remove_token(
        &mut self,
        registry: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let what = registry.clone().unwrap_or_else(|| "crates.io".to_string());
        let description = if registry.is_none() {
            tr!(
                "registry.remove_token.crates_io",
                url = registry::CRATES_IO_TOKENS
            )
        } else {
            tr!("registry.remove_token.other", registry = what)
        };
        let state = self.state.clone();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let state = state.clone();
            let registry = registry.clone();
            alert
                .confirm()
                .title(tr!("registry.remove_token.title", registry = what))
                .description(description.clone())
                .ok_text(tr!("registry.remove_token.label"))
                .ok_variant(ButtonVariant::Danger)
                .cancel_text(tr!("common.cancel"))
                .on_ok(move |_, _, cx| {
                    state.update(cx, |state, cx| state.remove_token(registry.as_deref(), cx));
                    true
                })
        });
    }

    /// Asks before a registry is removed, since what depends on it can no longer be installed
    /// from it or published to it.
    fn confirm_remove_registry(
        &mut self,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let state = self.state.clone();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let state = state.clone();
            let name = name.clone();
            alert
                .confirm()
                .title(tr!("registry.remove_registry.title", name = name))
                .description(tr!("registry.remove_registry.body", name = name))
                .ok_text(tr!("registry.remove_registry.label"))
                .ok_variant(ButtonVariant::Danger)
                .cancel_text(tr!("common.cancel"))
                .on_ok(move |_, _, cx| {
                    state.update(cx, |state, cx| state.remove_registry(&name, cx));
                    true
                })
        });
    }

    /// The file that holds the tokens: its name, where it is, and how to get to it.
    fn render_file(&self, file: &Shown, cargo_home: &Path, cx: &App) -> AnyElement {
        let path = match file {
            Shown::File(file) => file.path.clone(),
            _ => registry::credentials_path(cargo_home),
        };
        let path_text = path.display().to_string();
        h_flex()
            .flex_shrink_0()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(Tag::secondary().child(match file {
                Shown::File(file) if file.legacy => tr!("registry.file.legacy"),
                Shown::File(_) => "credentials.toml".to_string(),
                _ => tr!("registry.file.missing"),
            }))
            .child(code(path_text, cx))
            .when(matches!(file, Shown::File(_)), |this| {
                this.child(
                    Clipboard::new("copy-credentials-path")
                        .value(path.display().to_string())
                        .tooltip(tr!("common.copy_path")),
                )
                .child(reveal_button("reveal-credentials", &path))
            })
            .into_any_element()
    }

    /// The registries, one under the other in a single box.
    fn render_registries(
        &self,
        registries: &[Registry],
        mirrored: bool,
        locked: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        v_flex()
            .w_full()
            .flex_shrink_0()
            .border_1()
            .border_color(theme.border)
            .rounded(theme.radius)
            .overflow_hidden()
            .children(registries.iter().enumerate().map(|(position, registry)| {
                let under = position > 0;
                let mirrored = mirrored && registry.name.is_none();
                self.render_registry(registry, mirrored, locked, under, cx)
            }))
            .into_any_element()
    }

    fn render_registry(
        &self,
        registry: &Registry,
        mirrored: bool,
        locked: bool,
        under: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let editing = self.form == Some(Form::Token(registry.name.clone()));
        let icon: Icon = if registry.name.is_none() {
            IconName::Globe.into()
        } else {
            CatalogIcon::KeyRound.into()
        };

        let mut lines = v_flex().flex_1().min_w_0().gap_1().child(
            h_flex()
                .items_center()
                .gap_2()
                .child(icon.small().text_color(theme.muted_foreground))
                .child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .child(registry.label().to_string()),
                )
                .child(status(&registry.token))
                .when_some(registry.token.saved(), |this, _| {
                    this.child(
                        div()
                            .font_family(theme.mono_font_family.clone())
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(format!("••••••••{}", registry.token.tail())),
                    )
                })
                .child(div().flex_1())
                .child(self.render_actions(registry, editing, locked, cx)),
        );
        match &registry.name {
            None if mirrored => {
                lines = lines.child(said(
                    "mirror-note",
                    Tone::Muted,
                    tr!("registry.mirror.note"),
                    cx,
                ))
            }
            None => {}
            Some(_) if registry.index.is_empty() => {
                lines = lines.child(said(
                    format!("undefined/{}", registry.label()),
                    Tone::Danger,
                    tr!("registry.undefined", name = registry.label()),
                    cx,
                ))
            }
            Some(_) => {
                lines = lines.child(
                    ellipsis(registry.index.clone())
                        .pl(INDENT)
                        .text_sm()
                        .text_color(theme.muted_foreground),
                )
            }
        }
        if let Token::InConfig(_) = registry.token {
            lines = lines.child(said(
                format!("legacy-token/{}", registry.label()),
                Tone::Muted,
                tr!("registry.legacy_token"),
                cx,
            ));
        }
        if editing {
            lines = lines.child(self.render_token_form(registry, cx));
        }

        v_flex()
            .id(format!("registry/{}", registry.label()))
            .test_support()
            .w_full()
            .p_3()
            .when(under, |this| this.border_t_1().border_color(theme.border))
            .child(lines)
            .into_any_element()
    }

    /// What can be done to a registry from its row.
    fn render_actions(
        &self,
        registry: &Registry,
        editing: bool,
        locked: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let label = registry.label().to_string();
        let key = registry.name.clone();
        if editing {
            return h_flex()
                .items_center()
                .gap_2()
                .child(
                    Button::new("cancel-token")
                        .small()
                        .label(tr!("common.cancel"))
                        .on_click(cx.listener(|this, _, window, cx| this.close(window, cx))),
                )
                .child(
                    Button::new("save-token")
                        .small()
                        .primary()
                        .label(tr!("registry.save"))
                        .disabled(!self.filled(cx))
                        .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
                )
                .into_any_element();
        }
        let mut row = h_flex().flex_shrink_0().items_center().gap_2();
        if let Some(token) = registry.token.saved() {
            row = row
                .child(
                    Clipboard::new(format!("copy-token/{label}"))
                        .value(token.to_string())
                        .tooltip(tr!("registry.copy_token")),
                )
                .child(
                    Button::new(format!("remove-token/{label}"))
                        .small()
                        .label(tr!("registry.remove_token.label"))
                        .disabled(locked)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.confirm_remove_token(key.clone(), window, cx)
                        })),
                );
        }
        let key = registry.name.clone();
        row = row.child(
            Button::new(format!("login/{label}"))
                .small()
                .label(if registry.token.saved().is_some() {
                    tr!("registry.change")
                } else {
                    tr!("registry.login")
                })
                .disabled(locked)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.open(Form::Token(key.clone()), window, cx)
                })),
        );
        if let Some(name) = registry.name.clone() {
            row = row.child(
                Button::new(format!("remove-registry/{label}"))
                    .small()
                    .ghost()
                    .icon(Icon::new(CatalogIcon::Trash))
                    .tooltip(tr!("registry.remove_registry.label"))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.confirm_remove_registry(name.clone(), window, cx)
                    })),
            );
        }
        row.into_any_element()
    }

    /// Where the token of `registry` is typed.
    fn render_token_form(&self, registry: &Registry, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let name = registry.label().to_string();
        v_flex()
            .w_full()
            .gap_2()
            .pl(INDENT)
            .pr_1()
            .pt_1()
            .child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .child(Input::new(&self.token).small().w(px(420.)).mask_toggle()),
            )
            .children(self.rejected.as_deref().map(|message| {
                widgets::note(
                    Icon::new(IconName::CircleAlert).small(),
                    Tone::Danger,
                    message.to_string(),
                    cx,
                )
            }))
            .child(if registry.name.is_none() {
                h_flex()
                    .items_center()
                    .gap_1()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(tr!("registry.token.create.before"))
                    .child(
                        Link::new("crates-io-tokens")
                            .href(registry::CRATES_IO_TOKENS)
                            .child("crates.io"),
                    )
                    .child(tr!("registry.token.create.after"))
            } else {
                h_flex()
                    .items_center()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(tr!("registry.token.hint", name = name))
            })
            .into_any_element()
    }

    /// The form that adds a registry, or the button that brings it up.
    fn render_add(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        if self.form != Some(Form::Add) {
            return h_flex()
                .w_full()
                .child(
                    Button::new("add-registry")
                        .small()
                        .outline()
                        .icon(Icon::new(IconName::Plus))
                        .label(tr!("registry.add.label"))
                        .on_click(
                            cx.listener(|this, _, window, cx| this.open(Form::Add, window, cx)),
                        ),
                )
                .into_any_element();
        }
        v_flex()
            .w_full()
            .flex_shrink_0()
            .gap_3()
            .p_4()
            .border_1()
            .border_color(theme.border)
            .rounded(theme.radius)
            .child(
                div()
                    .font_weight(FontWeight::MEDIUM)
                    .child(tr!("registry.add.label")),
            )
            .child(field(
                tr!("registry.field.name.label"),
                Input::new(&self.name).small(),
                tr!("registry.field.name.hint"),
                cx,
            ))
            .child(field(
                tr!("registry.field.index.label"),
                Input::new(&self.index).small(),
                tr!("registry.field.index.hint"),
                cx,
            ))
            .child(field(
                "Token",
                Input::new(&self.token).small().mask_toggle(),
                tr!("registry.field.token.hint"),
                cx,
            ))
            .children(self.rejected.as_deref().map(|message| {
                widgets::note(
                    Icon::new(IconName::CircleAlert).small(),
                    Tone::Danger,
                    message.to_string(),
                    cx,
                )
            }))
            .child(
                h_flex()
                    .items_center()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("cancel-registry")
                            .small()
                            .label(tr!("common.cancel"))
                            .on_click(cx.listener(|this, _, window, cx| this.close(window, cx))),
                    )
                    .child(
                        Button::new("save-registry")
                            .small()
                            .primary()
                            .label(tr!("registry.add.submit"))
                            .disabled(!self.filled(cx))
                            .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
                    ),
            )
            .into_any_element()
    }
}

/// What there is of the file that holds the tokens.
enum Shown {
    /// Neither `credentials.toml` nor the legacy `credentials` exists.
    Missing,
    File(Credentials),
    /// Why it could not be read.
    Failed(String),
}

/// A line under a registry's name: something worth knowing, or something wrong.
fn said(
    id: impl Into<ElementId>,
    tone: Tone,
    text: impl Into<SharedString>,
    cx: &App,
) -> impl IntoElement {
    let icon = match tone {
        Tone::Muted => IconName::Info,
        Tone::Danger => IconName::CircleAlert,
    };
    div()
        .id(id)
        .test_support()
        .child(note(Icon::new(icon).small(), tone, text, cx))
}

/// What a registry's row says about its token.
fn status(token: &Token) -> Tag {
    match token {
        Token::None => Tag::secondary(),
        Token::Saved(_) => Tag::success(),
        Token::InConfig(_) => Tag::warning(),
    }
    .small()
    .child(match token {
        Token::None => tr!("registry.token.none"),
        Token::Saved(_) => tr!("registry.token.saved"),
        Token::InConfig(_) => tr!("registry.token.in_config"),
    })
}

/// A line of a form: what goes in it, the input, and a word on what that is.
fn field(
    label: impl Into<SharedString>,
    input: Input,
    hint: impl Into<SharedString>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    h_flex()
        .items_start()
        .gap_3()
        .child(
            div()
                .w(px(72.))
                .flex_shrink_0()
                .pt_1p5()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(label.into()),
        )
        .child(
            v_flex().flex_1().min_w_0().gap_1().child(input).child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(hint.into()),
            ),
        )
        .into_any_element()
}

impl Render for RegistryPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (file, cargo_home, registries, mirrored) = {
            let state = self.state.read(cx);
            let Some(snapshot) = state.snapshot.as_ref() else {
                return widgets::loading(cx);
            };
            let file = match &snapshot.credentials {
                Err(message) => Shown::Failed(message.clone()),
                Ok(None) => Shown::Missing,
                Ok(Some(file)) => Shown::File(file.clone()),
            };
            // A mirror stands in for crates.io when something in the configuration replaces it.
            let mirrored = snapshot
                .config
                .as_ref()
                .ok()
                .and_then(|config| config.as_ref())
                .is_some_and(|config| config.registry != RegistrySource::Official);
            (
                file,
                snapshot.paths.cargo_home.path.clone(),
                snapshot.registries(),
                mirrored,
            )
        };
        // Nothing is saved or taken away into a file cargo could not read.
        let invalid = match &file {
            Shown::File(file) => file
                .error()
                .map(|message| tr!("registry.invalid.toml", message = message)),
            Shown::Failed(message) => Some(tr!("registry.unreadable", message = message)),
            Shown::Missing => None,
        };
        let locked = invalid.is_some();

        page("registries")
            .child(
                page_body()
                    .gap_4()
                    .child(self.render_file(&file, &cargo_home, cx))
                    .child(note(
                        Icon::new(IconName::Info).small(),
                        Tone::Muted,
                        tr!("registry.file.note"),
                        cx,
                    ))
                    .when_some(invalid, |this, message| this.child(alert(message, cx)))
                    .child(self.render_registries(&registries, mirrored, locked, cx))
                    .child(self.render_add(cx)),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use gpui_kit::{AnyWindowHandle, Entity, TestAppContext, px, size, test::TestWindowExt};

    use super::*;
    use crate::core::{Snapshot, config_toml};
    use crate::ui::{
        state::Event,
        test_support::{open_window, snapshot_of},
    };

    /// A configuration that mirrors crates.io and defines one private registry.
    const CONFIG: &str = "[source.crates-io]\nreplace-with = 'aliyun'\n[source.aliyun]\nregistry = \"sparse+https://mirrors.aliyun.com/crates.io-index/\"\n\n[registries.r404]\nindex = \"sparse+https://git.example.com/index/\"\n";

    /// An installation whose Cargo home holds [`CONFIG`] and nothing else.
    fn installation() -> PathBuf {
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

        static MADE: AtomicUsize = AtomicUsize::new(0);
        let home = std::env::temp_dir().join(format!(
            "rsup-registry-page-{}-{}",
            std::process::id(),
            MADE.fetch_add(1, Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&home);
        let cargo = home.join("cargo");
        std::fs::create_dir_all(&cargo).unwrap();
        std::fs::write(cargo.join("config.toml"), CONFIG).unwrap();
        home
    }

    /// What is read of the installation in `home`.
    fn read(home: &Path) -> Snapshot {
        let cargo = home.join("cargo");
        let mut snapshot = snapshot_of(home, &[]);
        snapshot.config = config_toml::load(&cargo).map_err(|error| error.to_string());
        snapshot.credentials = registry::load(&cargo).map_err(|error| error.to_string());
        snapshot
    }

    /// The text of the file called `name` in the Cargo home in `home`; empty when there is none.
    fn file(home: &Path, name: &str) -> String {
        std::fs::read_to_string(home.join("cargo").join(name)).unwrap_or_default()
    }

    fn names_in(home: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(home.join("cargo"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// The page of the installation in `home`, in a window of its own. What the state reports is
    /// kept.
    #[cfg(unix)]
    fn open(
        cx: &mut TestAppContext,
        home: &Path,
    ) -> (
        AnyWindowHandle,
        Entity<RegistryPage>,
        Entity<RustState>,
        Entity<Vec<Event>>,
    ) {
        let mut state = RustState::with_log(Vec::new());
        state.snapshot = Some(read(home));
        let (state, events) = cx.update(|cx| {
            let state = cx.new(|_| state);
            let events = cx.new(|_| Vec::new());
            cx.subscribe(&state, {
                let events = events.clone();
                move |_, event: &Event, cx| {
                    events.update(cx, |events, _| events.push(event.clone()))
                }
            })
            .detach();
            (state, events)
        });
        let (window, page) = open_window(cx, size(px(900.), px(640.)), |window, cx| {
            cx.new(|cx| RegistryPage::new(&state, window, cx))
        });
        (window, page, state, events)
    }

    fn click(window: AnyWindowHandle, cx: &mut TestAppContext, id: &'static str) {
        window
            .update(cx, |_, window, cx| window.click(id, cx))
            .unwrap();
    }

    /// Whether something with that id is drawn.
    fn shown(window: AnyWindowHandle, cx: &mut TestAppContext, id: &'static str) -> bool {
        window
            .update(cx, |_, window, cx| {
                window.render_frame(cx);
                window.try_find(id).is_some()
            })
            .unwrap()
    }

    /// What the button with that id says.
    fn says(window: AnyWindowHandle, cx: &mut TestAppContext, id: &'static str) -> Option<String> {
        window
            .update(cx, |_, window, cx| {
                window.render_frame(cx);
                window
                    .try_find(id)
                    .and_then(|found| found.label().map(str::to_string))
            })
            .unwrap()
    }

    /// Whether the element with that id can be acted on.
    fn disabled(
        window: AnyWindowHandle,
        cx: &mut TestAppContext,
        id: &'static str,
    ) -> Option<bool> {
        window
            .update(cx, |_, window, cx| {
                window.render_frame(cx);
                window.try_find(id).and_then(|found| found.disabled())
            })
            .unwrap()
    }

    /// Puts `text` into one of the page's inputs.
    fn type_into(
        window: AnyWindowHandle,
        cx: &mut TestAppContext,
        page: &Entity<RegistryPage>,
        input: fn(&RegistryPage) -> &Entity<InputState>,
        text: &str,
    ) {
        window
            .update(cx, |_, window, cx| {
                page.update(cx, |page, cx| {
                    input(page).update(cx, |input, cx| input.set_value(text, window, cx))
                })
            })
            .unwrap();
    }

    fn typed(
        cx: &mut TestAppContext,
        page: &Entity<RegistryPage>,
        input: fn(&RegistryPage) -> &Entity<InputState>,
    ) -> String {
        cx.update(|cx| input(page.read(cx)).read(cx).value().to_string())
    }

    fn rejected(cx: &mut TestAppContext, page: &Entity<RegistryPage>) -> Option<String> {
        cx.update(|cx| page.read(cx).rejected.clone())
    }

    fn events_of(events: &Entity<Vec<Event>>, cx: &mut TestAppContext) -> Vec<Event> {
        events.read_with(cx, |events, _| events.clone())
    }

    fn notices(events: &[Event]) -> Vec<&str> {
        events
            .iter()
            .map(|event| match event {
                Event::Notice { message, .. } => message.as_str(),
                Event::JobEnded(_) => "a job ended",
            })
            .collect()
    }

    #[cfg(unix)]
    #[gpui_kit::test]
    fn every_registry_is_listed_with_what_can_be_done_to_it(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let home = installation();
        std::fs::write(
            home.join("cargo/credentials.toml"),
            "[registry]\ntoken = \"cio_abcdefgh1234\"\n",
        )
        .unwrap();
        let (window, _page, state, _events) = open(cx, &home);
        cx.run_until_parked();

        // crates.io with a token saved: replace it, copy it or remove it. The registry itself stays.
        assert_eq!(says(window, cx, "login/crates.io").as_deref(), Some("更换"));
        for id in [
            "copy-token/crates.io",
            "remove-token/crates.io",
            "mirror-note",
            "add-registry",
        ] {
            assert!(shown(window, cx, id), "{id} is drawn");
        }
        assert!(!shown(window, cx, "remove-registry/crates.io"));

        // The private registry without one: log in to it, or remove it.
        assert_eq!(says(window, cx, "login/r404").as_deref(), Some("登录"));
        assert!(shown(window, cx, "remove-registry/r404"));
        assert!(!shown(window, cx, "copy-token/r404"));
        assert!(!shown(window, cx, "legacy-token/r404"));
        assert!(!shown(window, cx, "undefined/r404"));

        // A token the configuration kept, the old way; and one for a registry it does not define.
        std::fs::write(
            home.join("cargo/config.toml"),
            format!(
                "{CONFIG}\n[registries.legacy]\nindex = \"sparse+https://legacy.example.com/\"\ntoken = \"legacy-abcdefgh1234\"\n"
            ),
        )
        .unwrap();
        std::fs::write(
            home.join("cargo/credentials.toml"),
            "[registry]\ntoken = \"cio_abcdefgh1234\"\n\n[registries.r404]\ntoken = \"r404-abcdefgh1234\"\n\n[registries.orphan]\ntoken = \"orphan-abcdefgh1234\"\n",
        )
        .unwrap();
        state.update(cx, |state, cx| {
            state.snapshot = Some(read(&home));
            cx.notify();
        });
        assert!(shown(window, cx, "copy-token/r404"));
        assert_eq!(says(window, cx, "login/r404").as_deref(), Some("更换"));
        assert!(shown(window, cx, "copy-token/legacy"));
        assert!(shown(window, cx, "legacy-token/legacy"));
        assert!(shown(window, cx, "undefined/orphan"));
        assert!(shown(window, cx, "remove-registry/orphan"));
        assert!(!shown(window, cx, "undefined/legacy"));

        // Without a mirror nothing is said about one, and nothing is offered for an unreadable file.
        std::fs::write(
            home.join("cargo/config.toml"),
            "[registries.r404]\nindex = \"sparse+https://git.example.com/index/\"\n",
        )
        .unwrap();
        std::fs::write(home.join("cargo/credentials.toml"), "[registry\n").unwrap();
        state.update(cx, |state, cx| {
            state.snapshot = Some(read(&home));
            cx.notify();
        });
        assert!(!shown(window, cx, "mirror-note"));
        assert_eq!(disabled(window, cx, "login/crates.io"), Some(true));
        assert_eq!(disabled(window, cx, "login/r404"), Some(true));
        assert!(!shown(window, cx, "copy-token/crates.io"));

        std::fs::remove_dir_all(&home).unwrap();
    }

    #[cfg(unix)]
    #[gpui_kit::test]
    fn a_token_typed_for_a_registry_is_saved_where_cargo_looks_for_it(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let home = installation();
        let (window, page, _state, events) = open(cx, &home);
        cx.run_until_parked();
        click(window, cx, "login/r404");
        assert!(shown(window, cx, "save-token"));

        // Nothing can be saved until a token is typed; one with a space inside is refused here,
        // and nothing is written either way.
        click(window, cx, "save-token");
        assert!(shown(window, cx, "save-token"));
        assert_eq!(rejected(cx, &page), None);
        assert_eq!(file(&home, "credentials.toml"), "");
        type_into(window, cx, &page, |page| &page.token, "abc def");
        click(window, cx, "save-token");
        assert!(shown(window, cx, "save-token"));
        assert_eq!(
            rejected(cx, &page).as_deref(),
            Some("token 里不能有空格或换行，请检查是否粘贴完整")
        );
        assert_eq!(names_in(&home), ["config.toml"]);

        // Saved in a file for its owner alone, with no copy of it kept.
        type_into(window, cx, &page, |page| &page.token, "r404-abcdefgh1234");
        click(window, cx, "save-token");
        assert!(!shown(window, cx, "save-token"));
        cx.run_until_parked();
        assert_eq!(
            file(&home, "credentials.toml"),
            "[registries.r404]\ntoken = \"r404-abcdefgh1234\"\n"
        );
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(home.join("cargo/credentials.toml"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert_eq!(names_in(&home), ["config.toml", "credentials.toml"]);
        assert_eq!(notices(&events_of(&events, cx)), ["已保存 r404 的 token"]);

        // The token is out of the field again, and the row now offers it to be copied.
        assert_eq!(typed(cx, &page, |page| &page.token), "");
        assert!(shown(window, cx, "copy-token/r404"));
        assert_eq!(says(window, cx, "login/r404").as_deref(), Some("更换"));

        std::fs::remove_dir_all(&home).unwrap();
    }

    #[cfg(unix)]
    #[gpui_kit::test]
    fn a_token_goes_only_once_its_removal_is_confirmed_and_a_cancelled_form_keeps_it(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let home = installation();
        std::fs::write(
            home.join("cargo/credentials.toml"),
            "[registries.r404]\ntoken = \"r404-abcdefgh1234\"\n",
        )
        .unwrap();
        let (window, page, _state, events) = open(cx, &home);
        cx.run_until_parked();

        // A form that is cancelled saves nothing and keeps nothing of what was typed.
        click(window, cx, "login/r404");
        type_into(
            window,
            cx,
            &page,
            |page| &page.token,
            "another-abcdefgh1234",
        );
        click(window, cx, "cancel-token");
        assert!(!shown(window, cx, "save-token"));
        assert_eq!(typed(cx, &page, |page| &page.token), "");
        assert_eq!(
            file(&home, "credentials.toml"),
            "[registries.r404]\ntoken = \"r404-abcdefgh1234\"\n"
        );

        // Removing asks first: nothing goes until the dialog is agreed with.
        click(window, cx, "remove-token/r404");
        cx.run_until_parked();
        assert!(shown(window, cx, "ok"));
        assert_eq!(
            file(&home, "credentials.toml"),
            "[registries.r404]\ntoken = \"r404-abcdefgh1234\"\n"
        );
        click(window, cx, "ok");
        cx.run_until_parked();
        assert_eq!(file(&home, "credentials.toml"), "");
        assert_eq!(notices(&events_of(&events, cx)), ["已移除 r404 的 token"]);
        assert_eq!(says(window, cx, "login/r404").as_deref(), Some("登录"));

        std::fs::remove_dir_all(&home).unwrap();
    }

    #[cfg(unix)]
    #[gpui_kit::test]
    fn a_registry_is_added_from_the_form_with_the_token_typed_for_it(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let home = installation();
        let (window, page, _state, events) = open(cx, &home);
        cx.run_until_parked();
        click(window, cx, "add-registry");
        assert!(shown(window, cx, "save-registry"));

        // Nothing can be added until a name and an index are typed; a name that is taken is
        // refused here, and nothing is written either way.
        click(window, cx, "save-registry");
        assert!(shown(window, cx, "save-registry"));
        assert_eq!(rejected(cx, &page), None);
        type_into(window, cx, &page, |page| &page.name, "r404");
        click(window, cx, "save-registry");
        assert_eq!(rejected(cx, &page), None);
        type_into(
            window,
            cx,
            &page,
            |page| &page.index,
            "sparse+https://acme.example.com/index/",
        );
        click(window, cx, "save-registry");
        assert!(shown(window, cx, "save-registry"));
        assert_eq!(
            rejected(cx, &page).as_deref(),
            Some("registry r404 已经在列表里了")
        );
        assert_eq!(names_in(&home), ["config.toml"]);

        // The configuration says where its index is, and its token is saved.
        type_into(window, cx, &page, |page| &page.name, "acme");
        type_into(window, cx, &page, |page| &page.token, "acme-abcdefgh1234");
        click(window, cx, "save-registry");
        assert!(!shown(window, cx, "save-registry"));
        cx.run_until_parked();
        assert_eq!(
            file(&home, "config.toml"),
            format!(
                "{CONFIG}\n[registries.acme]\nindex = \"sparse+https://acme.example.com/index/\"\n"
            )
        );
        assert_eq!(
            file(&home, "credentials.toml"),
            "[registries.acme]\ntoken = \"acme-abcdefgh1234\"\n"
        );
        assert_eq!(
            names_in(&home),
            ["config.toml", "config.toml.bak", "credentials.toml"]
        );
        assert_eq!(
            notices(&events_of(&events, cx)),
            ["已添加 registry acme，原文件备份为 config.toml.bak，token 已保存"]
        );
        assert!(shown(window, cx, "copy-token/acme"));
        assert!(shown(window, cx, "remove-registry/acme"));
        // Nothing of the token stays behind, and the next form starts empty.
        assert_eq!(typed(cx, &page, |page| &page.token), "");
        click(window, cx, "add-registry");
        assert_eq!(typed(cx, &page, |page| &page.name), "");
        assert_eq!(typed(cx, &page, |page| &page.index), "");

        std::fs::remove_dir_all(&home).unwrap();
    }

    #[cfg(unix)]
    #[gpui_kit::test]
    fn a_registry_is_removed_with_its_token_once_the_dialog_is_agreed_with(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let home = installation();
        std::fs::write(
            home.join("cargo/credentials.toml"),
            "[registries.r404]\ntoken = \"r404-abcdefgh1234\"\n",
        )
        .unwrap();
        let (window, _page, _state, events) = open(cx, &home);
        cx.run_until_parked();

        click(window, cx, "remove-registry/r404");
        cx.run_until_parked();
        assert!(shown(window, cx, "ok"));
        assert_eq!(file(&home, "config.toml"), CONFIG);
        click(window, cx, "ok");
        cx.run_until_parked();

        assert_eq!(
            file(&home, "config.toml"),
            "[source.crates-io]\nreplace-with = 'aliyun'\n[source.aliyun]\nregistry = \"sparse+https://mirrors.aliyun.com/crates.io-index/\"\n"
        );
        assert_eq!(file(&home, "credentials.toml"), "");
        assert_eq!(
            notices(&events_of(&events, cx)),
            ["已移除 registry r404，原文件备份为 config.toml.bak"]
        );
        assert!(!shown(window, cx, "login/r404"));

        std::fs::remove_dir_all(&home).unwrap();
    }
}
