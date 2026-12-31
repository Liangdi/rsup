//! The crates installed with `cargo install`, and which of them have a newer version.

use std::collections::{BTreeMap, BTreeSet};

use gpui_kit::{
    AnyElement, App, Context, Entity, FontWeight, IntoElement, Pixels, Render, SharedString,
    Subscription, Window,
    component::{
        ActiveTheme, Disableable as _, Icon, IconName, Sizable as _, Theme, WindowExt,
        button::{Button, ButtonVariant, ButtonVariants as _},
        checkbox::Checkbox,
        h_flex,
        spinner::Spinner,
        table::{Column, DataTable, TableDelegate, TableState},
        tag::Tag,
        v_flex,
    },
    div,
    prelude::*,
    px,
};

use super::{
    state::{Loadable, RustState},
    widgets::{self, Tone, ellipsis},
};
use crate::core::{CrateSource, CrateUpdates, InstalledCrate};
use crate::tr;

pub struct CratesPage {
    state: Entity<RustState>,
    table: Entity<TableState<CratesDelegate>>,
    /// The crates picked in the table, to be brought up to date together.
    picked: BTreeSet<String>,
    /// Whether only the crates the last check found a newer version for are in the table.
    only_outdated: bool,
    #[allow(dead_code)]
    subscription: Subscription,
}

impl CratesPage {
    pub fn new(state: &Entity<RustState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let page = cx.entity();
        let mut this = Self {
            state: state.clone(),
            table: cx.new(|cx| {
                // The page decides how wide every column is, so they are not dragged either.
                TableState::new(CratesDelegate::empty(page), window, cx)
                    .row_selectable(false)
                    .col_movable(false)
                    .col_resizable(false)
            }),
            picked: BTreeSet::new(),
            only_outdated: false,
            subscription: cx.observe(state, |this, _, cx| this.sync_rows(cx)),
        };
        this.sync_rows(cx);
        this
    }

