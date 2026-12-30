//! The installed toolchains, each expandable to its components and targets.

use std::collections::BTreeSet;

use gpui_kit::{
    AnyElement, App, Context, Entity, IntoElement, Render, SharedString, Subscription, Window,
    component::{
        ActiveTheme, Disableable as _, Icon, IconName, Sizable as _,
        button::Button,
        collapsible::Collapsible,
        h_flex,
        input::{Input, InputEvent, InputState},
        spinner::Spinner,
        tag::Tag,
        v_flex,
    },
    div,
    prelude::*,
    px,
};

use super::{
    state::{Loadable, RustState},
    widgets::{self, Tone, ellipsis, page, page_body},
};
use crate::core::{Toolchain, ToolchainDetails, Update};
use crate::tr;

pub struct ToolchainsPage {
    state: Entity<RustState>,
    /// The toolchains whose details are expanded.
    expanded: BTreeSet<String>,
    /// The name of the toolchain to install, as typed.
    install: Entity<InputState>,
    /// Why the name typed cannot be installed.
    rejected: Option<String>,
    #[allow(dead_code)]
    subscriptions: Vec<Subscription>,
    /// Subscriptions to the install field, which is rebuilt when the language changes.
    #[allow(dead_code)]
    field_subscriptions: Vec<Subscription>,
}

impl ToolchainsPage {
    pub fn new(state: &Entity<RustState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let install = cx.new(|cx| {
            InputState::new(window, cx).placeholder(tr!("toolchains.install.placeholder"))
        });
        let mut this = Self {
            state: state.clone(),
            expanded: BTreeSet::new(),
            install,
            rejected: None,
            subscriptions: vec![cx.observe(state, |this, _, cx| this.load_expanded(cx))],
            field_subscriptions: Vec::new(),
        };
        this.watch_install(window, cx);
        this
    }

    /// What the install field says as it is typed: a name that was refused is judged again, and
    /// one that is finished is installed.
    fn watch_install(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.field_subscriptions.push(cx.subscribe_in(
            &self.install,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                // A refused name is judged again once it changes.
                InputEvent::Change => {
                    this.rejected = None;
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => this.install(window, cx),
                _ => {}
            },
        ));
    }

