//! The Cargo project that is open: what it says of itself, what it depends on and which of that
//! has a newer version, and its dependency tree.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    rc::Rc,
};

use gpui_kit::{
    AnyElement, App, Context, Entity, FontWeight, IntoElement, Pixels, Render, SharedString,
    Styled, Subscription, TestSupportExt as _, Window,
    assets::IconName as CatalogIcon,
    component::{
        ActiveTheme, Disableable as _, Icon, IconName, Sizable as _, Theme, WindowExt,
        button::{Button, ButtonVariant, ButtonVariants as _},
        checkbox::Checkbox,
        h_flex,
        input::{Input, InputEvent, InputState},
        label::Label,
        list::ListItem,
        spinner::Spinner,
        tab::{Tab as TabItem, TabBar},
        table::{Column, DataTable, TableDelegate, TableState},
        tag::Tag,
        tooltip::Tooltip,
        tree::{TreeEntry, TreeEvent, TreeItem, TreeState, tree as tree_view},
        v_flex,
    },
    div,
    prelude::*,
    px,
};

use super::{
    state::{Loadable, ProjectState, RustState, Upgrade},
    widgets::{self, Tone, ellipsis},
};
use crate::core::{
    Dependency, DependencyUpdates, Project, ToolchainUse,
    project::{
        Origin, manifest,
        tree::{self, Entry},
    },
};
use crate::tr;

/// What the page shows of the project.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Dependencies,
    Tree,
}

pub struct ProjectPage {
    state: Entity<RustState>,
    tab: Tab,
    table: Entity<TableState<DependenciesDelegate>>,
    /// The dependencies picked in the table, to be brought up to date together.
    picked: BTreeSet<String>,
    /// Whether only the dependencies the last check found a newer version for are in the table.
    only_outdated: bool,
    tree: Entity<TreeState>,
    /// The rows of the tree as it is shown, each under the last row before it that is less deep.
    shown: Vec<Entry>,
    /// The names of the shown rows, by what the tree knows each of them as. They are the rows'
    /// places in the whole tree, so a filter that leaves rows out does not change them.
    shown_keys: Vec<String>,
    /// For each row of the tree, whether anything hangs under it.
    parents: Vec<bool>,
    /// The rows that are open, by their name; `None` until a tree is laid eyes on.
    expanded: Option<BTreeSet<String>>,
    /// What the tree was last built of, so that it is built again once that changes.
    built: Option<Built>,
    /// Whether what the packages are developed with is in the tree.
    with_dev: bool,
    filter: Entity<InputState>,
    #[allow(dead_code)]
    subscriptions: Vec<Subscription>,
    /// Subscriptions to the filter field, which is rebuilt when the language changes.
    #[allow(dead_code)]
    field_subscriptions: Vec<Subscription>,
}

/// What the tree was last built of.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Built {
    /// The first row of the tree, and how many rows there are: two trees differ in one of them.
    first: String,
    rows: usize,
    query: String,
    expanded: BTreeSet<String>,
}

impl ProjectPage {
    pub fn new(state: &Entity<RustState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let page = cx.entity();
        let tree = cx.new(|cx| TreeState::new(cx));
        let filter =
            cx.new(|cx| InputState::new(window, cx).placeholder(tr!("project.filter.placeholder")));
        let mut this = Self {
            state: state.clone(),
            tab: Tab::Dependencies,
            table: cx.new(|cx| {
                // The page decides how wide every column is, so they are not dragged either.
                TableState::new(DependenciesDelegate::empty(page), window, cx)
                    .row_selectable(false)
                    .col_movable(false)
                    .col_resizable(false)
            }),
            picked: BTreeSet::new(),
            only_outdated: false,
            tree,
            shown: Vec::new(),
            shown_keys: Vec::new(),
            parents: Vec::new(),
            expanded: None,
            built: None,
            with_dev: true,
            filter,
            subscriptions: Vec::new(),
            field_subscriptions: Vec::new(),
        };
        this.subscriptions
            .push(cx.observe(state, |this, _, cx| this.sync(cx)));
        // Opening and closing a row is the tree's to do, and this page's to keep track of.
        this.subscriptions
            .push(cx.subscribe(&this.tree, |this, _, event: &TreeEvent, cx| {
                let Some(expanded) = this.expanded.as_mut() else {
                    return;
                };
                match event {
                    TreeEvent::Expanded(id) => {
                        expanded.insert(id.to_string());
                    }
                    TreeEvent::Collapsed(id) => {
                        expanded.remove(id.as_str());
                    }
                }
                cx.notify();
            }));
        this.watch_filter(cx);
        this.sync(cx);
        this
    }

    /// What the filter says as it is typed: the tree shows the rows it matches.
    fn watch_filter(&mut self, cx: &mut Context<Self>) {
        self.field_subscriptions.push(cx.subscribe(
            &self.filter,
            |this, _, event: &InputEvent, cx| {
                if let InputEvent::Change = event {
                    this.sync_tree(cx);
                }
            },
        ));
    }

    /// Copies what the state says of the project into the table and, while it shows, the tree.
    fn sync(&mut self, cx: &mut Context<Self>) {
        self.sync_rows(cx);
        if self.tab == Tab::Tree {
            self.sync_tree(cx);
        }
    }

    fn show(&mut self, tab: Tab, cx: &mut Context<Self>) {
        self.tab = tab;
        if tab == Tab::Tree {
            self.sync_tree(cx);
        }
        cx.notify();
    }

    /// Copies the project's dependencies into the table.
    fn sync_rows(&mut self, cx: &mut Context<Self>) {
        let state = self.state.read(cx);
        let project = state.project.as_ref().and_then(|open| match &open.info {
            Loadable::Loaded(info) => info.project.as_ref().ok(),
            _ => None,
        });
        // A dependency name that has a single row is picked by its name; one the project asks
        // for in several ways, each with a requirement of its own, by each row's identity.
        let counts = dependency_name_counts(project);
        // A picked dependency that has nothing left to be updated to, or is gone, is no longer
        // picked. While the registries are asked again, what they said last still stands.
        if project.is_some()
            && matches!(
                state
                    .project
                    .as_ref()
                    .and_then(|open| open.updates.as_ref()),
                Some(Loadable::Loaded(_))
            )
        {
            let outdated: BTreeSet<String> = state
                .upgradable_dependencies()
                .map(|(dependency, _)| dependency_key(dependency, &counts))
                .collect();
            self.picked.retain(|key| outdated.contains(key));
        }
        // A dependency picked in a project that is no longer open is not picked in this one, and
        // closing the project outright leaves nothing picked at all.
        let known: BTreeSet<String> = project
            .map(|project| {
                project
                    .dependencies
                    .iter()
                    .map(|dependency| dependency_key(dependency, &counts))
                    .collect()
            })
            .unwrap_or_default();
        self.picked.retain(|key| known.contains(key));
        let name_width = self.table.read(cx).delegate().name_width;
        let checked = matches!(
            state
                .project
                .as_ref()
                .and_then(|open| open.updates.as_ref()),
            Some(Loadable::Loaded(_))
        );
        let checking = matches!(
            state
                .project
                .as_ref()
                .and_then(|open| open.updates.as_ref()),
            Some(Loadable::Loading)
        );
        let delegate = DependenciesDelegate {
            page: cx.entity(),
            busy: state.job().is_some(),
            updating: state.job().and_then(|job| job.target().map(str::to_string)),
            picked: self.picked.clone(),
            rows: project
                .map(|project| {
                    let mut rows: Vec<Row> = project
                        .dependencies
                        .iter()
                        .map(|dependency| {
                            let update = state.dependency_update(dependency);
                            Row {
                                key: dependency_key(dependency, &counts),
                                update: dependency
                                    .locked
                                    .as_deref()
                                    .and_then(|locked| {
                                        update.and_then(|update| update.update_for(locked))
                                    })
                                    .map(str::to_string),
                                latest: update.and_then(|update| update.latest.clone()),
                                dependency: dependency.clone(),
                            }
                        })
                        // Only the dependencies with a newer version, once that is asked for.
                        .filter(|row| {
                            !self.only_outdated || row.update.is_some() || row.latest.is_some()
                        })
                        .collect();
                    // What a check found goes first, in the order it was found in the project: the
                    // ones that can be updated now, then the ones that are only reachable by
                    // changing the requirement, then the ones that are up to date.
                    rows.sort_by_key(|row| match (&row.update, &row.latest) {
                        (Some(_), _) => 0,
                        (None, Some(_)) => 1,
                        (None, None) => 2,
                    });
                    rows
                })
                .unwrap_or_default(),
            total: project.map_or(0, |project| project.dependencies.len()),
            members: project.map_or(0, |project| project.members.len()),
            name_width,
            only_outdated: self.only_outdated,
            checked,
            checking,
        };
        self.table.update(cx, |table, cx| {
            *table.delegate_mut() = delegate;
            table.refresh(cx);
        });
    }

    /// Gives the 名称 column the width the other columns leave in a table `width` wide, rounded
    /// down so the columns never overflow into a horizontal scrollbar.
    fn fit_name_column(&mut self, width: Pixels, cx: &mut Context<Self>) -> bool {
        // The table draws a border of a pixel on each side, inside the width it is measured at.
        let width = (f32::from(width) - FIXED_WIDTHS - 2.)
            .floor()
            .max(MIN_NAME_WIDTH);
        self.table.update(cx, |table, cx| {
            if width == table.delegate().name_width {
                return false;
            }
            table.delegate_mut().name_width = width;
            table.refresh(cx);
            cx.notify();
            true
        })
    }

    /// Copies the dependency tree into the tree, reading it first unless it has been read.
    fn sync_tree(&mut self, cx: &mut Context<Self>) {
        self.state
            .update(cx, |state, cx| state.ensure_tree(self.with_dev, cx));
        let tree = self
            .state
            .read(cx)
            .project
            .as_ref()
            .and_then(|open| match &open.tree {
                Some(Loadable::Loaded(tree)) => Some(tree),
                _ => None,
            });
        let Some(tree) = tree else {
            // What was open belongs to a tree that is gone.
            self.expanded = None;
            self.built = None;
            return;
        };
        let query = self.filter.read(cx).value().trim().to_lowercase();
        // A filter leaves a package out together with the way down to it, so what is left is
        // all to be seen.
        let filtered = !query.is_empty();
        let rows = if filtered {
            tree::matching(&tree.entries, &query)
        } else {
            (0..tree.entries.len()).collect()
        };
        let keys = tree::keys(&tree.entries);
        let shown: Vec<Entry> = rows.iter().map(|at| tree.entries[*at].clone()).collect();
        let shown_keys: Vec<String> = rows.iter().map(|at| keys[*at].clone()).collect();
        let parents: Vec<bool> = shown
            .windows(2)
            .map(|pair| pair[1].depth == pair[0].depth + 1)
            .chain([false])
            .collect();
        // A tree seen for the first time is open as far down as what the project depends on.
        let expanded = self
            .expanded
            .get_or_insert_with(|| default_expanded(&shown, &shown_keys));
        let built = Built {
            first: shown
                .first()
                .map(|entry| format!("{} {}", entry.name, entry.version))
                .unwrap_or_default(),
            rows: shown.len(),
            query,
            expanded: expanded.clone(),
        };
        if self.built.as_ref() == Some(&built) {
            return;
        }
        let items = items(&shown, &shown_keys, &parents, &built.expanded, filtered);
        self.shown = shown;
        self.shown_keys = shown_keys;
        self.parents = parents;
        self.tree.update(cx, |state, cx| state.set_items(items, cx));
        self.built = Some(built);
    }