    /// Asks before a crate is removed, since the commands it installed go with it.
    fn confirm_uninstall(
        &mut self,
        krate: InstalledCrate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let title = tr!(
            "crates.uninstall.title",
            name = krate.name,
            version = krate.version
        );
        let description = if krate.bins.is_empty() {
            tr!("crates.uninstall.record_only", name = krate.name)
        } else {
            tr!(
                "crates.uninstall.with_bins",
                name = krate.name,
                bins = krate.bins.join(&tr!("common.enumeration_separator"))
            )
        };
        let owner = self.state.clone();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let name = krate.name.clone();
            let state = owner.clone();
            alert
                .confirm()
                .title(title.clone())
                .description(description.clone())
                .ok_text(tr!("crates.uninstall.label"))
                .ok_variant(ButtonVariant::Danger)
                .cancel_text(tr!("common.cancel"))
                .on_ok(move |_, _, cx| {
                    state.update(cx, |state, cx| state.uninstall(&name, cx));
                    true
                })
        });
    }

    /// Copies the installed crates that match the search into the table.
    fn sync_rows(&mut self, cx: &mut Context<Self>) {
        let state = self.state.read(cx);
        let crates = state
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.crates.as_ref().ok());
        // A crate name that is installed only once is picked by its name; one installed more
        // than once, at another version or from another source, by its whole identity.
        let counts = name_counts(crates.into_iter().flatten());
        // A picked crate that has nothing left to be updated to, or is gone, is no longer picked.
        // While the registries are asked again, what they said last still stands.
        if crates.is_some() && matches!(state.crate_updates, Some(Loadable::Loaded(_))) {
            let outdated: BTreeSet<String> = state
                .outdated_crates()
                .map(|(krate, _)| key_of(krate, &counts))
                .collect();
            self.picked.retain(|key| outdated.contains(key));
        }
        let source_width = self.table.read(cx).delegate().source_width;
        let delegate = CratesDelegate {
            page: cx.entity(),
            busy: state.job().is_some(),
            updating: state.job().and_then(|job| job.target().map(str::to_string)),
            picked: self.picked.clone(),
            rows: {
                let mut rows: Vec<Row> = crates
                    .into_iter()
                    .flatten()
                    .filter(|krate| krate.matches(&state.query))
                    .filter_map(|krate| {
                        let latest = state
                            .crate_update(krate)
                            .map(|update| update.latest.clone());
                        // Only the crates with a newer version, once that is asked for.
                        (!self.only_outdated || latest.is_some()).then(|| Row {
                            key: key_of(krate, &counts),
                            latest,
                            krate: krate.clone(),
                        })
                    })
                    .collect();
                // What a check found goes first, so that the crates that can be updated are seen
                // before the ones that are up to date.
                rows.sort_by_key(|row| row.latest.is_none());
                rows
            },
            total: crates.map_or(0, |crates| crates.len()),
            query: state.query.trim().to_string(),
            loading: state.snapshot.is_none(),
            source_width,
            only_outdated: self.only_outdated,
            checked: matches!(state.crate_updates, Some(Loadable::Loaded(_))),
            checking: matches!(state.crate_updates, Some(Loadable::Loading)),
        };
        self.table.update(cx, |table, cx| {
            *table.delegate_mut() = delegate;
            table.refresh(cx);
            cx.notify();
        });
    }

    /// Gives the 来源 column the width the other columns leave in a table `width` wide, rounded
    /// down so the columns never overflow into a horizontal scrollbar.
    ///
    /// Returns whether that changed the column.
    fn fit_source_column(&mut self, width: Pixels, cx: &mut Context<Self>) -> bool {
        // The table draws a border of a pixel on each side, inside the width it is measured at.
        let width = (f32::from(width) - FIXED_WIDTHS - 2.).floor();
        self.table.update(cx, |table, cx| {
            if width == table.delegate().source_width {
                return false;
            }
            table.delegate_mut().source_width = width;
            table.refresh(cx);
            cx.notify();
            true
        })
    }

    /// Asks the registries which installed crates have a newer version.
    fn check(&mut self, cx: &mut Context<Self>) {
        self.state
            .update(cx, |state, cx| state.check_crate_updates(cx));
    }

    /// Leaves only the crates with a newer version in the table, or brings them all back.
    fn toggle_only_outdated(&mut self, only: bool, cx: &mut Context<Self>) {
        self.only_outdated = only;
        self.sync_rows(cx);
        cx.notify();
    }

    /// Picks `key` to be brought up to date together with the other picked crates, or unpicks it.
    fn toggle_pick(&mut self, key: &str, cx: &mut Context<Self>) {
        if !self.picked.insert(key.to_string()) {
            self.picked.remove(key);
        }
        self.sync_rows(cx);
    }

    /// Picks every crate with a newer version that the search leaves in the table, or unpicks
    /// them all once they all are.
    fn toggle_every_shown(&mut self, cx: &mut Context<Self>) {
        let shown: Vec<String> = self
            .table
            .read(cx)
            .delegate()
            .outdated()
            .map(str::to_string)
            .collect();
        if shown.iter().all(|name| self.picked.contains(name)) {
            self.picked.retain(|name| !shown.contains(name));
        } else {
            self.picked.extend(shown);
        }
        self.sync_rows(cx);
    }

    /// Brings the crate called `key` up to date, as the last check said it could be.
    fn update(&mut self, key: &str, cx: &mut Context<Self>) {
        let only = [key.to_string()];
        self.state
            .update(cx, |state, cx| state.update_crates(Some(&only), cx));
    }

    /// Brings up to date the crates picked in the table.
    fn update_picked(&mut self, cx: &mut Context<Self>) {
        let picked: Vec<String> = self.picked.iter().cloned().collect();
        self.state
            .update(cx, |state, cx| state.update_crates(Some(&picked), cx));
    }

    /// Brings every crate with a newer version up to date.
    fn update_all(&mut self, cx: &mut Context<Self>) {
        self.state
            .update(cx, |state, cx| state.update_crates(None, cx));
    }
}

/// The column of the checkboxes that pick crates to be brought up to date together.
const PICK_WIDTH: f32 = 36.;
const NAME_WIDTH: f32 = 180.;
const VERSION_WIDTH: f32 = 160.;
const BINS_WIDTH: f32 = 220.;
const ACTIONS_WIDTH: f32 = 150.;
/// Everything but the 来源 column, which takes the rest of the table.
const FIXED_WIDTHS: f32 = PICK_WIDTH + NAME_WIDTH + VERSION_WIDTH + BINS_WIDTH + ACTIONS_WIDTH;
const MIN_SOURCE_WIDTH: f32 = 120.;