    /// Says the field's placeholder in the language the interface speaks now.
    pub fn relabel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        widgets::relabel(
            &mut self.install,
            tr!("toolchains.install.placeholder"),
            window,
            cx,
        );
        // The field is new, so the old subscription is dropped and the new one listened for.
        self.field_subscriptions.clear();
        self.watch_install(window, cx);
    }

    /// Installs the toolchain whose name is typed, or says here why that name is refused.
    fn install(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.install.read(cx).value().to_string();
        let started = self
            .state
            .update(cx, |state, cx| state.install_toolchain(&name, cx));
        if started.is_ok() {
            // The name is being installed; the field is free for the next one.
            self.install
                .update(cx, |input, cx| input.set_value("", window, cx));
        }
        self.rejected = started.err();
        cx.notify();
    }

    fn toggle(&mut self, toolchain: &str, cx: &mut Context<Self>) {
        if !self.expanded.insert(toolchain.to_string()) {
            self.expanded.remove(toolchain);
        }
        self.load_expanded(cx);
    }

    fn set_default(&mut self, toolchain: &str, cx: &mut Context<Self>) {
        self.state
            .update(cx, |state, cx| state.set_default_toolchain(toolchain, cx));
    }

    fn update(&mut self, toolchain: &str, cx: &mut Context<Self>) {
        self.state
            .update(cx, |state, cx| state.update_toolchain(toolchain, cx));
    }

    /// Asks for the details of every expanded toolchain that has none yet, as after a refresh.
    fn load_expanded(&self, cx: &mut Context<Self>) {
        let state = self.state.clone();
        for name in &self.expanded {
            state.update(cx, |state, cx| state.ensure_details(name, cx));
        }
        cx.notify();
    }

    /// The toolchains to list, or the page to show instead of the list.
    fn toolchains<'a>(&self, cx: &'a App) -> Result<&'a [Toolchain], AnyElement> {
        let state = self.state.read(cx);
        let Some(snapshot) = state.snapshot.as_ref() else {
            return Err(widgets::loading(cx));
        };
        // Without rustup there is nothing to list nor to install with: what installs rustup does.
        if snapshot.rustup.is_none() {
            return Err(widgets::install_hint(&snapshot.rustup_program, cx).into_any_element());
        }
        match &snapshot.toolchains {
            Err(message) => Err(widgets::failure(message)),
            Ok(toolchains) if toolchains.toolchains.is_empty() => Err(widgets::empty_state(
                IconName::Cpu,
                tr!("toolchains.none.title"),
                tr!("toolchains.none.body"),
            )
            .into_any_element()),
            Ok(toolchains) => Ok(&toolchains.toolchains),
        }
    }

    /// The toolbar: nothing can be asked of rustup or installed while it is missing.
    fn render_toolbar(
        &self,
        outdated: usize,
        blocked: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        h_flex()
            .flex_shrink_0()
            .w_full()
            .items_center()
            .gap_2()
            .child(
                Button::new("check-updates")
                    .small()
                    .label(tr!("toolchains.check"))
                    .disabled(blocked)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.state
                            .update(cx, |state, cx| state.check_toolchain_updates(cx))
                    })),
            )
            .when(outdated > 0, |this| {
                this.child(
                    Button::new("update-all")
                        .small()
                        .outline()
                        .label(tr!("toolchains.update_all", count = outdated))
                        .disabled(blocked)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state
                                .update(cx, |state, cx| state.update_every_toolchain(cx))
                        })),
                )
            })
            .child(div().flex_1())
            .child(
                Input::new(&self.install)
                    .small()
                    .w(px(300.))
                    .disabled(blocked),
            )
            .child(
                Button::new("install-toolchain")
                    .small()
                    .label(tr!("toolchains.install.label"))
                    .disabled(blocked)
                    .on_click(cx.listener(|this, _, window, cx| this.install(window, cx))),
            )
    }

    fn render_toolchain(
        &self,
        view: Entity<Self>,
        toolchain: &Toolchain,
        details: Option<&Loadable<ToolchainDetails>>,
        busy: bool,
        update: Updating<'_>,
        cx: &App,
    ) -> impl IntoElement {
        let expanded = self.expanded.contains(&toolchain.name);
        let theme = cx.theme();
        let name = SharedString::from(toolchain.name.clone());

        let header = h_flex()
            .w_full()
            .items_center()
            .gap_2()
            // The buttons on the right act on the toolchain whatever its details show, so they
            // sit outside the part of the row that unfolds it.
            .child(
                h_flex()
                    .id(name.clone())
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_3()
                    .p_3()
                    .rounded(theme.radius)
                    .cursor_pointer()
                    .when(!expanded, |this| this.hover(|style| style.bg(theme.accent)))
                    .on_click({
                        let view = view.clone();
                        move |_, _, cx| view.update(cx, |this, cx| this.toggle(name.as_ref(), cx))
                    })
                    .child(
                        Icon::new(if expanded {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .small()
                        .text_color(theme.muted_foreground),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(toolchain.name.clone())
                                    .when(toolchain.is_default, |this| {
                                        this.child(Tag::primary().small().child("default"))
                                    })
                                    .when(!toolchain.overrides.is_empty(), |this| {
                                        this.child(Tag::info().small().outline().child("override"))
                                    }),
                            )
                            .child(
                                ellipsis(toolchain.path.display().to_string())
                                    .text_xs()
                                    .text_color(theme.muted_foreground),
                            ),
                    )
                    .child(match &toolchain.compiler {
                        Some(compiler) => v_flex()
                            .items_end()
                            .flex_shrink_0()
                            .gap_0p5()
                            .child(
                                div()
                                    .font_family(theme.mono_font_family.clone())
                                    .child(compiler.version.release.clone()),
                            )
                            .child(
                                ellipsis(compiler.version.commit_date.clone().unwrap_or_default())
                                    .text_xs()
                                    .text_color(theme.muted_foreground),
                            )
                            .into_any_element(),
                        None => div()
                            .flex_shrink_0()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(tr!("toolchains.no_rustc"))
                            .into_any_element(),
                    }),
            )
            .child(actions(toolchain, busy, update, view));

        let details = match details {
            Some(Loadable::Loaded(details)) => details_block(toolchain, details, cx),
            Some(Loadable::Failed(message)) => v_flex()
                .pl_10()
                .py_2()
                .text_color(theme.danger)
                .child(tr!("toolchains.details.failed", message = message))
                .into_any_element(),
            _ => h_flex()
                .pl_10()
                .py_2()
                .gap_2()
                .text_color(theme.muted_foreground)
                .child(Spinner::new().xsmall())
                .child(tr!("toolchains.details.loading"))
                .into_any_element(),
        };

        Collapsible::new()
            .open(expanded)
            .child(header)
            .content(details)
    }
}

impl Render for ToolchainsPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let cx = &*cx;
        let state = self.state.read(cx);
        let busy = state.job().is_some();
        // A job leaves nothing to click, and neither does a machine without rustup.
        let blocked = busy
            || state
                .snapshot
                .as_ref()
                .is_some_and(|snapshot| snapshot.rustup.is_none());
        let updates = &state.updates;
        let outdated = updates
            .iter()
            .filter(|update| update.version.is_some())
            .count();

        // The toolchain or crate the job is working on, if any.
        let target = state.job().and_then(|job| job.target());
        let list: Vec<AnyElement> = match self.toolchains(cx) {
            Ok(toolchains) => {
                let view = cx.entity();
                toolchains
                    .iter()
                    .map(|toolchain| {
                        let details = state.details.get(&toolchain.name);
                        let update = match (state.update_for(&toolchain.name), target) {
                            // While it is being updated, there is nothing left to offer.
                            (_, Some(target)) if target == toolchain.name => Updating::Running,
                            (Some(version), _) => Updating::Available(version),
                            (None, _) => Updating::Current,
                        };
                        self.render_toolchain(view.clone(), toolchain, details, busy, update, cx)
                            .into_any_element()
                    })
                    .collect()
            }
            // The toolbar stays: a toolchain can be installed where there is none yet.
            Err(blank) => vec![blank],
        };

        page("toolchains")
            .child(
                page_body()
                    .gap_3()
                    .child(self.render_toolbar(outdated, blocked, cx))
                    .children(updates_note(updates, cx))
                    .when_some(self.rejected.as_deref(), |this, message| {
                        this.child(refused(message, cx))
                    })
                    .children(list),
            )
            .into_any_element()
    }
}