    /// Opens every row of the tree.
    fn expand_everything(&mut self, cx: &mut Context<Self>) {
        let opened = (0..self.parents.len())
            .filter(|at| self.parents[*at])
            .map(|at| self.shown_keys[at].clone())
            .collect();
        self.expanded = Some(opened);
        self.sync_tree(cx);
    }

    /// Closes every row of the tree.
    fn collapse_everything(&mut self, cx: &mut Context<Self>) {
        self.expanded = Some(BTreeSet::new());
        self.sync_tree(cx);
    }

    /// Picks `key` to be brought up to date together with the other picked dependencies, or
    /// unpicks it.
    fn toggle_pick(&mut self, key: &str, cx: &mut Context<Self>) {
        if !self.picked.insert(key.to_string()) {
            self.picked.remove(key);
        }
        self.sync_rows(cx);
        cx.notify();
    }

    /// Picks every dependency with a newer version, or unpicks them all once they all are.
    fn toggle_every(&mut self, cx: &mut Context<Self>) {
        let outdated: Vec<String> = self
            .table
            .read(cx)
            .delegate()
            .outdated()
            .map(str::to_string)
            .collect();
        if outdated.iter().all(|name| self.picked.contains(name)) {
            self.picked.retain(|name| !outdated.contains(name));
        } else {
            self.picked.extend(outdated);
        }
        self.sync_rows(cx);
        cx.notify();
    }

    /// Leaves only the dependencies with a newer version in the table, or brings them all back.
    fn toggle_only_outdated(&mut self, only: bool, cx: &mut Context<Self>) {
        self.only_outdated = only;
        self.sync_rows(cx);
        cx.notify();
    }
}

/// The column of the checkboxes that pick dependencies to be brought up to date together.
const PICK_WIDTH: f32 = 36.;
const KINDS_WIDTH: f32 = 76.;
/// The packages of the workspace that ask for a dependency, which many of them usually do.
const MEMBERS_WIDTH: f32 = 96.;
const ORIGIN_WIDTH: f32 = 90.;
const REQUIREMENT_WIDTH: f32 = 92.;
const VERSION_WIDTH: f32 = 168.;
const LATEST_WIDTH: f32 = 82.;
const ACTIONS_WIDTH: f32 = 106.;
/// Everything but the 名称 column, which takes the rest of the table.
const FIXED_WIDTHS: f32 = PICK_WIDTH
    + KINDS_WIDTH
    + MEMBERS_WIDTH
    + ORIGIN_WIDTH
    + REQUIREMENT_WIDTH
    + VERSION_WIDTH
    + LATEST_WIDTH
    + ACTIONS_WIDTH;
const MIN_NAME_WIDTH: f32 = 140.;

/// How much further each level of the tree hangs in than the one above.
const INDENT: f32 = 16.;

/// The rows open by default: the project and what it depends on directly.
fn default_expanded(entries: &[Entry], keys: &[String]) -> BTreeSet<String> {
    entries
        .iter()
        .zip(keys)
        .filter(|(entry, _)| entry.depth < 2)
        .map(|(_, key)| key.clone())
        .collect()
}

/// The tree the page shows: each row under the last row before it that is less deep. `keys` names
/// each row, as the tree knows it and as what is open is kept.
fn items(
    entries: &[Entry],
    keys: &[String],
    parents: &[bool],
    expanded: &BTreeSet<String>,
    all_open: bool,
) -> Vec<TreeItem> {
    let mut open: Vec<(usize, TreeItem)> = Vec::new();
    let mut roots = Vec::new();
    for (at, entry) in entries.iter().enumerate() {
        close(&mut open, &mut roots, entry.depth);
        let key = &keys[at];
        let opened = parents[at] && (all_open || expanded.contains(key));
        open.push((
            entry.depth,
            TreeItem::new(key.clone(), format!("{} v{}", entry.name, entry.version))
                .expanded(opened),
        ));
    }
    close(&mut open, &mut roots, 0);
    roots
}

/// Closes the rows still open that take no dependency at `depth` or below: the innermost first,
/// so that each hangs under the one it hung under. Those of them that hung under nothing are
/// among the roots.
fn close(open: &mut Vec<(usize, TreeItem)>, roots: &mut Vec<TreeItem>, depth: usize) {
    while open.last().is_some_and(|(at, _)| *at >= depth) {
        let (_, item) = open.pop().expect("checked to be there");
        match open.last_mut() {
            Some((_, parent)) => parent.children.push(item),
            None => roots.push(item),
        }
    }
}

impl Render for ProjectPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let cx = &*cx;
        let state = self.state.read(cx);
        let Some(open) = &state.project else {
            return div().into_any_element();
        };
        let theme = cx.theme().clone();
        let loaded = match &open.info {
            Loadable::Loaded(info) => Some(info),
            _ => None,
        };
        let (body, project) = match &open.info {
            Loadable::Loading => (widgets::loading(cx), None),
            Loadable::Failed(message) => (widgets::failure(message), None),
            Loadable::Loaded(info) => match &info.project {
                Ok(project) => {
                    let body = match self.tab {
                        Tab::Dependencies => self.dependencies(project, &theme, cx),
                        Tab::Tree => self.dependency_tree(&theme, cx),
                    };
                    (body, Some(project))
                }
                Err(message) => (widgets::failure(message), None),
            },
        };
        v_flex()
            .size_full()
            .child(header(
                open,
                loaded.map(|info| (info.project.as_ref(), &info.toolchain)),
                &theme,
            ))
            .when_some(project, |this, project| this.child(self.tabs(project, cx)))
            .child(div().flex_1().min_h_0().child(body))
            .into_any_element()
    }
}

/// What the project says of itself: its name and version, where it is, and what builds it.
fn header<'a>(
    open: &ProjectState,
    info: Option<(Result<&'a Project, &'a String>, &'a ToolchainUse)>,
    theme: &Theme,
) -> AnyElement {
    let (name, version, facts) = match info {
        Some((Ok(project), toolchain)) => (
            project
                .package
                .as_ref()
                .map(|package| package.name.clone())
                .unwrap_or_else(|| directory_name(&project.workspace_root)),
            project
                .package
                .as_ref()
                .map(|package| package.version.clone()),
            facts(project, toolchain),
        ),
        // Until it is read, the name of its directory is all that is known of it.
        _ => (directory_name(&open.root), None, Vec::new()),
    };
    v_flex()
        .flex_shrink_0()
        .gap_1p5()
        .px_4()
        .py_3()
        .border_b_1()
        .border_color(theme.border)
        .child(
            h_flex()
                .w_full()
                .items_center()
                .gap_2()
                .child(Icon::new(CatalogIcon::Package).text_color(theme.muted_foreground))
                .child(
                    Label::new(name)
                        .text_base()
                        .font_weight(FontWeight::SEMIBOLD),
                )
                .when_some(version, |this, version| {
                    this.child(Tag::primary().small().child(version))
                })
                .child(div().flex_1())
                .children(facts.iter().map(Fact::tag)),
        )
        .child(
            h_flex()
                .w_full()
                .items_center()
                .gap_1()
                .pl(px(24.))
                .text_xs()
                .text_color(theme.muted_foreground)
                .font_family(theme.mono_font_family.clone())
                .child(
                    div()
                        .id("project-path")
                        .test_support()
                        .min_w_0()
                        .child(ellipsis(shown_path(&open.root))),
                )
                .child(widgets::reveal_button("reveal-project", &open.root)),
        )
        .into_any_element()
}

/// One thing worth knowing at a glance about a project.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Fact {
    id: &'static str,
    /// Whether it is of something that is not as it should be.
    warning: bool,
    text: String,
    /// What else there is to say of it.
    tip: Option<String>,
}

/// What is worth knowing at a glance: the edition, the oldest rustc, the licence, and the
/// toolchain the project is built with.
fn facts(project: &Project, toolchain: &ToolchainUse) -> Vec<Fact> {
    let mut facts = Vec::new();
    if let Some(package) = &project.package {
        facts.push(said(
            "project-edition",
            format!("edition {}", package.edition),
        ));
        if let Some(rust_version) = &package.rust_version {
            facts.push(tipped(
                "project-rust-version",
                format!("rust-version {rust_version}"),
                tr!("project.rust_version.tip"),
            ));
        }
        if let Some(license) = &package.license {
            facts.push(said("project-license", clip(license)));
        }
    } else {
        facts.push(said("project-workspace", "workspace"));
        facts.push(said(
            "project-members",
            tr!("project.members.label", count = project.members.len()),
        ));
    }
    if toolchain.name.is_empty() {
        return facts;
    }
    if !toolchain.installed {
        facts.push(Fact {
            id: "project-toolchain",
            warning: true,
            text: tr!(
                "project.toolchain.missing.label",
                toolchain = toolchain.name
            ),
            tip: Some(tr!("project.toolchain.missing.tip")),
        });
        return facts;
    }
    // Beside the rustc it holds, a toolchain is worth reading by its channel alone.
    let text = match &toolchain.rustc {
        Some(rustc) if rustc != &toolchain.channel => {
            format!("{} · rustc {rustc}", toolchain.channel)
        }
        _ => toolchain.channel.clone(),
    };
    facts.push(Fact {
        id: "project-toolchain",
        warning: false,
        text,
        tip: toolchain.chosen_by.as_ref().map(|file| {
            tr!(
                "project.toolchain.chosen_by",
                file = file.file_name().unwrap_or_default().to_string_lossy()
            )
        }),
    });
    facts
}

fn said(id: &'static str, text: impl Into<String>) -> Fact {
    Fact {
        id,
        warning: false,
        text: text.into(),
        tip: None,
    }
}

fn tipped(id: &'static str, text: impl Into<String>, tip: impl Into<String>) -> Fact {
    Fact {
        tip: Some(tip.into()),
        ..said(id, text)
    }
}