impl Render for CratesPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let cx = &*cx;
        let state = self.state.read(cx);
        let Some(snapshot) = &state.snapshot else {
            return widgets::loading(cx);
        };
        if let Err(message) = &snapshot.crates {
            return widgets::failure(message);
        }

        let table = self.table.read(cx);
        let total = table.delegate().total;
        let matched = table.delegate().rows.len();
        let filtering = !table.delegate().query.is_empty();
        let only_outdated = self.only_outdated;
        let view = cx.entity();

        v_flex()
            .size_full()
            .child(toolbar(state, self.picked.len(), only_outdated, cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    // Whenever the table is laid out, the 来源 column is fitted to how wide it is.
                    .on_children_prepainted(move |children, window, cx| {
                        if let Some(width) = children.first().map(|bounds| bounds.size.width) {
                            // The table is already laid out for this frame, so ask for another,
                            // in which its re-render shows the new width.
                            if view.update(cx, |this, cx| this.fit_source_column(width, cx)) {
                                window.request_animation_frame();
                            }
                        }
                    })
                    .child(DataTable::new(&self.table).stripe(true)),
            )
            .child(
                h_flex()
                    .flex_shrink_0()
                    .gap_3()
                    .px_4()
                    .py_2()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(tr!("crates.total", count = total))
                    .when(filtering || only_outdated, |this| {
                        let shown = match (filtering, only_outdated) {
                            (true, true) => tr!("crates.shown.matched_outdated", count = matched),
                            (true, false) => tr!("crates.shown.matched", count = matched),
                            _ => tr!("crates.shown.outdated", count = matched),
                        };
                        this.child(shown)
                    }),
            )
            .into_any_element()
    }
}

/// The buttons above the table, with what the last check of the registries found beside them.
fn toolbar(
    state: &RustState,
    picked: usize,
    only_outdated: bool,
    cx: &Context<CratesPage>,
) -> impl IntoElement {
    let view = cx.entity();
    let busy = state.job().is_some();
    let outdated = state.outdated_crates().count();
    let checking = matches!(state.crate_updates, Some(Loadable::Loading));
    // Which crates can be updated is only known once the registries were asked.
    let checked = matches!(state.crate_updates, Some(Loadable::Loaded(_)));
    let mut lines: Vec<AnyElement> = Vec::new();
    match &state.crate_updates {
        None => {}
        Some(Loadable::Loading) => lines.push(widgets::note(
            Spinner::new().xsmall(),
            Tone::Muted,
            tr!("project.check.loading"),
            cx,
        )),
        Some(Loadable::Failed(message)) => lines.push(widgets::note(
            Icon::new(IconName::CircleAlert).small(),
            Tone::Danger,
            tr!("project.check.failed", message = message),
            cx,
        )),
        Some(Loadable::Loaded(found)) => lines.extend(check_notes(found, outdated, cx)),
    }
    let mut lines = lines.into_iter();
    let first = lines.next().unwrap_or_else(|| div().into_any_element());

    v_flex()
        .flex_shrink_0()
        .gap_2()
        .px_4()
        .pt_3()
        .pb_2()
        .child(
            h_flex()
                .w_full()
                .items_start()
                .gap_2()
                .child(
                    Button::new("check-crate-updates")
                        .small()
                        .label(tr!("project.check.label"))
                        .loading(checking)
                        .tooltip(tr!("project.check.tip"))
                        .on_click({
                            let view = view.clone();
                            move |_, _, cx| view.update(cx, |this, cx| this.check(cx))
                        }),
                )
                .when(picked > 0, |this| {
                    this.child(
                        Button::new("update-picked")
                            .small()
                            .label(tr!("project.picked.update", count = picked))
                            .disabled(busy)
                            .tooltip(tr!("crates.picked.tip"))
                            .on_click(cx.listener(|this, _, _, cx| this.update_picked(cx))),
                    )
                })
                .when(outdated > 0, |this| {
                    this.child(
                        Button::new("update-crates")
                            .small()
                            .outline()
                            .label(tr!("toolchains.update_all", count = outdated))
                            .disabled(busy)
                            .tooltip(tr!("crates.update_all.tip"))
                            .on_click(move |_, _, cx| {
                                view.update(cx, |this, cx| this.update_all(cx))
                            }),
                    )
                })
                .child({
                    let page = cx.entity();
                    h_flex().h(px(24.)).items_center().child(
                        Checkbox::new("only-outdated")
                            .small()
                            .label(tr!("crates.only_outdated.label"))
                            .checked(only_outdated)
                            .disabled(!checked)
                            .tooltip(if checked {
                                tr!("crates.only_outdated.tip")
                            } else {
                                tr!("project.only_outdated.unknown")
                            })
                            .on_click(move |only: &bool, _, cx| {
                                let only = *only;
                                page.update(cx, |this, cx| this.toggle_only_outdated(only, cx))
                            }),
                    )
                })
                .child(div().flex_1().min_w_0().child(first)),
        )
        .children(lines)
}