/// What a toolchain's row says about bringing it up to date.
enum Updating<'a> {
    /// Nothing to offer: the last check found it current, or never looked.
    Current,
    /// The version an update would bring.
    Available(&'a str),
    /// Being updated right now.
    Running,
}

/// What can be done to an installed toolchain from its row.
fn actions(
    toolchain: &Toolchain,
    busy: bool,
    update: Updating<'_>,
    view: Entity<ToolchainsPage>,
) -> impl IntoElement {
    // As wide as the two buttons it can hold, so that every version sits in the same column.
    let mut row = h_flex()
        .flex_shrink_0()
        .w(px(140.))
        .items_center()
        .justify_end()
        .gap_2();
    if !toolchain.is_default {
        let target = toolchain.name.clone();
        row = row.child(
            Button::new(format!("set-default/{}", toolchain.name))
                .small()
                .outline()
                .label(tr!("toolchains.set_default"))
                .disabled(busy)
                .on_click({
                    let view = view.clone();
                    move |_, _, cx| view.update(cx, |this, cx| this.set_default(&target, cx))
                }),
        );
    }
    match update {
        Updating::Running => {
            row = row.child(
                h_flex()
                    .items_center()
                    .gap_1()
                    .child(Spinner::new().xsmall())
                    .child(Tag::info().small().child(tr!("toolchains.updating"))),
            )
        }
        Updating::Available(version) => {
            let target = toolchain.name.clone();
            row = row.child(
                Button::new(format!("update/{}", toolchain.name))
                    .small()
                    .outline()
                    .label(tr!("toolchains.update"))
                    .tooltip(tr!("toolchains.update_to", version = version))
                    .disabled(busy)
                    .on_click(move |_, _, cx| view.update(cx, |this, cx| this.update(&target, cx))),
            );
        }
        Updating::Current => {}
    }
    row
}

/// What the last check found; nothing before one was made.
fn updates_note(updates: &[Update], cx: &App) -> Option<AnyElement> {
    if updates.is_empty() {
        return None;
    }
    let newer: Vec<String> = updates
        .iter()
        .filter_map(|update| {
            update
                .version
                .as_ref()
                .map(|version| format!("{} → {version}", update.toolchain))
        })
        .collect();
    let text = if newer.is_empty() {
        tr!("toolchains.updates.current")
    } else {
        tr!(
            "toolchains.updates.available",
            list = newer.join(&tr!("common.list_separator"))
        )
    };
    Some(widgets::note(
        Icon::new(IconName::Info).small(),
        Tone::Muted,
        text,
        cx,
    ))
}

/// Why the name typed cannot be installed.
fn refused(message: &str, cx: &App) -> impl IntoElement {
    widgets::note(
        Icon::new(IconName::CircleAlert).small(),
        Tone::Danger,
        message,
        cx,
    )
}

fn details_block(toolchain: &Toolchain, details: &ToolchainDetails, cx: &App) -> AnyElement {
    let overrides: Vec<String> = toolchain
        .overrides
        .iter()
        .map(|directory| directory.display().to_string())
        .collect();
    v_flex()
        .w_full()
        .pl_10()
        .pr_3()
        .pb_3()
        .gap_3()
        .child(tag_list(
            tr!("toolchains.components"),
            &details.components,
            cx,
        ))
        .child(tag_list(tr!("toolchains.targets"), &details.targets, cx))
        .when(!overrides.is_empty(), |this| {
            this.child(tag_list(tr!("toolchains.overrides"), &overrides, cx))
        })
        .into_any_element()
}

fn tag_list(label: impl Into<SharedString>, items: &[String], cx: &App) -> AnyElement {
    let theme = cx.theme();
    let items = if items.is_empty() {
        div()
            .text_sm()
            .text_color(theme.muted_foreground)
            .child(tr!("common.none"))
            .into_any_element()
    } else {
        div()
            .flex()
            .flex_wrap()
            .gap_1()
            .children(items.iter().map(|item| {
                Tag::secondary()
                    .outline()
                    .font_family(theme.mono_font_family.clone())
                    .child(item.clone())
            }))
            .into_any_element()
    };
    v_flex()
        .gap_1p5()
        .child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(label.into()),
        )
        .child(items)
        .into_any_element()
}