impl Fact {
    /// A tag that says it, with what else there is to say of it over it.
    fn tag(&self) -> AnyElement {
        let kind = if self.warning {
            Tag::warning()
        } else {
            Tag::secondary()
        };
        div()
            .id(self.id)
            .test_support()
            .child(kind.small().child(SharedString::from(self.text.clone())))
            .when_some(self.tip.clone().map(SharedString::from), |this, tip| {
                this.tooltip(move |_, cx| cx.new(|_| Tooltip::new(tip.clone())).into())
            })
            .into_any_element()
    }
}

/// A licence as a tag has room for it.
fn clip(license: &str) -> String {
    const ROOM: usize = 32;
    if license.chars().count() <= ROOM {
        return license.to_string();
    }
    let mut clipped: String = license.chars().take(ROOM - 1).collect();
    clipped.push('…');
    clipped
}

/// The name of the directory a path ends in.
pub(crate) fn directory_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// The path as it reads shortest: the home directory as `~`.
pub(crate) fn shown_path(path: &Path) -> String {
    let text = path.display().to_string();
    std::env::var("HOME")
        .ok()
        .filter(|home| !home.is_empty())
        .and_then(|home| text.strip_prefix(home.as_str()))
        // A directory that only starts like the home directory is not in it.
        .filter(|rest| rest.is_empty() || rest.starts_with('/'))
        .map_or_else(|| text.clone(), |rest| format!("~{rest}"))
}

/// A tab with an icon before its name: a tab of the bar's own shows either the one or the other.
fn tab(icon: CatalogIcon, name: impl Into<SharedString>) -> TabItem {
    let name: SharedString = name.into();
    TabItem::new().aria_label(name.clone()).child(
        h_flex()
            .items_center()
            .gap_1p5()
            .child(Icon::new(icon).small())
            .child(name),
    )
}

impl ProjectPage {
    /// Says the field's placeholder in the language the interface speaks now.
    pub fn relabel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        widgets::relabel(
            &mut self.filter,
            tr!("project.filter.placeholder"),
            window,
            cx,
        );
        // The field is new, so the old subscription is dropped and the new one listened for.
        self.field_subscriptions.clear();
        self.watch_filter(cx);
        self.sync_tree(cx);
    }

    /// The two ways of looking at the dependencies, and which of them shows.
    fn tabs(&self, project: &Project, cx: &Context<Self>) -> AnyElement {
        let view = cx.entity();
        h_flex()
            .flex_shrink_0()
            .gap_2()
            .px_4()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                TabBar::new("project-tabs")
                    .underline()
                    .small()
                    .selected_index(usize::from(self.tab == Tab::Tree))
                    .child(tab(
                        CatalogIcon::Package,
                        tr!(
                            "project.tab.dependencies",
                            count = project.dependencies.len()
                        ),
                    ))
                    .child(tab(CatalogIcon::ListTree, tr!("project.tab.tree")))
                    .on_click(move |at: &usize, _, cx| {
                        view.update(cx, |this, cx| {
                            this.show(
                                if *at == 0 {
                                    Tab::Dependencies
                                } else {
                                    Tab::Tree
                                },
                                cx,
                            )
                        })
                    }),
            )
            .into_any_element()
    }

    /// The project's dependencies, which of them have a newer version, and what updates them.
    fn dependencies(&self, project: &Project, theme: &Theme, cx: &Context<Self>) -> AnyElement {
        let (total, shown, members) = {
            let table = self.table.read(cx);
            (
                table.delegate().total,
                table.delegate().rows.len(),
                table.delegate().members,
            )
        };
        let only_outdated = self.only_outdated;
        let view = cx.entity();
        v_flex()
            .size_full()
            .min_h_0()
            .child(toolbar(
                self.state.read(cx),
                self.picked.len(),
                only_outdated,
                cx,
            ))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    // Whenever the table is laid out, the 名称 column is fitted to how wide it is.
                    .on_children_prepainted(move |children, window, cx| {
                        if let Some(width) = children.first().map(|bounds| bounds.size.width)
                            && view.update(cx, |this, cx| this.fit_name_column(width, cx))
                        {
                            // The table is already laid out for this frame, so ask for another,
                            // in which its re-render shows the new width.
                            window.request_animation_frame();
                        }
                    })
                    .child(DataTable::new(&self.table).stripe(true)),
            )
            .child(
                h_flex()
                    .id("project-dependency-count")
                    .test_support()
                    .flex_shrink_0()
                    .gap_3()
                    .px_4()
                    .py_2()
                    .border_t_1()
                    .border_color(theme.border)
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(tr!("project.direct", count = total))
                    .when(members > 1, |this| {
                        this.child(tr!("project.workspace", count = members))
                    })
                    .when(only_outdated, |this| {
                        this.child(tr!("project.outdated.shown", count = shown))
                    })
                    .child(match &project.lock {
                        Some(lock) => tr!("project.lock.total", count = lock.len()),
                        None => tr!("project.lock.none"),
                    }),
            )
            .into_any_element()
    }

    /// The dependency tree as `cargo tree` prints it, a package under whoever depends on it.
    fn dependency_tree(&self, theme: &Theme, cx: &Context<Self>) -> AnyElement {
        let Some(tree) = self
            .state
            .read(cx)
            .project
            .as_ref()
            .and_then(|open| open.tree.as_ref())
        else {
            return widgets::loading(cx);
        };
        let query = self.filter.read(cx).value().trim().to_lowercase();
        let filtered = !query.is_empty();
        let (body, count) = match tree {
            Loadable::Loading => (widgets::loading(cx), None),
            Loadable::Failed(message) => (widgets::failure(message), None),
            Loadable::Loaded(tree) if tree.entries.is_empty() => (
                widgets::empty_state(
                    CatalogIcon::ListTree,
                    tr!("project.tree.empty.title"),
                    tr!("project.tree.empty.body"),
                )
                .into_any_element(),
                None,
            ),
            Loadable::Loaded(tree) => {
                // What the tree shows is looked up by the place a row has among the rows.
                let rows = Rc::new(Rows {
                    entries: self.shown.clone(),
                    parents: self.parents.clone(),
                    positions: self
                        .shown_keys
                        .iter()
                        .enumerate()
                        .map(|(at, key)| (key.clone(), at))
                        .collect(),
                    query,
                });
                let body = tree_view(&self.tree, move |_, entry: &TreeEntry, _, _, cx| {
                    tree_row(entry, &rows, cx)
                })
                .size_full();
                let count = if filtered {
                    let mut packages: Vec<(&str, &str)> = self
                        .shown
                        .iter()
                        .map(|entry| (entry.name.as_str(), entry.version.as_str()))
                        .collect();
                    packages.sort_unstable();
                    packages.dedup();
                    tr!("project.tree.matched", count = packages.len())
                } else {
                    tr!(
                        "project.tree.total",
                        packages = tree.packages,
                        lines = tree.entries.len()
                    )
                };
                (body.into_any_element(), Some(count))
            }
        };
        v_flex()
            .size_full()
            .min_h_0()
            .child(self.tree_toolbar(cx))
            .child(div().flex_1().min_h_0().child(body))
            .when_some(count, |this, count| {
                this.child(
                    h_flex()
                        .id("project-tree-count")
                        .test_support()
                        .flex_shrink_0()
                        .px_4()
                        .py_2()
                        .border_t_1()
                        .border_color(theme.border)
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(count),
                )
            })
            .into_any_element()
    }

    fn tree_toolbar(&self, cx: &Context<Self>) -> AnyElement {
        let view = cx.entity();
        h_flex()
            .flex_shrink_0()
            .items_center()
            .gap_3()
            .px_4()
            .pt_3()
            .pb_2()
            .child(
                Checkbox::new("tree-with-dev")
                    .label(tr!("project.tree.with_dev.label"))
                    .checked(self.with_dev)
                    .tooltip(tr!("project.tree.with_dev.tip"))
                    .on_click(move |checked: &bool, _, cx| {
                        let with_dev = *checked;
                        view.update(cx, |this, cx| {
                            this.with_dev = with_dev;
                            this.expanded = None;
                            this.sync_tree(cx);
                            cx.notify();
                        })
                    }),
            )
            .child(
                div()
                    .w(px(240.))
                    .child(Input::new(&self.filter).small().prefix(IconName::Search)),
            )
            .child(div().flex_1())
            .child(
                Button::new("tree-expand-all")
                    .ghost()
                    .small()
                    .label(tr!("project.tree.expand_all"))
                    .on_click(cx.listener(|this, _, _, cx| this.expand_everything(cx))),
            )
            .child(
                Button::new("tree-collapse-all")
                    .ghost()
                    .small()
                    .label(tr!("project.tree.collapse_all"))
                    .on_click(cx.listener(|this, _, _, cx| this.collapse_everything(cx))),
            )
            .into_any_element()
    }
}

/// What the rows of the tree are drawn from.
struct Rows {
    /// The rows as they are shown, each under the last row before it that is less deep.
    entries: Vec<Entry>,
    /// Whether each row has a row hanging under it.
    parents: Vec<bool>,
    /// Where each row stands among the rows shown, by the name the tree knows it by.
    positions: BTreeMap<String, usize>,
    /// What the names are looked through for, in lower case; empty when for nothing.
    query: String,
}

/// One row of the tree: a package, its version, where it lives, and whether its dependencies were
/// left out as shown above.
fn tree_row(entry: &TreeEntry, rows: &Rc<Rows>, cx: &App) -> ListItem {
    let Some(&at) = rows.positions.get(entry.item().id.as_ref()) else {
        return ListItem::new(("tree-row", 0usize));
    };
    let Some(data) = rows.entries.get(at) else {
        return ListItem::new(("tree-row", at));
    };
    let parent = rows.parents.get(at).copied().unwrap_or_default();
    let theme = cx.theme();
    let muted = theme.muted_foreground;
    // A place as wide as the chevron of a row that has one, so that names line up.
    let chevron = div()
        .w(px(16.))
        .flex()
        .justify_center()
        .when(parent, |this| {
            this.child(
                Icon::new(if entry.is_expanded() {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                })
                .xsmall()
                .text_color(muted),
            )
        });
    ListItem::new(("tree-row", at))
        .pl(px(8. + INDENT * data.depth as f32))
        .pr_2()
        .py_0()
        .text_sm()
        .child(
            h_flex()
                .w_full()
                .min_w_0()
                .items_center()
                .gap_2()
                .child(chevron)
                .child(
                    h_flex()
                        .id(("tree-name", at))
                        .test_support()
                        .font_weight(FontWeight::MEDIUM)
                        .children(name_runs(&data.name, &rows.query, theme)),
                )
                .child(div().text_color(muted).child(data.version.clone()))
                .when_some(data.detail.clone(), |this, detail| {
                    this.child(ellipsis(detail).text_color(muted))
                })
                .when(data.repeated, |this| {
                    this.child(
                        div()
                            .id(("tree-repeat", at))
                            .test_support()
                            .text_color(muted)
                            .child("(*)"),
                    )
                }),
        )
}