/// What a check of the registries found, in as many lines as it takes: what is to be updated,
/// and what could not be found out.
fn check_notes(found: &CrateUpdates, outdated: usize, cx: &App) -> Vec<AnyElement> {
    let mut lines = Vec::new();
    // The crates that were asked about and answered: the ones that could not be asked are said
    // below, and are not among the ones that are up to date.
    let answered = found.answered;
    if answered > 0 {
        let text = if outdated == 0 {
            tr!("crates.checked.all_current", count = answered)
        } else {
            tr!("crates.checked.outdated", count = outdated)
        };
        // A crate from git or a local directory has no registry to be asked about.
        let text = match found.skipped {
            0 => text,
            skipped => format!("{text}{}", tr!("crates.checked.skipped", count = skipped)),
        };
        lines.push(widgets::note(
            Icon::new(IconName::Info).small(),
            Tone::Muted,
            text,
            cx,
        ));
    } else if found.failed.is_empty() {
        lines.push(widgets::note(
            Icon::new(IconName::Info).small(),
            Tone::Muted,
            tr!("crates.checked.nothing"),
            cx,
        ));
    }
    if !found.failed.is_empty() {
        let crates = found
            .failed
            .iter()
            .map(|(name, reason)| tr!("project.check.reason", name = name, reason = reason))
            .collect::<Vec<_>>()
            .join(&tr!("common.enumeration_separator"));
        lines.push(widgets::note(
            Icon::new(IconName::CircleAlert).small(),
            Tone::Danger,
            tr!("project.checked.failed", names = crates),
            cx,
        ));
    }
    lines
}

/// A crate as a row of the table shows it.
struct Row {
    /// What picks this crate: its name, or its whole identity when the name is installed more
    /// than once.
    key: String,
    krate: InstalledCrate,
    /// The version the last check found for it, while it still has the version it had then.
    latest: Option<String>,
}

/// How many entries of the install record carry each crate name.
fn name_counts<'a>(crates: impl Iterator<Item = &'a InstalledCrate>) -> BTreeMap<&'a str, usize> {
    let mut counts = BTreeMap::new();
    for krate in crates {
        *counts.entry(krate.name.as_str()).or_insert(0usize) += 1;
    }
    counts
}

/// What picks `krate`: its name while no other entry carries that name, else its identity.
fn key_of(krate: &InstalledCrate, counts: &BTreeMap<&str, usize>) -> String {
    if counts.get(krate.name.as_str()).copied().unwrap_or(0) > 1 {
        krate.id()
    } else {
        krate.name.clone()
    }
}

/// What the table shows: the crates matching the search, and how many are installed in all.
struct CratesDelegate {
    rows: Vec<Row>,
    total: usize,
    query: String,
    loading: bool,
    /// How wide the page is, minus the fixed columns; the 来源 column is laid out to it.
    source_width: f32,
    /// Where a row's buttons lead.
    page: Entity<CratesPage>,
    /// Whether a command is changing the installation, during which none is started.
    busy: bool,
    /// The crate the command that runs is updating, if any.
    updating: Option<String>,
    /// The crates picked to be brought up to date together.
    picked: BTreeSet<String>,
    /// Whether only the crates with a newer version are in the rows.
    only_outdated: bool,
    /// Whether the registries were asked, so that it is known which crates can be updated.
    checked: bool,
    /// Whether they are being asked right now.
    checking: bool,
}

impl CratesDelegate {
    fn empty(page: Entity<CratesPage>) -> Self {
        Self {
            rows: Vec::new(),
            total: 0,
            query: String::new(),
            loading: true,
            source_width: 0.,
            page,
            busy: false,
            updating: None,
            picked: BTreeSet::new(),
            only_outdated: false,
            checked: false,
            checking: false,
        }
    }

    /// The crates with a newer version among the rows shown.
    fn outdated(&self) -> impl Iterator<Item = &str> + '_ {
        self.rows
            .iter()
            .filter(|row| row.latest.is_some())
            .map(|row| row.key.as_str())
    }
}

impl TableDelegate for CratesDelegate {
    fn columns_count(&self, _: &App) -> usize {
        6
    }

    fn rows_count(&self, _: &App) -> usize {
        self.rows.len()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        match col_ix {
            0 => Column::new("pick", "")
                .width(px(PICK_WIDTH))
                .selectable(false),
            1 => Column::new("name", tr!("project.column.name")).width(px(NAME_WIDTH)),
            2 => Column::new("version", tr!("project.column.version")).width(px(VERSION_WIDTH)),
            3 => Column::new("bins", tr!("crates.column.bins")).width(px(BINS_WIDTH)),
            4 => Column::new("source", tr!("project.column.origin"))
                .width(px(self.source_width.max(MIN_SOURCE_WIDTH))),
            _ => Column::new("actions", tr!("project.column.actions")).width(px(ACTIONS_WIDTH)),
        }
    }

    /// The head of the pick column picks, or unpicks, every crate shown that has a newer version.
    fn render_th(
        &mut self,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        if col_ix != 0 {
            return div()
                .w_full()
                .child(self.column(col_ix, cx).name)
                .into_any_element();
        }
        let shown = self.outdated().count();
        let picked = self
            .outdated()
            .filter(|key| self.picked.contains(*key))
            .count();
        let page = self.page.clone();
        Checkbox::new("pick-shown")
            .checked(picked > 0 && picked == shown)
            .indeterminate(picked > 0 && picked < shown)
            .disabled(self.busy || shown == 0)
            .tooltip(tr!("crates.pick.all.tip"))
            .on_click(move |_, _, cx| page.update(cx, |this, cx| this.toggle_every_shown(cx)))
            .into_any_element()
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let Some(row) = self.rows.get(row_ix) else {
            return div().into_any_element();
        };
        let krate = &row.krate;
        let theme = cx.theme();
        match col_ix {
            0 => pick_cell(row, self.picked.contains(&row.key), self.busy, &self.page),
            1 => div()
                .font_weight(FontWeight::MEDIUM)
                .child(krate.name.clone())
                .into_any_element(),
            2 => version(&krate.version, row.latest.as_deref(), theme),
            3 => ellipsis(krate.bins.join(", "))
                .text_color(theme.muted_foreground)
                .into_any_element(),
            4 => source_cell(&krate.source, theme),
            _ => {
                let (page, busy) = (self.page.clone(), self.busy);
                let updater = page.clone();
                let krate = krate.clone();
                let name = krate.name.clone();
                let key = row.key.clone();
                let latest = row.latest.clone();
                let updating = self.updating.as_deref() == Some(name.as_str());
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap_1()
                    .pr_2()
                    .when_some(latest, |this, latest| {
                        if updating {
                            this.child(Spinner::new().xsmall())
                                .child(Tag::info().small().child(tr!("common.updating")))
                        } else {
                            this.child(
                                Button::new(format!("update/{}", krate.name))
                                    .small()
                                    .outline()
                                    .label(tr!("common.update"))
                                    .tooltip(tr!("toolchains.update_to", version = latest))
                                    .disabled(busy)
                                    .on_click(move |_, _, cx| {
                                        updater.update(cx, |this, cx| this.update(&key, cx))
                                    }),
                            )
                        }
                    })
                    .child(
                        Button::new(format!("uninstall/{}", krate.name))
                            .small()
                            .outline()
                            .danger()
                            .label(tr!("crates.uninstall.label"))
                            .disabled(busy)
                            .on_click(move |_, window, cx| {
                                page.update(cx, |this, cx| {
                                    this.confirm_uninstall(krate.clone(), window, cx)
                                })
                            }),
                    )
                    .into_any_element()
            }
        }
    }

    fn cell_label(&self, row_ix: usize, col_ix: usize, _: &App) -> Option<SharedString> {
        let row = self.rows.get(row_ix)?;
        let krate = &row.krate;
        Some(
            match col_ix {
                0 => match (row.latest.is_some(), self.picked.contains(&row.key)) {
                    (true, true) => tr!("project.picked.cell"),
                    _ => String::new(),
                },
                1 => krate.name.clone(),
                2 => row.latest.as_ref().map_or_else(
                    || krate.version.clone(),
                    |latest| format!("{} → {latest}", krate.version),
                ),
                3 => krate.bins.join(", "),
                4 => match krate.source.location() {
                    Some(location) => format!("{} {location}", krate.source.kind()),
                    None => krate.source.kind().to_string(),
                },
                _ => match &row.latest {
                    Some(_) => format!(
                        "{}{}{}",
                        tr!("common.update"),
                        tr!("common.enumeration_separator"),
                        tr!("crates.uninstall.label")
                    ),
                    None => tr!("crates.uninstall.label"),
                },
            }
            .into(),
        )
    }

    fn render_empty(
        &mut self,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        // Asking for only the crates with a newer version leaves a reason of its own for the
        // table to be empty.
        if self.only_outdated {
            if self.checking {
                return widgets::empty_state(
                    IconName::RefreshCw,
                    tr!("project.empty.checking.title"),
                    tr!("project.empty.checking.body"),
                );
            }
            if !self.checked {
                return widgets::empty_state(
                    IconName::RefreshCw,
                    tr!("project.empty.unchecked.title"),
                    tr!("crates.empty.unchecked.body"),
                );
            }
            return if self.query.is_empty() {
                widgets::empty_state(
                    IconName::CircleCheck,
                    tr!("crates.empty.current.title"),
                    tr!("crates.empty.current.body"),
                )
            } else {
                widgets::empty_state(
                    IconName::CircleCheck,
                    tr!("crates.empty.matched_outdated.title"),
                    tr!("crates.empty.matched_outdated.body", query = self.query),
                )
            };
        }
        if self.query.is_empty() {
            widgets::empty_state(
                IconName::SquareTerminal,
                tr!("crates.empty.none.title"),
                tr!("crates.empty.none.body"),
            )
        } else {
            widgets::empty_state(
                IconName::Search,
                tr!("crates.empty.matched.title"),
                tr!("crates.empty.matched.body", query = self.query),
            )
        }
    }