/// The name of a package as a row of the tree shows it, each time the query is in it marked,
/// so that it is told from the rows kept only as the way down to a match.
fn name_runs(name: &str, query: &str, theme: &Theme) -> Vec<AnyElement> {
    let mut marks = 0usize;
    tree::hits(name, query)
        .into_iter()
        .map(|(run, hit)| {
            if !hit {
                return div().child(run.to_string()).into_any_element();
            }
            marks += 1;
            div()
                .id(("tree-hit", marks))
                .test_support()
                .px_0p5()
                .rounded_sm()
                .bg(theme.info.opacity(0.15))
                .text_color(theme.info)
                .font_weight(FontWeight::BOLD)
                .child(run.to_string())
                .into_any_element()
        })
        .collect()
}

/// The buttons above the table, with what the last check of the registries found beside them.
fn toolbar(
    state: &RustState,
    picked: usize,
    only_outdated: bool,
    cx: &Context<ProjectPage>,
) -> AnyElement {
    let busy = state.job().is_some();
    let outdated = state.outdated_dependencies().count();
    let checked = state
        .project
        .as_ref()
        .and_then(|open| open.updates.as_ref());
    let checking = matches!(checked, Some(Loadable::Loading));
    // Which dependencies have a newer version is only known once the registries were asked.
    let known = matches!(checked, Some(Loadable::Loaded(_)));
    let mut lines: Vec<AnyElement> = Vec::new();
    match checked {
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
        Some(Loadable::Loaded(found)) => lines.extend(
            check_notes(found, outdated)
                .into_iter()
                .map(|(tone, text)| widgets::note(mark(tone), tone, text, cx)),
        ),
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
                    Button::new("check-dependency-updates")
                        .small()
                        .label(tr!("project.check.label"))
                        .loading(checking)
                        .tooltip(tr!("project.check.tip"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state
                                .update(cx, |state, cx| state.check_dependency_updates(cx))
                        })),
                )
                .when(picked > 0, |this| {
                    this.child(
                        Button::new("update-picked")
                            .small()
                            .label(tr!("project.picked.update", count = picked))
                            .disabled(busy)
                            .tooltip(tr!("project.picked.tip"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                let picked: Vec<String> = this.picked.iter().cloned().collect();
                                this.upgrade(&picked, window, cx)
                            })),
                    )
                })
                .child(
                    Button::new("update-dependencies")
                        .small()
                        .outline()
                        .label(tr!("project.update_all.label"))
                        .disabled(busy)
                        .tooltip(tr!("project.update_all.tip"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state
                                .update(cx, |state, cx| state.update_every_dependency(cx))
                        })),
                )
                .child({
                    let page = cx.entity();
                    h_flex().h(px(24.)).items_center().child(
                        Checkbox::new("only-outdated-dependencies")
                            .small()
                            .label(tr!("project.only_outdated.label"))
                            .checked(only_outdated)
                            .disabled(!known)
                            .tooltip(if known {
                                tr!("project.only_outdated.tip")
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
        .into_any_element()
}

/// The small mark a line under the toolbar starts with.
fn mark(tone: Tone) -> AnyElement {
    match tone {
        Tone::Muted => Icon::new(IconName::Info).small().into_any_element(),
        Tone::Danger => Icon::new(IconName::CircleAlert).small().into_any_element(),
    }
}

/// What a check of the registries found, in as many lines as it takes: what is to be updated,
/// and what could not be found out.
fn check_notes(found: &DependencyUpdates, outdated: usize) -> Vec<(Tone, String)> {
    let mut lines = Vec::new();
    // The dependencies that were asked about and answered: the ones that could not be asked are
    // said below, and are not among the ones that are up to date.
    let answered = found.answered;
    if answered > 0 {
        let mut text = if outdated == 0 {
            tr!("project.checked.all_current", count = answered)
        } else {
            tr!("project.checked.outdated", count = outdated)
        };
        // A dependency from a git repository or a local directory has no registry to be asked
        // about.
        let behind = found
            .found
            .iter()
            .filter(|found| found.latest.is_some())
            .count();
        if behind > 0 {
            text.push_str(&tr!("project.checked.beyond", count = behind));
        }
        if found.skipped > 0 {
            text.push_str(&tr!("project.checked.skipped", count = found.skipped));
        }
        lines.push((Tone::Muted, text));
    } else if found.failed.is_empty() {
        lines.push((Tone::Muted, tr!("project.checked.nothing")));
    }
    if !found.failed.is_empty() {
        let names = found
            .failed
            .iter()
            .map(|(name, reason)| tr!("project.check.reason", name = name, reason = reason))
            .collect::<Vec<_>>()
            .join(&tr!("common.enumeration_separator"));
        lines.push((Tone::Danger, tr!("project.checked.failed", names = names)));
    }
    lines
}

/// A dependency as a row of the table shows it.
struct Row {
    /// What picks this row: the dependency's name, or its whole identity when the project asks
    /// for the same crate in more than one way.
    key: String,
    dependency: Dependency,
    /// The version an update would take it to, while the last check says there is one.
    update: Option<String>,
    /// The newest version there is, when the requirement does not admit it.
    latest: Option<String>,
}

/// What the table shows: the project's dependencies, and how many packages ask for them.
struct DependenciesDelegate {
    rows: Vec<Row>,
    /// How many dependencies the project has, whether they are in the rows or not.
    total: usize,
    members: usize,
    /// How wide the page is, minus the fixed columns; the 名称 column is laid out to it.
    name_width: f32,
    /// Where a row's buttons lead.
    page: Entity<ProjectPage>,
    /// Whether a command is changing the project, during which none is started.
    busy: bool,
    /// The dependency the command that runs is updating, if any.
    updating: Option<String>,
    /// The dependencies picked to be brought up to date together.
    picked: BTreeSet<String>,
    /// Whether only the dependencies with a newer version are in the rows.
    only_outdated: bool,
    /// Whether the registries were asked, so that it is known which dependencies have a newer
    /// version.
    checked: bool,
    /// Whether they are being asked right now.
    checking: bool,
}

impl DependenciesDelegate {
    fn empty(page: Entity<ProjectPage>) -> Self {
        Self {
            rows: Vec::new(),
            total: 0,
            members: 0,
            name_width: MIN_NAME_WIDTH,
            page,
            busy: false,
            updating: None,
            picked: BTreeSet::new(),
            only_outdated: false,
            checked: false,
            checking: false,
        }
    }

    /// The dependencies with a newer version, whether their requirement admits it or has to be
    /// changed to reach it.
    fn outdated(&self) -> impl Iterator<Item = &str> + '_ {
        self.rows
            .iter()
            .filter(|row| row.update.is_some() || row.latest.is_some())
            .map(|row| row.key.as_str())
    }
}

impl TableDelegate for DependenciesDelegate {
    fn columns_count(&self, _: &App) -> usize {
        9
    }

    fn rows_count(&self, _: &App) -> usize {
        self.rows.len()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        match col_ix {
            0 => Column::new("pick", "")
                .width(px(PICK_WIDTH))
                .selectable(false),
            1 => Column::new("name", tr!("project.column.name"))
                .width(px(self.name_width.max(MIN_NAME_WIDTH))),
            2 => Column::new("members", tr!("project.column.members")).width(px(MEMBERS_WIDTH)),
            3 => Column::new("kinds", tr!("project.column.kinds")).width(px(KINDS_WIDTH)),
            4 => Column::new("origin", tr!("project.column.origin")).width(px(ORIGIN_WIDTH)),
            5 => Column::new("requirement", tr!("project.column.requirement"))
                .width(px(REQUIREMENT_WIDTH)),
            6 => Column::new("version", tr!("project.column.version")).width(px(VERSION_WIDTH)),
            7 => Column::new("latest", tr!("project.column.latest")).width(px(LATEST_WIDTH)),
            _ => Column::new("actions", tr!("project.column.actions")).width(px(ACTIONS_WIDTH)),
        }
    }

    /// The head of the pick column picks, or unpicks, every dependency that has a newer version.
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
        let outdated = self.outdated().count();
        let picked = self
            .outdated()
            .filter(|key| self.picked.contains(*key))
            .count();
        let page = self.page.clone();
        Checkbox::new("pick-outdated")
            .checked(picked > 0 && picked == outdated)
            .indeterminate(picked > 0 && picked < outdated)
            .disabled(self.busy || outdated == 0)
            .tooltip(tr!("project.pick.all.tip"))
            .on_click(move |_, _, cx| page.update(cx, |this, cx| this.toggle_every(cx)))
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
        let dependency = &row.dependency;
        let theme = cx.theme();
        match col_ix {
            0 => {
                // A dependency with somewhere to go is picked, whether what takes it there is an
                // update or an upgrade.
                let pickable = row.update.is_some() || row.latest.is_some();
                if pickable {
                    pick_cell(row, self.picked.contains(&row.key), self.busy, &self.page)
                } else {
                    div().into_any_element()
                }
            }
            1 => div()
                .font_weight(FontWeight::MEDIUM)
                .child(dependency.name.clone())
                .into_any_element(),
            2 => {
                let several = dependency.members.len() > 1;
                let tip = tr!(
                    "project.members.tip",
                    count = dependency.members.len(),
                    members = members_label(&dependency.members)
                );
                ellipsis(members_label(&dependency.members))
                    .id(format!("members/{row_ix}"))
                    .test_support()
                    .text_color(theme.muted_foreground)
                    .when(several, |this| {
                        this.tooltip(move |_, cx| cx.new(|_| Tooltip::new(tip.clone())).into())
                    })
                    .into_any_element()
            }
            3 => ellipsis(
                dependency
                    .kinds
                    .iter()
                    .map(|kind| kind.label())
                    .collect::<Vec<_>>()
                    .join(&tr!("common.enumeration_separator")),
            )
            .text_color(theme.muted_foreground)
            .into_any_element(),
            4 => origin_cell(&dependency.origin, &dependency.name, theme),
            5 => ellipsis(dependency.requirement.clone())
                .text_color(theme.muted_foreground)
                .font_family(theme.mono_font_family.clone())
                .into_any_element(),
            6 => version(dependency.locked.as_deref(), row.update.as_deref(), theme),
            7 => match &row.latest {
                Some(latest) => {
                    // A requirement that pins what it asks for is worth saying before it is
                    // written, not only after.
                    let tip = if manifest::pinned(&dependency.requirement) {
                        tr!(
                            "project.latest.pinned.tip",
                            requirement = dependency.requirement,
                            latest = latest
                        )
                    } else {
                        tr!("project.latest.tip", latest = latest)
                    };
                    div()
                        .id(format!("latest/{}", dependency.name))
                        .test_support()
                        .text_color(theme.warning)
                        .child(latest.clone())
                        .tooltip(move |_, cx| cx.new(|_| Tooltip::new(tip.clone())).into())
                        .into_any_element()
                }
                None => div().into_any_element(),
            },
            _ => {
                let page = self.page.clone();
                let name = dependency.name.clone();
                let key = row.key.clone();
                let (update, latest, busy) = (row.update.clone(), row.latest.clone(), self.busy);
                let updating = self.updating.as_deref() == Some(name.as_str());
                let mut cell = h_flex().w_full().justify_end().gap_1().pr_2();
                if updating {
                    cell = cell
                        .child(Spinner::new().xsmall())
                        .child(Tag::info().small().child(tr!("common.updating")));
                } else if let Some(latest) = latest {
                    // One button for each row, so an upgrade takes the place of an update: it is
                    // what reaching the newest version asks for.
                    let page = page.clone();
                    let name = name.clone();
                    cell = cell.child(
                        Button::new(format!("upgrade/{}", key))
                            .small()
                            .outline()
                            .label(tr!("common.upgrade"))
                            .tooltip(tr!("project.upgrade.tip", name = name, latest = latest))
                            .disabled(busy)
                            .on_click(move |_, window, cx| {
                                let chosen = [key.clone()];
                                page.update(cx, |this, cx| this.upgrade(&chosen, window, cx))
                            }),
                    );
                } else if let Some(update) = update {
                    let page = page.clone();
                    let name = name.clone();
                    cell = cell.child(
                        Button::new(format!("update/{}", key))
                            .small()
                            .outline()
                            .label(tr!("common.update"))
                            .tooltip(tr!("project.update.tip", name = name, update = update))
                            .disabled(busy)
                            .on_click(move |_, _, cx| {
                                page.update(cx, |this, cx| this.update(&key, cx))
                            }),
                    );
                }
                cell.into_any_element()
            }
        }
    }

    fn cell_label(&self, row_ix: usize, col_ix: usize, _: &App) -> Option<SharedString> {
        let row = self.rows.get(row_ix)?;
        let dependency = &row.dependency;
        Some(
            match col_ix {
                0 => match (
                    row.update.is_some() || row.latest.is_some(),
                    self.picked.contains(&row.key),
                ) {
                    (true, true) => tr!("project.picked.cell"),
                    _ => String::new(),
                },
                1 => dependency.name.clone(),
                2 => members_label(&dependency.members).to_string(),
                3 => dependency
                    .kinds
                    .iter()
                    .map(|kind| kind.label())
                    .collect::<Vec<_>>()
                    .join(&tr!("common.enumeration_separator")),
                4 => dependency.origin.label(),
                5 => dependency.requirement.clone(),
                6 => row.update.as_ref().map_or_else(
                    || {
                        dependency
                            .locked
                            .clone()
                            .unwrap_or_else(|| tr!("project.version.unlocked"))
                    },
                    |update| {
                        format!(
                            "{} → {update}",
                            dependency
                                .locked
                                .as_deref()
                                .unwrap_or(&tr!("project.version.unlocked"))
                        )
                    },
                ),
                7 => row.latest.clone().unwrap_or_default(),
                _ => match (&row.latest, &row.update) {
                    (Some(_), _) => tr!("common.upgrade"),
                    (None, Some(_)) => tr!("common.update"),
                    _ => String::new(),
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
        // Asking for only the dependencies with a newer version leaves a reason of its own for
        // the table to be empty.
        if self.only_outdated && self.total > 0 {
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
                    tr!("project.empty.unchecked.body"),
                );
            }
            return widgets::empty_state(
                IconName::CircleCheck,
                tr!("project.empty.current.title"),
                tr!("project.empty.current.body"),
            );
        }
        widgets::empty_state(
            CatalogIcon::Package,
            tr!("project.empty.none.title"),
            tr!("project.tree.empty.body"),
        )
    }

    fn loading(&self, _: &App) -> bool {
        false
    }
}

/// The checkbox that picks a dependency to be brought up to date with the others picked. One with
/// no newer version to go to has none.
fn pick_cell(row: &Row, picked: bool, busy: bool, page: &Entity<ProjectPage>) -> AnyElement {
    let page = page.clone();
    let name = row.dependency.name.clone();
    let key = row.key.clone();
    Checkbox::new(format!("pick/{}", key))
        .checked(picked)
        .disabled(busy)
        .accessibility_label(tr!("project.pick.label", name = name))
        .on_click(move |_, _, cx| page.update(cx, |this, cx| this.toggle_pick(&key, cx)))
        .into_any_element()
}

/// How many rows of `project` carry each dependency name.
fn dependency_name_counts(project: Option<&Project>) -> BTreeMap<&str, usize> {
    let mut counts = BTreeMap::new();
    for dependency in project
        .into_iter()
        .flat_map(|project| &project.dependencies)
    {
        *counts.entry(dependency.name.as_str()).or_insert(0usize) += 1;
    }
    counts
}

/// What picks `dependency` among the rows of its project: its name while it is the only row of
/// that name, else its whole identity, so that another row of the same crate is left alone.
fn dependency_key(dependency: &Dependency, counts: &BTreeMap<&str, usize>) -> String {
    if counts.get(dependency.name.as_str()).copied().unwrap_or(0) > 1 {
        dependency.id()
    } else {
        dependency.name.clone()
    }
}

/// The version the lock file holds, and where an update would take it.
fn version(locked: Option<&str>, update: Option<&str>, theme: &Theme) -> AnyElement {
    let Some(locked) = locked else {
        return div()
            .text_color(theme.muted_foreground)
            .child(tr!("project.version.unlocked"))
            .into_any_element();
    };
    let Some(update) = update else {
        return div()
            .text_color(theme.muted_foreground)
            .child(locked.to_string())
            .into_any_element();
    };
    h_flex()
        .items_center()
        .gap_1()
        .child(
            div()
                .text_color(theme.muted_foreground)
                .child(locked.to_string()),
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
                .child(update.to_string()),
        )
        .into_any_element()
}

/// The packages of the workspace that ask for a dependency, as the 来自 column says them.
fn members_label(members: &[String]) -> SharedString {
    members.join("、").into()
}

/// A tag naming where a dependency comes from, in the color of what that is.
fn origin_cell(origin: &Origin, name: &str, theme: &Theme) -> AnyElement {
    let tag = match origin {
        Origin::CratesIo => Tag::secondary(),
        Origin::Registry { .. } | Origin::Git(_) => Tag::info(),
        Origin::Path => Tag::warning(),
    };
    div()
        .id(format!("origin/{name}"))
        .child(tag.outline().small().child(origin.label()))
        .text_color(theme.muted_foreground)
        .when_some(origin.location().map(SharedString::from), |this, tip| {
            this.tooltip(move |_, cx| cx.new(|_| Tooltip::new(tip.clone())).into())
        })
        .into_any_element()
}

impl ProjectPage {
    fn update(&mut self, name: &str, cx: &mut Context<Self>) {
        let only = [name.to_string()];
        self.state
            .update(cx, |state, cx| state.update_dependencies(Some(&only), cx));
    }

    /// Takes the dependencies `names` as far as they go: those the requirement already admits are
    /// brought up to date, and for the ones it does not, the new requirement is asked about first,
    /// since writing it changes a manifest and not just the lock file.
    fn upgrade(&mut self, names: &[String], window: &mut Window, cx: &mut Context<Self>) {
        let plan = self.state.read(cx).plan_upgrade(names);
        if let Some((name, message)) = plan.refused.first() {
            let message = tr!("project.upgrade.cannot", name = name, message = message);
            self.state.update(cx, |state, cx| state.warn(message, cx));
        }
        if plan.items.is_empty() {
            return;
        }
        if !plan.writes_manifests() {
            self.state
                .update(cx, |state, cx| state.update_dependencies(Some(names), cx));
            return;
        }
        self.confirm_upgrade(plan, window, cx);
    }

    /// Asks before the requirements of `plan` are written: what would be written, in which files,
    /// and that a command that fails puts them back.
    fn confirm_upgrade(&mut self, plan: Upgrade, window: &mut Window, cx: &mut Context<Self>) {
        let root = self
            .state
            .read(cx)
            .project
            .as_ref()
            .map_or_else(Default::default, |open| open.root.clone());
        let title = match plan.items.as_slice() {
            [only] => tr!("project.upgrade.title", name = only.dependency.name),
            many => tr!("project.upgrade.title_many", count = many.len()),
        };
        let mut lines = Vec::with_capacity(plan.items.len());
        let mut pinned = Vec::new();
        for item in &plan.items {
            lines.push(match &item.requirement {
                Some((before, after)) => tr!(
                    "project.upgrade.line",
                    name = item.dependency.name,
                    before = before,
                    after = after
                ),
                None => tr!(
                    "project.upgrade.update_line",
                    name = item.dependency.name,
                    locked = item.dependency.locked.clone().unwrap_or_default(),
                    target = item.target
                ),
            });
            if item.pinned {
                pinned.push(tr!(
                    "project.upgrade.pinned",
                    name = item.dependency.name,
                    requirement = item
                        .requirement
                        .as_ref()
                        .map(|(before, _)| before.clone())
                        .unwrap_or_else(|| item.dependency.requirement.clone())
                ));
            }
        }
        let files = plan
            .manifests(&root)
            .join(&tr!("common.enumeration_separator"));
        let state = self.state.clone();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (state, plan, files) = (state.clone(), plan.clone(), files.clone());
            alert
                .confirm()
                .title(title.clone())
                .description(
                    v_flex()
                        .gap_2()
                        .child(tr!("project.upgrade.body"))
                        .child(v_flex().gap_1().children(lines.clone()))
                        .children(pinned.clone())
                        .child(tr!("project.upgrade.write", files = files)),
                )
                .ok_text(tr!("common.upgrade"))
                .ok_variant(ButtonVariant::Warning)
                .cancel_text(tr!("common.cancel"))
                .on_ok(move |_, _, cx| {
                    state.update(cx, |state, cx| state.upgrade(plan.clone(), cx));
                    true
                })
        });
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use gpui_kit::{
        AnyWindowHandle, Bounds, ElementId, Pixels, TestAppContext, px, size, test::TestWindowExt,
    };

    use super::*;
    use crate::core::project::Info;
    use crate::ui::{
        state::RustState,
        test_support::{
            dependency_tree, fake_installation, open_window, project_state, snapshot_of,
        },
    };

    /// How wide the page is beside the sidebar in the window as it opens.
    const PAGE_WIDTH: f32 = 904.;

    /// The page of the project of `project_state`, in a window of its own.
    #[cfg(unix)]
    fn open(
        cx: &mut TestAppContext,
    ) -> (
        AnyWindowHandle,
        Entity<ProjectPage>,
        Entity<RustState>,
        PathBuf,
    ) {
        let home = fake_installation();
        let state = cx.update(|cx| {
            cx.new(|_| {
                let mut state = RustState::with_log(Vec::new());
                state.snapshot = Some(snapshot_of(&home, &[]));
                state.project = Some(project_state(&home));
                state
            })
        });
        let (window, page) = open_window(cx, size(px(PAGE_WIDTH), px(640.)), |window, cx| {
            cx.new(|cx| ProjectPage::new(&state, window, cx))
        });
        (window, page, state, home)
    }

    /// The dependencies picked, by name.
    fn picked(page: &Entity<ProjectPage>, cx: &mut TestAppContext) -> Vec<String> {
        cx.update(|cx| page.read(cx).picked.iter().cloned().collect())
    }

    /// The dependencies the table shows, by name, in the order it shows them.
    fn rows(page: &Entity<ProjectPage>, cx: &mut TestAppContext) -> Vec<String> {
        cx.update(|cx| {
            page.read(cx)
                .table
                .read(cx)
                .delegate()
                .rows
                .iter()
                .map(|row| row.dependency.name.clone())
                .collect()
        })
    }

    /// What the table shows once it has settled: what the button that updates the picked
    /// dependencies says, when there is one.
    fn button(window: AnyWindowHandle, cx: &mut TestAppContext) -> Option<String> {
        window
            .update(cx, |_, window, cx| {
                // The first frame fits the last column; the next ones draw the table as fitted.
                for _ in 0..3 {
                    window.render_frame(cx);
                }
                window
                    .try_find("update-picked")
                    .map(|found| found.label().unwrap_or_default().to_string())
            })
            .unwrap()
    }

    fn click(window: AnyWindowHandle, cx: &mut TestAppContext, id: impl Into<ElementId>) {
        window
            .update(cx, |_, window, cx| window.click(id, cx))
            .unwrap();
    }

    /// Whether the name of a package one level deeper in the tree starts [`INDENT`] further in
    /// than the one it hangs under, give or take what a chevron and a blank differ in width.
    fn hangs(deeper: Option<Pixels>, under: Option<Pixels>) {
        let (deeper, under) = (
            deeper.expect("the row shows"),
            under.expect("the row shows"),
        );
        assert!(
            (f32::from(deeper - under) - INDENT).abs() <= 3.,
            "{deeper:?} does not hang one level in from {under:?}"
        );
    }

    /// Where the name of the package in row `at` of the tree was laid out in the last frame, if
    /// the row shows.
    fn row(window: &mut Window, at: usize, cx: &mut App) -> Option<Pixels> {
        for _ in 0..3 {
            window.render_frame(cx);
        }
        window
            .try_find(("tree-name", at))
            .map(|found| found.bounds().left())
    }

    /// Where the query is marked in the name in row `at` of the tree, from left to right.
    fn marks(window: &mut Window, at: usize) -> Vec<Bounds<Pixels>> {
        window
            .within(("tree-name", at))
            .elements()
            .into_iter()
            .map(|found| found.bounds())
            .collect()
    }

    #[test]
    fn a_dependency_says_every_package_of_the_workspace_that_asks_for_it() {
        assert_eq!(members_label(&[]), "");
        assert_eq!(members_label(&["app".to_string()]), "app");
        assert_eq!(
            members_label(&["app".to_string(), "captions".to_string()]),
            "app、captions"
        );
    }

    #[gpui_kit::test]
    #[cfg(unix)]
    fn the_table_says_which_packages_of_the_workspace_ask_for_a_dependency(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let (window, page, state, home) = open(cx);
        state.update(cx, |state, cx| {
            let open = state.project.as_mut().expect("an open project");
            let Loadable::Loaded(info) = &mut open.info else {
                unreachable!()
            };
            let project = info.project.as_mut().expect("a project");
            // A dependency two of the packages ask for, and one only the root package asks for.
            project.dependencies[0].members = vec!["app".into(), "captions".into()];
            cx.notify();
        });
        page.update(cx, |page, cx| page.sync_rows(cx));
        let delegated = page.update(cx, |page, cx| {
            let delegate = page.table.read(cx).delegate();
            (delegate.cell_label(0, 2, cx), delegate.cell_label(1, 2, cx))
        });
        assert_eq!(
            delegated.0.as_deref(),
            Some("app、captions"),
            "both packages are said"
        );
        assert_eq!(
            delegated.1.as_deref(),
            Some("app"),
            "the one package is said"
        );
        // The column is laid out inside the table, not past its right edge.
        let (cell, table) = window
            .update(cx, |_, window, _| {
                let cell = window.find("members/0").bounds();
                let table = window.find("table").bounds();
                (cell, table)
            })
            .unwrap();
        assert!(cell.right() <= table.right(), "{cell:?} is past {table:?}");

        std::fs::remove_dir_all(&home).expect("to remove the fake toolchain");
    }

    #[gpui_kit::test]
    #[cfg(unix)]
    fn only_the_dependencies_with_a_newer_version_are_left_in_the_table(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (window, page, state, home) = open(cx);
        cx.run_until_parked();

        // Every dependency shows until it is asked for otherwise, the ones that can be updated
        // first; anyhow and serde have newer versions, serde one outside what the project asks for
        // as well.
        assert_eq!(
            rows(&page, cx),
            ["anyhow", "serde", "pathdep", "tool", "old"]
        );
        window
            .update(cx, |_, window, _| {
                assert_eq!(
                    window.find("only-outdated-dependencies").checked(),
                    Some(false)
                );
            })
            .unwrap();

        click(window, cx, "only-outdated-dependencies");
        assert_eq!(rows(&page, cx), ["anyhow", "serde"]);
        window
            .update(cx, |_, window, _| {
                assert_eq!(
                    window.find("only-outdated-dependencies").checked(),
                    Some(true)
                );
                assert!(window.try_find("members/1").is_some());
                assert!(window.try_find("members/3").is_none());
            })
            .unwrap();

        // All of them again, once it no longer is asked for.
        click(window, cx, "only-outdated-dependencies");
        assert_eq!(
            rows(&page, cx),
            ["anyhow", "serde", "pathdep", "tool", "old"]
        );

        // Which dependencies have a newer version is not known until the registries were asked,
        // so the switch has nothing to act on before that.
        state.update(cx, |state, cx| {
            if let Some(open) = state.project.as_mut() {
                open.updates = None;
            }
            cx.notify();
        });
        window
            .update(cx, |_, window, cx| {
                for _ in 0..3 {
                    window.render_frame(cx);
                }
                assert_eq!(
                    window.find("only-outdated-dependencies").disabled(),
                    Some(true)
                );
            })
            .unwrap();
        click(window, cx, "only-outdated-dependencies");
        // Nothing is known about any of them any more, so they are back in the order the project
        // lists them.
        assert_eq!(
            rows(&page, cx),
            ["anyhow", "pathdep", "serde", "tool", "old"]
        );

        std::fs::remove_dir_all(&home).expect("to remove the fake toolchain");
    }

    #[gpui_kit::test]
    #[cfg(unix)]
    fn dependencies_with_a_newer_version_are_picked_to_be_updated_together(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let (window, page, state, home) = open(cx);
        cx.run_until_parked();

        // Nothing is picked; what has no newer version, or no version locked, cannot be.
        assert_eq!(picked(&page, cx), Vec::<String>::new());
        assert_eq!(button(window, cx), None);
        window
            .update(cx, |_, window, _| {
                assert!(window.try_find("pick/pathdep").is_none());
                assert!(window.try_find("pick/old").is_none());
                assert!(window.try_find("pick/tool").is_none());
                assert_eq!(window.find("pick/anyhow").checked(), Some(false));
                assert_eq!(window.find("pick-outdated").checked(), Some(false));
                // What the header says of the project is said once each.
                for said in [
                    "project-edition",
                    "project-rust-version",
                    "project-license",
                    "project-toolchain",
                ] {
                    assert!(window.try_find(said).is_some(), "{said}");
                }
                assert!(window.try_find("project-workspace").is_none());
                // Each tab says what it shows, in words and not only by an icon.
                for at in [0usize, 1] {
                    let tab = window.find(at).bounds();
                    // (An icon on its own makes one 28px wide.)
                    assert!(tab.size.width >= px(44.), "tab {at} is {tab:?}");
                }
                // The newest version there is shows where the requirement does not admit it, and
                // only there.
                assert!(window.try_find("latest/serde").is_some());
                assert!(window.try_find("latest/anyhow").is_none());
            })
            .unwrap();

        // Picking one makes a button of it; the head of the column picks the rest.
        click(window, cx, "pick/serde");
        assert_eq!(picked(&page, cx), ["serde"]);
        assert_eq!(button(window, cx), Some("更新所选（1）".into()));
        click(window, cx, "pick-outdated");
        assert_eq!(picked(&page, cx), ["anyhow", "serde"]);
        assert_eq!(button(window, cx), Some("更新所选（2）".into()));
        // Once they all are, the head unpicks them.
        click(window, cx, "pick-outdated");
        assert_eq!(picked(&page, cx), Vec::<String>::new());

        // The button brings up to date the dependencies picked, in the order of the list.
        click(window, cx, "pick-outdated");
        click(window, cx, "update-picked");
        assert_eq!(
            cx.update(|cx| {
                state
                    .read(cx)
                    .job()
                    .map(|job| (job.title(), job.target().map(str::to_string)))
            }),
            Some(("正在更新依赖 anyhow（1/2）".into(), Some("anyhow".into())))
        );

        std::fs::remove_dir_all(&home).expect("to remove the fake toolchain");
    }

    #[gpui_kit::test]
    #[cfg(unix)]
    fn updating_one_dependency_by_its_button_runs_cargo_update_for_it(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (window, _page, state, home) = open(cx);
        cx.run_until_parked();

        // A dependency whose newer version the requirement admits is updated without asking.
        click(window, cx, "update/anyhow");

        assert_eq!(
            cx.update(|cx| {
                state.read(cx).job().map(|job| {
                    (
                        job.title(),
                        job.target().map(str::to_string),
                        job.command().args.clone(),
                    )
                })
            }),
            Some((
                "正在更新 anyhow 1.0.100 → 1.0.105".into(),
                Some("anyhow".into()),
                vec!["update".to_string(), "-p".to_string(), "anyhow".to_string()]
            ))
        );

        std::fs::remove_dir_all(&home).expect("to remove the fake toolchain");
    }

    /// A dependency whose newest version is beyond what its requirement asks for is upgraded only
    /// once the dialog is agreed with: the manifest is written then, and cargo is asked for the
    /// package by name, since the version it held is no longer one the requirement admits.
    #[gpui_kit::test]
    #[cfg(unix)]
    fn an_upgrade_asks_first_and_writes_the_requirement(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (window, _page, state, home) = open(cx);
        cx.run_until_parked();

        // A manifest of its own for the requirement to be written in.
        let dir = home.join("work").join("app");
        std::fs::create_dir_all(&dir).unwrap();
        let manifest = dir.join("Cargo.toml");
        let before = "[package]\nname = \"app\"\n\n[dependencies]\nserde = \"1.0\"\n";
        std::fs::write(&manifest, before).unwrap();
        state.update(cx, |state, cx| {
            if let Some(open) = state.project.as_mut() {
                open.root = dir.clone();
                if let Loadable::Loaded(info) = &mut open.info
                    && let Ok(project) = info.project.as_mut()
                {
                    project.root = dir.clone();
                    project.workspace_root = dir.clone();
                    for member in &mut project.members {
                        member.manifest = manifest.clone();
                    }
                }
            }
            cx.notify();
        });
        cx.run_until_parked();

        // Nothing is written until the dialog is agreed with.
        click(window, cx, "upgrade/serde");
        window
            .update(cx, |_, window, cx| {
                window.render_frame(cx);
                assert!(window.try_find("ok").is_some());
            })
            .unwrap();
        assert_eq!(std::fs::read_to_string(&manifest).unwrap(), before);
        assert!(!cx.update(|cx| state.read(cx).job().is_some()));

        // Agreeing with it writes the requirement, and then asks cargo for the package by name.
        click(window, cx, "ok");
        assert_eq!(
            std::fs::read_to_string(&manifest).unwrap(),
            "[package]\nname = \"app\"\n\n[dependencies]\nserde = \"2.0\"\n"
        );
        assert_eq!(
            cx.update(|cx| state
                .read(cx)
                .job()
                .map(|job| (job.title(), job.command().args.clone()))),
            Some((
                "正在升级 serde 的版本要求 1.0 → 2.0（2.0.1）".into(),
                vec!["update".to_string(), "-p".to_string(), "serde".to_string()],
            ))
        );

        std::fs::remove_dir_all(&home).expect("to remove the fake toolchain");
    }

    #[gpui_kit::test]
    #[cfg(unix)]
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
                // The last column's buttons end inside the border the table draws.
                let last = window.find("upgrade/serde").bounds();
                assert!(last.right() <= table.right() - px(8.));
                assert!(last.left() > table.right() - px(ACTIONS_WIDTH));
            })
            .unwrap();

        std::fs::remove_dir_all(&home).expect("to remove the fake toolchain");
    }

    /// A tree of `rows` packages, all but the first hanging right under the project.
    fn long_tree(rows: usize) -> crate::core::project::Tree {
        crate::core::project::Tree {
            entries: (0..rows)
                .map(|at| crate::core::project::tree::Entry {
                    depth: usize::from(at > 0),
                    name: if at == 0 {
                        "app".into()
                    } else {
                        format!("package-{at:03}")
                    },
                    version: "1.0.0".into(),
                    detail: None,
                    repeated: false,
                })
                .collect(),
            packages: rows,
            with_dev: true,
        }
    }

    /// Where what is found by `id` was laid out, once the page has settled.
    fn settled(
        window: AnyWindowHandle,
        cx: &mut TestAppContext,
        id: &'static str,
    ) -> Bounds<Pixels> {
        window
            .update(cx, |_, window, cx| {
                for _ in 0..6 {
                    window.render_frame(cx);
                }
                window.find(id).bounds()
            })
            .unwrap()
    }

    #[gpui_kit::test]
    #[cfg(unix)]
    fn the_count_stays_at_the_bottom_however_long_the_list(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (window, page, state, home) = open(cx);
        // Both lists are far longer than the page is tall.
        state.update(cx, |state, cx| {
            let open = state.project.as_mut().expect("an open project");
            open.tree = Some(Loadable::Loaded(long_tree(200)));
            open.tree_with_dev = true;
            let Loadable::Loaded(info) = &mut open.info else {
                unreachable!()
            };
            info.project.as_mut().unwrap().dependencies = (0..200)
                .map(|at| Dependency {
                    name: format!("dep-{at:03}"),
                    requirement: "^1".into(),
                    kinds: vec![crate::core::project::Kind::Normal],
                    origin: Origin::CratesIo,
                    members: vec!["app".into()],
                    locked: Some("1.0.0".into()),
                })
                .collect();
            cx.notify();
        });

        // The tree: as it opens, with every row open, and with all but the project closed.
        page.update(cx, |page, cx| page.show(Tab::Tree, cx));
        cx.run_until_parked();
        let count = settled(window, cx, "project-tree-count");
        assert_eq!(
            count.bottom(),
            px(640.),
            "the count ends at the bottom of the window"
        );
        for button in ["tree-expand-all", "tree-collapse-all"] {
            click(window, cx, button);
            assert_eq!(settled(window, cx, "project-tree-count"), count, "{button}");
        }
        window
            .update(cx, |_, window, _| {
                // What does not fit is left to scrolling: no row starts under the count.
                for at in 0..200usize {
                    if let Some(row) = window.try_find(("tree-row", at)) {
                        assert!(row.bounds().top() < count.top(), "row {at}");
                    }
                }
            })
            .unwrap();

        // The table of the dependencies likewise.
        page.update(cx, |page, cx| page.show(Tab::Dependencies, cx));
        cx.run_until_parked();
        let count = settled(window, cx, "project-dependency-count");
        assert_eq!(count.bottom(), px(640.));
        let table = window
            .update(cx, |_, window, _| window.find("table").bounds())
            .unwrap();
        assert_eq!(table.bottom(), count.top());

        std::fs::remove_dir_all(&home).expect("to remove the fake toolchain");
    }

    #[gpui_kit::test]
    #[cfg(unix)]
    fn the_tree_shows_each_package_under_whoever_depends_on_it(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (window, page, state, home) = open(cx);
        // The tree was read before the page looked at it, so no command is run for it.
        state.update(cx, |state, cx| {
            let open = state.project.as_mut().expect("an open project");
            open.tree = Some(Loadable::Loaded(dependency_tree()));
            open.tree_with_dev = true;
            cx.notify();
        });
        page.update(cx, |page, cx| page.show(Tab::Tree, cx));
        cx.run_until_parked();

        // The project and what it depends on directly are open; what hangs under those is not.
        let shown = |window: AnyWindowHandle, cx: &mut TestAppContext| -> Vec<usize> {
            window
                .update(cx, |_, window, cx| {
                    (0..10)
                        .filter(|at| row(window, *at, cx).is_some())
                        .collect()
                })
                .unwrap()
        };
        assert_eq!(shown(window, cx), [0, 1, 2, 3, 4, 5, 9]);
        window
            .update(cx, |_, window, cx| {
                // Each level hangs in further than the one above.
                hangs(row(window, 1, cx), row(window, 0, cx));
                hangs(row(window, 4, cx), row(window, 3, cx));
                hangs(row(window, 9, cx), row(window, 0, cx));
                // Nothing shows a package that is not shown.
                assert!(window.try_find(("tree-repeat", 8usize)).is_none());
            })
            .unwrap();

        // A row opens under a click: what hangs under it shows, closed as it was.
        click(window, cx, ("tree-row", 5usize));
        assert_eq!(shown(window, cx), [0, 1, 2, 3, 4, 5, 6, 7, 9]);
        click(window, cx, ("tree-row", 7usize));
        assert_eq!(shown(window, cx), [0, 1, 2, 3, 4, 5, 6, 7, 8, 9]);
        window
            .update(cx, |_, window, _| {
                // What `cargo tree` showed above says so.
                assert!(window.find(("tree-repeat", 8usize)).visible());
            })
            .unwrap();
        click(window, cx, ("tree-row", 3usize));
        assert_eq!(shown(window, cx), [0, 1, 2, 3, 9]);
        // … and opened again, what was open under it is open still.
        click(window, cx, ("tree-row", 3usize));
        assert_eq!(shown(window, cx), [0, 1, 2, 3, 4, 5, 6, 7, 8, 9]);

        // Every row opens, and every row but the project closes.
        click(window, cx, "tree-expand-all");
        assert_eq!(shown(window, cx), [0, 1, 2, 3, 4, 5, 6, 7, 8, 9]);
        click(window, cx, "tree-collapse-all");
        assert_eq!(shown(window, cx), [0]);
        click(window, cx, "tree-expand-all");

        // A filter leaves a package out together with the way down to it, which stays open.
        // The input says nothing on its own of a value set for it, so the tree is told.
        let type_filter = |window: AnyWindowHandle, cx: &mut TestAppContext, text: &'static str| {
            window
                .update(cx, |_, window, cx| {
                    page.update(cx, |page, cx| {
                        page.filter
                            .update(cx, |filter, cx| filter.set_value(text, window, cx));
                        page.sync_tree(cx);
                        cx.notify();
                    });
                })
                .unwrap();
        };
        type_filter(window, cx, "PROC-MACRO2");
        assert_eq!(shown(window, cx), [0, 1, 2, 3, 4, 5]);
        window
            .update(cx, |_, window, cx| {
                // app, serde, serde_derive, and under it proc-macro2, quote and proc-macro2 again.
                hangs(row(window, 5, cx), row(window, 3, cx));
                hangs(row(window, 5, cx), row(window, 4, cx));
                assert!(window.find(("tree-repeat", 5usize)).visible());
                // What was looked for is marked inside the name of each package it named, and in
                // none of the rows that are only the way down to them.
                for at in [3usize, 5] {
                    let (name, found) =
                        (window.find(("tree-name", at)).bounds(), marks(window, at));
                    assert_eq!(found.len(), 1, "row {at}");
                    assert!(name.left() <= found[0].left() && found[0].right() <= name.right());
                }
                for at in [0, 1, 2, 4] {
                    assert!(marks(window, at).is_empty(), "row {at}");
                }
            })
            .unwrap();

        // Each time it is in a name it is marked, in a row inside the name, and the name stays
        // one row of the tree.
        type_filter(window, cx, "E");
        assert_eq!(shown(window, cx), [0, 1, 2, 3, 4, 5]);
        window
            .update(cx, |_, window, cx| {
                // app, pathdep, serde, serde_core, serde_derive, quote: in each, as many times
                // as the letter is in it.
                for (at, times) in [(0, 0), (1, 1), (2, 2), (3, 3), (4, 4), (5, 1)] {
                    let name = window.find(("tree-name", at)).bounds();
                    let found = marks(window, at);
                    assert_eq!(found.len(), times, "row {at}");
                    if let Some((first, last)) = found.first().zip(found.last()) {
                        assert!(name.left() <= first.left(), "{found:?}");
                        assert!(last.right() <= name.right(), "{found:?}");
                    }
                    for pair in found.windows(2) {
                        assert!(pair[0].right() <= pair[1].left(), "{found:?}");
                    }
                }
                // What is around the marks hangs where it did, as high as any other row.
                hangs(row(window, 3, cx), row(window, 2, cx));
                let height = |at: usize| window.find(("tree-row", at)).bounds().size.height;
                assert_eq!(height(3), height(0));
            })
            .unwrap();

        // Without a filter nothing is marked, and the tree is as it was opened.
        type_filter(window, cx, "");
        assert_eq!(shown(window, cx), [0, 1, 2, 3, 4, 5, 6, 7, 8, 9]);
        window
            .update(cx, |_, window, _| {
                for at in 0..10usize {
                    assert!(marks(window, at).is_empty(), "row {at}");
                }
            })
            .unwrap();

        std::fs::remove_dir_all(&home).expect("to remove the fake toolchain");
    }

    #[test]
    fn each_row_hangs_under_the_last_row_before_it_that_is_less_deep() {
        let tree = dependency_tree();
        let parents: Vec<bool> = tree
            .entries
            .windows(2)
            .map(|pair| pair[1].depth == pair[0].depth + 1)
            .chain([false])
            .collect();
        let ids = |rows: &[TreeItem]| {
            rows.iter()
                .map(|row| row.id.to_string())
                .collect::<Vec<_>>()
        };
        let none = BTreeSet::new();
        let keys: Vec<String> = (0..tree.entries.len()).map(|at| at.to_string()).collect();

        // Open, every row hangs where the tree has it.
        let all = items(&tree.entries, &keys, &parents, &none, true);
        assert_eq!(all.len(), 1);
        let root = &all[0];
        assert!(root.is_expanded());
        assert_eq!(ids(&root.children), ["1", "2", "3", "9"]);
        let serde = &root.children[2];
        assert_eq!(ids(&serde.children), ["4", "5"]);
        let derive = &serde.children[1];
        assert_eq!(ids(&derive.children), ["6", "7"]);
        assert_eq!(ids(&derive.children[1].children), ["8"]);
        // A row nothing hangs under is never open, whatever is asked of it.
        assert!(!root.children[0].is_expanded());

        // Closed, every row still hangs where the tree has it: what is open only says what shows.
        let closed = items(&tree.entries, &keys, &parents, &none, false);
        assert_eq!((closed.len(), closed[0].children.len()), (1, 4));
        assert!(!closed[0].is_expanded());
        assert_eq!(ids(&closed[0].children[2].children), ["4", "5"]);

        // Open as far as the project's dependencies, and no further.
        let some = items(
            &tree.entries,
            &keys,
            &parents,
            &["0".to_string(), "3".to_string(), "6".to_string()]
                .into_iter()
                .collect(),
            false,
        );
        let opened: Vec<&str> = [&some[0]]
            .into_iter()
            .chain(&some[0].children)
            .chain(&some[0].children[2].children)
            .map(|row| {
                if row.is_expanded() {
                    row.id.as_ref()
                } else {
                    ""
                }
            })
            .filter(|id| !id.is_empty())
            .collect();
        assert_eq!(opened, ["0", "3"]);

        // A workspace is a tree of more than one project.
        let entry = |name: &str, depth: usize| Entry {
            depth,
            name: name.into(),
            version: "1.0.0".into(),
            detail: None,
            repeated: false,
        };
        let workspace = [entry("a", 0), entry("x", 1), entry("b", 0), entry("y", 1)];
        let workspace_keys: Vec<String> = (0..workspace.len()).map(|at| at.to_string()).collect();
        let both = items(
            &workspace,
            &workspace_keys,
            &[true, false, true, false],
            &none,
            true,
        );
        assert_eq!(ids(&both), ["0", "2"]);
        assert_eq!(ids(&both[0].children), ["1"]);
        assert_eq!(ids(&both[1].children), ["3"]);
    }

    fn toolchain(
        name: &str,
        rustc: Option<&str>,
        installed: bool,
        chosen_by: Option<&str>,
    ) -> ToolchainUse {
        ToolchainUse {
            name: name.into(),
            channel: name
                .strip_suffix("-aarch64-apple-darwin")
                .unwrap_or(name)
                .to_string(),
            rustc: rustc.map(str::to_string),
            chosen_by: chosen_by.map(PathBuf::from),
            installed,
            cargo: None,
        }
    }

    /// What the header says, as `(where it is, what it says)`.
    fn said(project: &Project, toolchain: &ToolchainUse) -> Vec<(&'static str, String)> {
        facts(project, toolchain)
            .into_iter()
            .map(|fact| (fact.id, fact.text))
            .collect()
    }

    #[test]
    fn the_header_says_what_the_project_is_built_with() {
        let home = fake_installation();
        let Info {
            project,
            toolchain: installed,
        } = match project_state(&home).info {
            Loadable::Loaded(info) => info,
            _ => unreachable!(),
        };
        let project = project.unwrap();
        let stable = ToolchainUse {
            cargo: None,
            ..installed
        };

        assert_eq!(
            said(&project, &stable),
            [
                ("project-edition", "edition 2024".to_string()),
                ("project-rust-version", "rust-version 1.85".to_string()),
                ("project-license", "MIT".to_string()),
                ("project-toolchain", "stable · rustc 1.100.0".to_string()),
            ]
        );
        // A toolchain the project names in a file is said to be so.
        let pinned = toolchain(
            "1.85.0-aarch64-apple-darwin",
            Some("1.85.0"),
            true,
            Some("/work/app/rust-toolchain.toml"),
        );
        assert_eq!(
            facts(&project, &pinned)
                .last()
                .map(|fact| fact.text.as_str()),
            Some("1.85.0")
        );
        assert_eq!(
            facts(&project, &pinned).last().unwrap().tip.as_deref(),
            Some("由 rust-toolchain.toml 指定")
        );
        // One that is not installed stands out, by the name it was asked for.
        let missing = toolchain("nightly", None, false, Some("/work/app/rust-toolchain"));
        let last = facts(&project, &missing).pop().unwrap();
        assert_eq!(last.text, "nightly 未安装");
        assert!(last.warning);
        assert_eq!(
            last.tip.as_deref(),
            Some("项目要求的工具链没有安装，用默认工具链的 cargo 读取")
        );
        // Without rustup there is no toolchain to speak of.
        let none = toolchain("", None, false, None);
        assert_eq!(said(&project, &none).len(), 3);

        // A workspace of its own says how many packages it is one of.
        let mut workspace = project.clone();
        workspace.package = None;
        workspace.members.push(workspace.members[0].clone());
        assert_eq!(
            said(&workspace, &stable),
            [
                ("project-workspace", "workspace".to_string()),
                ("project-members", "2 个成员".to_string()),
                ("project-toolchain", "stable · rustc 1.100.0".to_string()),
            ]
        );
        // A licence has as much room as a tag has.
        assert_eq!(clip("MIT"), "MIT");
        let long = "0123456789".repeat(5);
        assert_eq!(clip(&long).chars().count(), 32);
        assert!(clip(&long).ends_with('…'));
    }

    #[test]
    fn a_path_reads_shortest() {
        let home = std::env::var("HOME").expect("the tests run in a home");
        assert_eq!(shown_path(Path::new(&home)), "~");
        assert_eq!(
            shown_path(&Path::new(&home).join("w").join("app")),
            "~/w/app"
        );
        assert_eq!(shown_path(Path::new("/elsewhere/app")), "/elsewhere/app");
        // A directory that only starts like the home directory is not in it.
        assert_eq!(
            shown_path(Path::new(&format!("{home}-other/app"))),
            format!("{home}-other/app")
        );

        assert_eq!(directory_name(Path::new("/w/app")), "app");
        assert_eq!(directory_name(Path::new("/w/app/Cargo.toml")), "Cargo.toml");
        assert_eq!(directory_name(Path::new("/")), "/");
    }

    #[test]
    fn what_a_check_found_is_said_in_as_many_lines_as_it_takes() {
        // What the registries said of the project's dependencies: four were asked, one was passed
        // over, and one has a newer version its requirement does not admit.
        let home = fake_installation();
        let found = match project_state(&home).updates {
            Some(Loadable::Loaded(found)) => found,
            _ => unreachable!(),
        };
        assert_eq!((found.checked, found.skipped), (4, 1));

        let note = |found: &DependencyUpdates, outdated: usize| {
            check_notes(found, outdated)
                .into_iter()
                .map(|(tone, text)| (tone, text as String))
                .collect::<Vec<_>>()
        };
        let behind = "，1 个要改版本要求才能升级（另有 1 个来自 git 或本地目录，不参与检查）";
        assert_eq!(
            note(&found, 2),
            [(Tone::Muted, format!("上次检查：2 个依赖可以更新{behind}"))]
        );
        assert_eq!(
            note(&found, 0),
            [(Tone::Muted, format!("上次检查：4 个依赖都已是最新{behind}"))]
        );

        // What could not be asked is said, with why.
        let mut refused = found.clone();
        refused.checked = 0;
        refused.answered = 0;
        refused.skipped = 0;
        refused.found.clear();
        refused
            .failed
            .push(("tool".into(), "registry 要求登录".into()));
        assert_eq!(
            note(&refused, 0),
            [(
                Tone::Danger,
                "无法检查：tool（registry 要求登录）".to_string()
            )]
        );

        // One that could not be asked before any request was made is reported, and does not take
        // the ones that were asked and answered with it.
        let mut partly = found.clone();
        partly.checked = 2;
        partly.answered = 2;
        partly.skipped = 0;
        partly.found.clear();
        partly
            .failed
            .push(("tool".into(), "没有定义这个 registry".into()));
        assert_eq!(
            note(&partly, 0),
            [
                (Tone::Muted, "上次检查：2 个依赖都已是最新".to_string()),
                (
                    Tone::Danger,
                    "无法检查：tool（没有定义这个 registry）".to_string()
                ),
            ]
        );

        // Nothing from a registry leaves nothing to check.
        let none = DependencyUpdates {
            skipped: 3,
            ..Default::default()
        };
        assert_eq!(
            note(&none, 0),
            [(
                Tone::Muted,
                "没有可以检查的依赖：只有来自 registry 的依赖能查到新版本".to_string(),
            )]
        );
    }
}