    fn loading(&self, _: &App) -> bool {
        self.loading
    }
}

/// The checkbox that picks a crate to be brought up to date with the others picked. A crate with
/// no newer version to go to has none.
fn pick_cell(row: &Row, picked: bool, busy: bool, page: &Entity<CratesPage>) -> AnyElement {
    if row.latest.is_none() {
        return div().into_any_element();
    }
    let page = page.clone();
    let name = row.krate.name.clone();
    let key = row.key.clone();
    Checkbox::new(format!("pick/{}", key))
        .checked(picked)
        .disabled(busy)
        .accessibility_label(tr!("project.pick.label", name = name))
        .on_click(move |_, _, cx| page.update(cx, |this, cx| this.toggle_pick(&key, cx)))
        .into_any_element()
}

/// The installed version, and where an update would take it.
fn version(installed: &str, latest: Option<&str>, theme: &Theme) -> AnyElement {
    let Some(latest) = latest else {
        return div()
            .text_color(theme.muted_foreground)
            .child(installed.to_string())
            .into_any_element();
    };
    h_flex()
        .items_center()
        .gap_1()
        .child(
            div()
                .text_color(theme.muted_foreground)
                .child(installed.to_string()),
        )
        .child(
            Icon::new(IconName::ArrowRight)
                .xsmall()
                .text_color(theme.success),
        )
        .child(
            div()
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.success)
                .child(latest.to_string()),
        )
        .into_any_element()
}

/// A tag naming the kind of source, followed by where it lives.
fn source_cell(source: &CrateSource, theme: &Theme) -> AnyElement {
    let tag = match source {
        CrateSource::Git(_) => Tag::info(),
        CrateSource::Path(_) => Tag::warning(),
        _ => Tag::secondary(),
    };
    h_flex()
        .w_full()
        .items_center()
        .gap_2()
        .child(tag.outline().small().child(source.kind()))
        .when_some(source.location(), |this, location| {
            this.child(ellipsis(location).text_color(theme.muted_foreground))
        })
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use gpui_kit::{AnyWindowHandle, Entity, TestAppContext, px, size, test::TestWindowExt};

    use super::*;
    use crate::core::CrateUpdate;
    use crate::ui::test_support::{fake_installation, open_window, snapshot_of};

    /// How wide the page is beside the sidebar in the window as it opens.
    const PAGE_WIDTH: f32 = 904.;

    /// The page of an installation of ripgrep, just and starship, the first two with a newer
    /// version, in a window of its own.
    #[cfg(unix)]
    fn open(
        cx: &mut TestAppContext,
    ) -> (
        AnyWindowHandle,
        Entity<CratesPage>,
        Entity<RustState>,
        std::path::PathBuf,
    ) {
        let home = fake_installation();
        let state = cx.update(|cx| {
            cx.new(|_| {
                let mut state = RustState::with_log(Vec::new());
                state.snapshot = Some(snapshot_of(
                    &home,
                    &[
                        ("ripgrep", "14.1.0"),
                        ("just", "1.5.11"),
                        ("starship", "1.20.0"),
                    ],
                ));
                state.crate_updates = Some(Loadable::Loaded(CrateUpdates {
                    updates: vec![
                        CrateUpdate {
                            name: "ripgrep".into(),
                            installed: "14.1.0".into(),
                            latest: "16.0.0".into(),
                            source: crate::core::CrateSource::Registry(
                                "https://index.crates.io/".into(),
                            ),
                        },
                        CrateUpdate {
                            name: "just".into(),
                            installed: "1.5.11".into(),
                            latest: "1.59.0".into(),
                            source: crate::core::CrateSource::Registry(
                                "https://index.crates.io/".into(),
                            ),
                        },
                    ],
                    ..Default::default()
                }));
                state
            })
        });
        let (window, page) = open_window(cx, size(px(PAGE_WIDTH), px(640.)), |window, cx| {
            cx.new(|cx| CratesPage::new(&state, window, cx))
        });
        (window, page, state, home)
    }

    /// What the page shows when it was last brought up to date.
    fn installation_with(ripgrep: &str, home: &Path) -> crate::core::Snapshot {
        snapshot_of(
            home,
            &[
                ("ripgrep", ripgrep),
                ("just", "1.5.11"),
                ("starship", "1.20.0"),
            ],
        )
    }

    /// The crates picked, by name.
    fn picked(page: &Entity<CratesPage>, cx: &mut TestAppContext) -> Vec<String> {
        cx.update(|cx| page.read(cx).picked.iter().cloned().collect())
    }

    /// The crates the table shows, by name, in the order it shows them.
    fn rows(page: &Entity<CratesPage>, cx: &mut TestAppContext) -> Vec<String> {
        cx.update(|cx| {
            page.read(cx)
                .table
                .read(cx)
                .delegate()
                .rows
                .iter()
                .map(|row| row.krate.name.clone())
                .collect()
        })
    }

    /// What the table shows once it has settled: what the button that updates the picked crates
    /// says, when there is one, and whether the head of the pick column is checked, in between,
    /// and disabled.
    fn shown(window: AnyWindowHandle, cx: &mut TestAppContext) -> (Option<String>, [bool; 3]) {
        window
            .update(cx, |_, window, cx| {
                // The first frame fits the last column; the next ones draw the table as fitted.
                for _ in 0..3 {
                    window.render_frame(cx);
                }
                let button = window
                    .try_find("update-picked")
                    .map(|found| found.label().unwrap_or_default().to_string());
                let head = window.find("pick-shown");
                (
                    button,
                    [
                        head.checked() == Some(true),
                        head.indeterminate() == Some(true),
                        head.disabled() == Some(true),
                    ],
                )
            })
            .unwrap()
    }

    fn click(window: AnyWindowHandle, cx: &mut TestAppContext, id: &'static str) {
        window
            .update(cx, |_, window, cx| window.click(id, cx))
            .unwrap();
    }

    #[gpui_kit::test]
    #[cfg(unix)]
    fn crates_are_picked_to_be_updated_together_and_the_button_counts_them(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let (window, page, state, home) = open(cx);
        cx.run_until_parked();

        // Nothing is picked, and starship, which has no newer version, cannot be.
        assert_eq!(picked(&page, cx), Vec::<String>::new());
        assert_eq!(shown(window, cx), (None, [false, false, false]));
        window
            .update(cx, |_, window, _| {
                assert!(window.try_find("pick/starship").is_none());
                assert_eq!(window.find("pick/ripgrep").checked(), Some(false));
            })
            .unwrap();

        // Picking one leaves the head in between checked and not.
        click(window, cx, "pick/ripgrep");
        assert_eq!(picked(&page, cx), ["ripgrep"]);
        assert_eq!(
            shown(window, cx),
            (Some("更新所选（1）".into()), [false, true, false])
        );
        window
            .update(cx, |_, window, _| {
                assert_eq!(window.find("pick/ripgrep").checked(), Some(true));
                assert_eq!(window.find("pick/just").checked(), Some(false));
            })
            .unwrap();

        // The head picks the rest.
        click(window, cx, "pick-shown");
        assert_eq!(picked(&page, cx), ["just", "ripgrep"]);
        assert_eq!(
            shown(window, cx),
            (Some("更新所选（2）".into()), [true, false, false])
        );

        // A pick outlasts the search that hides its crate, which leaves the head nothing to act on.
        state.update(cx, |state, cx| state.set_query("star".into(), cx));
        assert_eq!(
            shown(window, cx),
            (Some("更新所选（2）".into()), [false, false, true])
        );
        window
            .update(cx, |_, window, _| {
                assert!(window.try_find("pick/ripgrep").is_none())
            })
            .unwrap();
        state.update(cx, |state, cx| state.set_query(String::new(), cx));
        assert_eq!(
            shown(window, cx),
            (Some("更新所选（2）".into()), [true, false, false])
        );

        // ripgrep is brought up to date by another hand: nothing is left to pick it for.
        state.update(cx, |state, cx| {
            state.snapshot = Some(installation_with("16.0.0", &home));
            cx.notify();
        });
        assert_eq!(picked(&page, cx), ["just"]);
        assert_eq!(
            shown(window, cx),
            (Some("更新所选（1）".into()), [true, false, false])
        );

        // The head unpicks what it picked.
        click(window, cx, "pick-shown");
        assert_eq!(picked(&page, cx), Vec::<String>::new());
        assert_eq!(shown(window, cx), (None, [false, false, false]));

        // The button brings up to date the crates picked, and none can be picked while they are.
        state.update(cx, |state, cx| {
            state.snapshot = Some(installation_with("14.1.0", &home));
            cx.notify();
        });
        click(window, cx, "pick-shown");
        assert_eq!(picked(&page, cx), ["just", "ripgrep"]);
        click(window, cx, "update-picked");
        assert_eq!(
            cx.update(|cx| {
                state
                    .read(cx)
                    .job()
                    .map(|job| (job.title(), job.target().map(str::to_string)))
            }),
            Some((
                "正在更新全局包 ripgrep（1/2）".into(),
                Some("ripgrep".into())
            ))
        );
        window
            .update(cx, |_, window, cx| {
                for _ in 0..3 {
                    window.render_frame(cx);
                }
                assert_eq!(window.find("pick/ripgrep").disabled(), Some(true));
                assert_eq!(window.find("pick-shown").disabled(), Some(true));
                assert_eq!(window.find("update-picked").disabled(), Some(true));
            })
            .unwrap();

        std::fs::remove_dir_all(&home).expect("to remove the fake toolchain");
    }

    #[cfg(unix)]
    #[gpui_kit::test]
    fn only_the_crates_with_a_newer_version_are_left_in_the_table(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (window, page, state, home) = open(cx);
        cx.run_until_parked();

        // Every crate shows until it is asked for otherwise; starship has nothing newer to go to.
        assert_eq!(rows(&page, cx), ["ripgrep", "just", "starship"]);
        window
            .update(cx, |_, window, _| {
                assert_eq!(window.find("only-outdated").checked(), Some(false));
                assert_ne!(window.find("only-outdated").disabled(), Some(true));
            })
            .unwrap();

        // Only the two the check found a newer version for are left.
        click(window, cx, "only-outdated");
        assert_eq!(rows(&page, cx), ["ripgrep", "just"]);
        window
            .update(cx, |_, window, _| {
                assert_eq!(window.find("only-outdated").checked(), Some(true));
                assert!(window.try_find("uninstall/starship").is_none());
            })
            .unwrap();

        // The search looks through what is left, not through the crates it hid.
        state.update(cx, |state, cx| state.set_query("star".into(), cx));
        assert_eq!(rows(&page, cx), Vec::<String>::new());
        state.update(cx, |state, cx| state.set_query(String::new(), cx));
        assert_eq!(rows(&page, cx), ["ripgrep", "just"]);

        // All of them again, once it no longer is asked for.
        click(window, cx, "only-outdated");
        assert_eq!(rows(&page, cx), ["ripgrep", "just", "starship"]);
        window
            .update(cx, |_, window, _| {
                assert_eq!(window.find("only-outdated").checked(), Some(false));
            })
            .unwrap();

        // Which crates can be updated is not known until the registries were asked, so the switch
        // has nothing to act on before that, and a crate that is brought up to date leaves the
        // table as it is filtered.
        state.update(cx, |state, cx| {
            state.crate_updates = None;
            cx.notify();
        });
        window
            .update(cx, |_, window, cx| {
                for _ in 0..3 {
                    window.render_frame(cx);
                }
                assert_eq!(window.find("only-outdated").disabled(), Some(true));
            })
            .unwrap();
        click(window, cx, "only-outdated");
        assert_eq!(rows(&page, cx), ["ripgrep", "just", "starship"]);

        std::fs::remove_dir_all(&home).expect("to remove the fake toolchain");
    }

    /// A crate the check found a newer version for comes before the ones it did not, whatever
    /// order they were read in.
    #[cfg(unix)]
    #[gpui_kit::test]
    fn the_crates_that_can_be_updated_come_first(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let home = fake_installation();
        let state = cx.update(|cx| {
            cx.new(|_| {
                let mut state = RustState::with_log(Vec::new());
                state.snapshot = Some(snapshot_of(&home, &[("alpha", "1.0.0"), ("zeta", "1.0.0")]));
                state.crate_updates = Some(Loadable::Loaded(CrateUpdates {
                    updates: vec![CrateUpdate {
                        name: "zeta".into(),
                        installed: "1.0.0".into(),
                        latest: "2.0.0".into(),
                        source: crate::core::CrateSource::Registry(
                            "https://index.crates.io/".into(),
                        ),
                    }],
                    ..Default::default()
                }));
                state
            })
        });
        let (_window, page) = open_window(cx, size(px(PAGE_WIDTH), px(640.)), |window, cx| {
            cx.new(|cx| CratesPage::new(&state, window, cx))
        });
        cx.run_until_parked();

        assert_eq!(rows(&page, cx), ["zeta", "alpha"]);

        std::fs::remove_dir_all(&home).expect("to remove the fake toolchain");
    }

    #[cfg(unix)]
    #[gpui_kit::test]
    fn the_columns_fit_the_page_without_scrolling_sideways(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (window, _page, _state, home) = open(cx);
        cx.run_until_parked();

        window
            .update(cx, |_, window, cx| {
                for _ in 0..3 {
                    window.render_frame(cx);
                }
                let table = window.find("table").bounds();
                assert_eq!(table.size.width, px(PAGE_WIDTH));
                // The last column's buttons end a cell's padding and their own short of the
                // border the table draws inside its right edge.
                let last = window.find("uninstall/starship").bounds();
                assert!(last.right() <= table.right() - px(17.));
            })
            .unwrap();

        std::fs::remove_dir_all(&home).expect("to remove the fake toolchain");
    }
}
