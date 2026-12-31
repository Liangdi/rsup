//! The window: a sidebar to pick a page, a top bar, the page above the terminal, and a status bar.

mod config;
mod crates;
mod overview;
mod project;
mod registry;
mod state;
mod terminal;
mod toolchains;
mod widgets;

use gpui_kit::{
    AnyElement, App, AppContext as _, Bounds, Context, Decorations, ElementId, Entity, FontWeight,
    PathPromptOptions, Pixels, Point, Styled, Subscription, TitlebarOptions, Window, WindowBounds,
    WindowOptions,
    component::{
        ActiveTheme, Collapsible, Disableable as _, Icon, IconName, Selectable as _, Sizable as _,
        Theme, ThemeMode, TitleBar, WindowExt,
        button::{Button, ButtonVariants as _},
        clipboard::Clipboard,
        empty::EmptyContent,
        h_flex,
        input::{Input, InputEvent, InputState},
        label::Label,
        notification::Notification,
        resizable::{resizable_panel, v_resizable},
        scroll::ScrollableElement as _,
        sidebar::{
            Sidebar, SidebarGroup, SidebarItem, SidebarMenu, SidebarMenuItem, SidebarToggleButton,
        },
        spinner::Spinner,
        status_bar::StatusBar,
        switch::Switch,
        tag::Tag,
        v_flex,
    },
    div, point,
    prelude::*,
    px, size,
};

use std::path::PathBuf;

use crate::core::{RegistrySource, recent};
use crate::{i18n, tr};
use config::ConfigPage;
use crates::CratesPage;
use gpui_kit::TestSupportExt as _;
use gpui_kit::assets::IconName as CatalogIcon;
use overview::OverviewPage;
use project::{ProjectPage, directory_name, shown_path};
use registry::RegistryPage;
use state::{DirSize, Event, Loadable, Outcome, RustState, format_elapsed};
use terminal::TerminalView;
use toolchains::ToolchainsPage;
use widgets::{ellipsis, progress_bar, registry_tag};

/// How high the terminal opens under the page.
const TERMINAL_HEIGHT: Pixels = px(280.);

/// The name of the window: what the system shows for it, and what the title bar says where rsup
/// draws its own.
const TITLE: &str = "rsup";

// The icons the UI asks for that the component bundle does not carry, `X` and `Eraser` among
// them: an icon served by nothing is drawn as nothing at all, with no sign that it is missing.
gpui_kit::assets::icon_assets!(PageIcons, [Eraser, KeyRound, ListTree, Package, Trash, X]);

/// The icons of the pages: those few, then the component's own.
pub(crate) struct AppAssets;

impl gpui_kit::AssetSource for AppAssets {
    fn load(&self, path: &str) -> gpui_kit::Result<Option<std::borrow::Cow<'static, [u8]>>> {
        if let Some(bytes) = PageIcons.load(path)? {
            return Ok(Some(bytes));
        }
        gpui_kit::assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> gpui_kit::Result<Vec<gpui_kit::SharedString>> {
        let mut paths = gpui_kit::assets::Assets.list(path)?;
        paths.extend(PageIcons.list(path)?);
        paths.sort();
        paths.dedup();
        Ok(paths)
    }
}

/// Starts the application and opens the window, on the project in `directory` when one was named
/// on the command line.
pub fn launch(directory: Option<PathBuf>) {
    gpui_kit::application().with_assets(AppAssets).run(|cx| {
        gpui_kit::init(cx);
        #[cfg(target_os = "macos")]
        show_dock_icon();
        open(cx, directory);
    });
}

/// macOS takes an app's icon from its bundle, so an executable run on its own has none.
#[cfg(target_os = "macos")]
fn show_dock_icon() {
    use objc2::{AnyThread, MainThreadMarker};
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::NSData;

    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let data = NSData::with_bytes(include_bytes!("../../assets/icon.icns"));
    if let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) {
        unsafe { NSApplication::sharedApplication(mtm).setApplicationIconImage(Some(&image)) };
    }
}

/// The pages the sidebar switches between.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Page {
    Overview,
    /// The Cargo project that is open, and until there is one, the way to open one.
    Project,
    Toolchains,
    Crates,
    Registry,
    Config,
}

impl Page {
    /// The sidebar's sections, top to bottom: the title a group of pages is listed under, and
    /// the pages in it. The first section is the two pages that have no title over them.
    const SECTIONS: [(&str, &[Page]); 3] = [
        ("", &[Page::Overview, Page::Project]),
        ("nav.section.environment", &[Page::Toolchains, Page::Crates]),
        ("nav.section.sources", &[Page::Registry, Page::Config]),
    ];

    /// The page's name, in the language the interface speaks.
    fn title(self) -> String {
        let key = match self {
            Page::Overview => "nav.overview",
            Page::Project => "nav.project",
            Page::Toolchains => "nav.toolchains",
            Page::Crates => "nav.crates",
            Page::Registry => "nav.registry",
            Page::Config => "nav.config",
        };
        tr!(key)
    }

    /// What the page is for, in a line under its title.
    fn subtitle(self) -> String {
        let key = match self {
            Page::Overview => "subtitle.overview",
            Page::Project => "subtitle.project",
            Page::Toolchains => "subtitle.toolchains",
            Page::Crates => "subtitle.crates",
            Page::Registry => "subtitle.registry",
            Page::Config => "subtitle.config",
        };
        tr!(key)
    }

    fn icon(self) -> Icon {
        match self {
            Page::Overview => Icon::new(IconName::LayoutDashboard),
            Page::Project => Icon::new(gpui_kit::assets::IconName::Package),
            Page::Toolchains => Icon::new(IconName::Cpu),
            Page::Crates => Icon::new(IconName::SquareTerminal),
            Page::Registry => Icon::new(gpui_kit::assets::IconName::KeyRound),
            Page::Config => Icon::new(IconName::Settings),
        }
    }
}

/// One row of the sidebar: a section of pages on its own, or a titled group of them.
///
/// The sidebar takes one kind of child, and the two are different types; this is the one that
/// lets a page stand on its own above the groups.
#[derive(Clone)]
enum NavItem {
    // Boxed: a section is rebuilt on every frame, and the two are far from the same size.
    Menu(Box<SidebarMenu>),
    Group(Box<SidebarGroup<SidebarMenu>>),
}

impl Collapsible for NavItem {
    fn is_collapsed(&self) -> bool {
        match self {
            NavItem::Menu(menu) => menu.is_collapsed(),
            NavItem::Group(group) => group.is_collapsed(),
        }
    }

    fn collapsed(self, collapsed: bool) -> Self {
        match self {
            NavItem::Menu(menu) => NavItem::Menu(Box::new(menu.collapsed(collapsed))),
            NavItem::Group(group) => NavItem::Group(Box::new(group.collapsed(collapsed))),
        }
    }
}

impl SidebarItem for NavItem {
    fn render(
        self,
        id: impl Into<ElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> impl IntoElement {
        match self {
            NavItem::Menu(menu) => (*menu).render(id, window, cx).into_any_element(),
            NavItem::Group(group) => (*group).render(id, window, cx).into_any_element(),
        }
    }
}

/// Opens the main window, on the project in `directory` when one was named.
pub fn open(cx: &mut App, directory: Option<PathBuf>) {
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(centered(cx))),
        titlebar: Some(TitlebarOptions {
            title: Some(TITLE.into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    // On macOS an app otherwise stays open once its last window closes.
    cx.set_quit_mode(gpui_kit::QuitMode::LastWindowClosed);

    gpui_kit::open_window(options, cx, |window, cx| {
        Theme::sync_system_appearance(Some(window), cx);
        cx.new(|cx| Workbench::new(window, cx, directory))
    })
    .detach_and_log_err(cx);
}

/// Where the main window opens: in the middle of the primary display.
fn centered(cx: &App) -> Bounds<Pixels> {
    let wanted = size(px(1120.), px(740.));
    let Some(display) = cx.primary_display() else {
        return Bounds {
            origin: Point::default(),
            size: wanted,
        };
    };
    let visible = display.visible_bounds();
    let size = wanted.min(&visible.size);
    let center = visible.center();
    Bounds::new(
        point(center.x - size.width / 2., center.y - size.height / 2.),
        size,
    )
}

/// The root view: it owns the shared state and the pages, and draws everything around them.
pub struct Workbench {
    state: Entity<RustState>,
    page: Page,
    sidebar_collapsed: bool,
    search: Entity<InputState>,
    overview: Entity<OverviewPage>,
    toolchains: Entity<ToolchainsPage>,
    crates: Entity<CratesPage>,
    project: Entity<ProjectPage>,
    registry: Entity<RegistryPage>,
    config: Entity<ConfigPage>,
    terminal: Entity<TerminalView>,
    #[allow(dead_code)]
    subscriptions: Vec<Subscription>,
}

impl Workbench {
    fn new(window: &mut Window, cx: &mut Context<Self>, directory: Option<PathBuf>) -> Self {
        let state = cx.new(|cx| RustState::new(directory, cx));
        Self::around(state, window, cx)
    }

    /// The window around `state`: the pages read it, and the terminal follows its jobs.
    fn around(state: Entity<RustState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search =
            cx.new(|cx| InputState::new(window, cx).placeholder(tr!("crates.search.placeholder")));
        let terminal = cx.new(|cx| TerminalView::new(&state, cx));
        let overview = cx.new(|cx| OverviewPage::new(&state, cx));
        let toolchains = cx.new(|cx| ToolchainsPage::new(&state, window, cx));
        let crates = cx.new(|cx| CratesPage::new(&state, window, cx));
        let project = cx.new(|cx| ProjectPage::new(&state, window, cx));
        let registry = cx.new(|cx| RegistryPage::new(&state, window, cx));
        let config = cx.new(|cx| ConfigPage::new(&state, window, cx));

        let mut this = Self {
            state,
            page: Page::Overview,
            sidebar_collapsed: false,
            search,
            overview,
            toolchains,
            crates,
            project,
            registry,
            config,
            terminal,
            subscriptions: Vec::new(),
        };
        this.subscriptions
            .push(cx.observe(&this.state, |this, state, cx| {
                let running_for = state.read(cx).job().map(|job| job.elapsed());
                this.terminal
                    .update(cx, |terminal, cx| terminal.watch(running_for, cx));
                cx.notify();
            }));
        // Whether the terminal takes its place under the page is its own to say.
        this.subscriptions
            .push(cx.observe(&this.terminal, |_, _, cx| cx.notify()));
        this.subscriptions.push(cx.subscribe_in(
            &this.state,
            window,
            |this, _, event: &Event, window, cx| this.react(event, window, cx),
        ));
        this.subscriptions.push(cx.subscribe(
            &this.search,
            |this, search, event: &InputEvent, cx| {
                if let InputEvent::Change = event {
                    let query = search.read(cx).value().to_string();
                    this.state
                        .update(cx, |state, cx| state.set_query(query, cx));
                }
            },
        ));
        this
    }

    /// Switches the interface to the language `tag`, and redraws everything in it.
    ///
    /// What is drawn is read again on the next frame, but a field's placeholder is part of the
    /// field itself, made once with the window: those are made again, with what was typed in them.
    fn set_language(&mut self, tag: &'static str, window: &mut Window, cx: &mut Context<Self>) {
        if i18n::is(tag) {
            return;
        }
        i18n::set(tag);
        widgets::relabel(
            &mut self.search,
            tr!("crates.search.placeholder"),
            window,
            cx,
        );
        self.toolchains
            .update(cx, |page, cx| page.relabel(window, cx));
        self.project.update(cx, |page, cx| page.relabel(window, cx));
        self.registry
            .update(cx, |page, cx| page.relabel(window, cx));
        cx.refresh_windows();
        cx.notify();
    }

    fn select(&mut self, page: Page, cx: &mut Context<Self>) {
        if self.page != page {
            self.page = page;
            cx.notify();
        }
    }

    /// Reads the installation again; the state reads the open project again once it has.
    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| state.refresh(cx));
    }

    /// Lets the user pick the directory of a Cargo project, and makes it the open one.
    fn choose_project(&self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(tr!("project.pick.directory").into()),
        });
        let state = self.state.clone();
        cx.spawn_in(window, async move |this, cx| {
            // `Ok(None)`: the user thought better of it.
            let Some(path) = picked
                .await
                .ok()
                .and_then(|picked| picked.ok())
                .flatten()
                .and_then(|paths| paths.into_iter().next())
            else {
                return;
            };
            _ = this.update(cx, |this, cx| {
                let opened = crate::core::project::find(&path);
                state.update(cx, |state, cx| match &opened {
                    Some(root) => state.open_project(root.clone(), cx),
                    None => cx.emit(Event::Notice {
                        message: tr!("project.not_a_project", path = path.display()),
                        error: true,
                    }),
                });
                if opened.is_some() {
                    this.select(Page::Project, cx);
                }
            });
        })
        .detach();
    }

    /// Shows what the state reports: how a command ended, or how a change went.
    fn react(&mut self, event: &Event, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            Event::JobEnded(outcome) => {
                self.terminal
                    .update(cx, |terminal, cx| terminal.job_ended(outcome, cx));
                match outcome {
                    Outcome::Done(message) => {
                        window.push_notification(Notification::success(message.clone()), cx);
                    }
                    Outcome::Cancelled(subject) => {
                        window.push_notification(
                            Notification::warning(tr!("notice.cancelled", subject = subject)),
                            cx,
                        );
                    }
                    Outcome::Failed { message, output } => {
                        show_failure(window, cx, message, output);
                    }
                }
            }
            Event::Notice { message, error } => {
                let note = if *error {
                    Notification::error(message.clone()).title(tr!("notice.failed.title"))
                } else {
                    Notification::success(message.clone())
                };
                window.push_notification(note, cx);
            }
        }
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity();
        let collapsed = self.sidebar_collapsed;
        let dark = cx.theme().is_dark();
        let theme_label = if dark {
            tr!("app.theme.to_light")
        } else {
            tr!("app.theme.to_dark")
        };
        let theme_icon = if dark { IconName::Sun } else { IconName::Moon };
        let toggle_sidebar = SidebarToggleButton::new().collapsed(collapsed).on_click({
            let view = view.clone();
            move |_, _, cx| {
                view.update(cx, |this, cx| {
                    this.sidebar_collapsed = !this.sidebar_collapsed;
                    cx.notify();
                })
            }
        });
        // Collapsed, the switch has no room for its label: the icon alone says what it does.
        let toggle_theme = if collapsed {
            Button::new("toggle-theme")
                .ghost()
                .small()
                .icon(Icon::new(theme_icon))
                .tooltip(theme_label)
                .on_click(cx.listener(|_, _, window, cx| {
                    let mode = if cx.theme().is_dark() {
                        ThemeMode::Light
                    } else {
                        ThemeMode::Dark
                    };
                    Theme::change(mode, Some(window), cx);
                }))
                .into_any_element()
        } else {
            h_flex()
                .w_full()
                .gap_2()
                .items_center()
                .child(
                    Icon::new(theme_icon)
                        .small()
                        .text_color(cx.theme().sidebar_foreground.opacity(0.8)),
                )
                .child(Label::new(tr!("app.theme.dark")).text_sm())
                .child(div().flex_1())
                .child(
                    Switch::new("toggle-theme")
                        .small()
                        .checked(dark)
                        .accessibility_label(theme_label)
                        .on_click(|checked: &bool, window, cx| {
                            let mode = if *checked {
                                ThemeMode::Dark
                            } else {
                                ThemeMode::Light
                            };
                            Theme::change(mode, Some(window), cx);
                        }),
                )
                .into_any_element()
        };
        // Collapsed, the language switch has room for one name only: the one it would turn to.
        let toggle_language = if collapsed {
            let (to, name) = if i18n::is(i18n::ZH_CN) {
                (i18n::EN, "EN")
            } else {
                (i18n::ZH_CN, "中")
            };
            Button::new("toggle-language")
                .ghost()
                .small()
                .label(name)
                .tooltip(tr!("app.language.toggle"))
                .on_click(cx.listener(move |this, _, window, cx| this.set_language(to, window, cx)))
                .into_any_element()
        } else {
            h_flex()
                .w_full()
                .gap_2()
                .items_center()
                .child(Label::new(tr!("app.language.label")).text_sm())
                .child(div().flex_1())
                .child(
                    Button::new("language-zh-cn")
                        .ghost()
                        .xsmall()
                        .label("中文")
                        .selected(i18n::is(i18n::ZH_CN))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.set_language(i18n::ZH_CN, window, cx)
                        })),
                )
                .child(
                    Button::new("language-en")
                        .ghost()
                        .xsmall()
                        .label("English")
                        .selected(i18n::is(i18n::EN))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.set_language(i18n::EN, window, cx)
                        })),
                )
                .into_any_element()
        };
        let item = |page: Page| {
            let view = view.clone();
            SidebarMenuItem::new(page.title())
                .icon(Icon::new(page.icon()))
                .active(self.page == page)
                .on_click(move |_, _, cx| view.update(cx, |this, cx| this.select(page, cx)))
        };
        // What you look at, what is installed on the machine, and what decides where packages
        // come from: the pages read in that order.
        let sections = Page::SECTIONS.map(|(title, pages)| {
            let menu = SidebarMenu::new().children(pages.iter().map(|page| item(*page)));
            if title.is_empty() {
                NavItem::Menu(Box::new(menu))
            } else {
                NavItem::Group(Box::new(SidebarGroup::new(tr!(title)).children([menu])))
            }
        });

        Sidebar::new("rsup-sidebar")
            .w(px(224.))
            .collapsible(true)
            .collapsed(collapsed)
            .header(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_2()
                    .child(toggle_sidebar)
                    .when(!collapsed, |this| {
                        this.child(
                            v_flex()
                                .gap_0p5()
                                .child(
                                    Label::new("rsup")
                                        .text_base()
                                        .font_weight(FontWeight::SEMIBOLD),
                                )
                                .child(
                                    Label::new(tr!("app.tagline"))
                                        .text_xs()
                                        .text_color(cx.theme().sidebar_foreground.opacity(0.7)),
                                ),
                        )
                    }),
            )
            .children(sections)
            .footer(v_flex().gap_2().child(toggle_language).child(toggle_theme))
    }

    fn render_top_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let (busy, project_open) = {
            let state = self.state.read(cx);
            // A project with a command running is not closed under it.
            (
                state.refreshing || state.job().is_some(),
                state.project.is_some(),
            )
        };
        let title = self.page.title();

        h_flex()
            .w_full()
            .h(px(60.))
            .flex_shrink_0()
            .items_center()
            .gap_4()
            .px_5()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                v_flex()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        Label::new(title)
                            .text_base()
                            .font_weight(FontWeight::SEMIBOLD),
                    )
                    .child(
                        Label::new(self.page.subtitle())
                            .text_xs()
                            .text_color(cx.theme().muted_foreground),
                    ),
            )
            .child(div().flex_1())
            // What opens and closes is the project, so only its own page offers the two: on the
            // pages about the installation they would be in the way of what those pages are for.
            .when(self.page == Page::Project, |this| {
                this.child(
                    Button::new("open-project")
                        .ghost()
                        .small()
                        .icon(Icon::new(IconName::FolderOpen))
                        .tooltip(if project_open {
                            tr!("project.open.other")
                        } else {
                            tr!("project.open.label")
                        })
                        .on_click(
                            cx.listener(|this, _, window, cx| this.choose_project(window, cx)),
                        ),
                )
                .when(project_open, |this| {
                    this.child(
                        Button::new("close-project")
                            .ghost()
                            .small()
                            .icon(Icon::new(CatalogIcon::X))
                            .disabled(busy)
                            .tooltip(if busy {
                                tr!("project.close.busy")
                            } else {
                                tr!("project.close.label")
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |state, cx| state.close_project(cx));
                            })),
                    )
                })
            })
            .when(self.page == Page::Crates, |this| {
                this.child(
                    div()
                        .w(px(320.))
                        .child(Input::new(&self.search).small().prefix(IconName::Search)),
                )
            })
            .child(
                Button::new("refresh")
                    .ghost()
                    .small()
                    .icon(Icon::new(IconName::RefreshCw))
                    .loading(busy)
                    .tooltip(tr!("common.refresh"))
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            )
    }

    fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.state.read(cx);
        let terminal_open = self.terminal.read(cx).is_open();
        let mut bar = StatusBar::new();

        // Without a configuration file nothing replaces the crates.io index.
        let registry = state
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.config.as_ref().ok())
            .map(|config| match config {
                Some(config) => &config.registry,
                None => &RegistrySource::Official,
            });
        let toolchain = state
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.toolchains.as_ref().ok())
            .and_then(|toolchains| toolchains.primary());

        let mut tasks: Vec<String> = Vec::new();
        if state.refreshing {
            tasks.push(tr!("status.reading.environment"));
        }
        // Measuring starts only once there is a snapshot to measure from.
        let measuring = state.snapshot.is_some() && state.disk.rustup_home == DirSize::Measuring;
        if measuring {
            tasks.push(tr!("status.reading.disk"));
        }
        if state
            .details
            .values()
            .any(|details| matches!(details, Loadable::Loading))
        {
            tasks.push(tr!("status.reading.details"));
        }

        if let Some(toolchain) = toolchain {
            bar = bar
                .left(tr!("status.default_toolchain"))
                .left(Tag::primary().small().child(toolchain.name.clone()));
        }
        if let Some(registry) = registry {
            bar = bar
                .left(tr!("status.registry"))
                .left(registry_tag(registry).small().child(registry.label()));
        }
        if let Some(job) = state.job() {
            let progress = job.report();
            let overall = progress.overall();
            // The newest line is what the command wrote last: whatever rustup or cargo is doing.
            let latest = job
                .output()
                .last()
                .cloned()
                .unwrap_or_else(|| tr!("status.starting"));
            bar = bar
                .right(Spinner::new().xsmall())
                // Wide enough for the name of the batch, the crate it is on, and the count.
                .right(ellipsis(progress.title).max_w(px(260.)))
                // How far it has got, as a bar: of the batch, and of the command running now when
                // that one counts what is left of it.
                .right(progress_bar("job-progress-bar", overall, 72.))
                // What the command is doing now, and how far it has got; what it last wrote when
                // its output says nothing of that.
                .right(match progress.phase {
                    Some(phase) => ellipsis(phase)
                        .max_w(px(160.))
                        .text_color(cx.theme().muted_foreground),
                    None => ellipsis(latest)
                        .max_w(px(240.))
                        .text_color(cx.theme().muted_foreground),
                })
                .when(progress.failed > 0, |bar| {
                    bar.right(
                        ellipsis(tr!("status.job.failed", count = progress.failed))
                            .max_w(px(110.))
                            .text_color(cx.theme().danger),
                    )
                })
                .right(
                    div()
                        .font_family(cx.theme().mono_font_family.clone())
                        .child(format_elapsed(progress.elapsed)),
                )
                .right(
                    Button::new("cancel-job")
                        .ghost()
                        .small()
                        .label(tr!("common.cancel"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.update(cx, |state, cx| state.cancel_job(cx));
                        })),
                );
        } else if !tasks.is_empty() {
            bar = bar.right(Spinner::new().xsmall()).right(tr!(
                "status.refreshing",
                tasks = tasks.join(&tr!("common.enumeration_separator"))
            ));
        }
        bar.right(
            Button::new("toggle-terminal")
                .ghost()
                .small()
                .icon(Icon::new(if terminal_open {
                    IconName::PanelBottom
                } else {
                    IconName::PanelBottomOpen
                }))
                .selected(terminal_open)
                .tooltip(if terminal_open {
                    tr!("status.terminal.hide")
                } else {
                    tr!("status.terminal.show")
                })
                .on_click(cx.listener(|this, _, _, cx| {
                    this.terminal.update(cx, |terminal, cx| terminal.toggle(cx))
                })),
        )
    }
}

/// A dialog that says why a command failed, with everything it wrote, and a button that takes it
/// away to be pasted somewhere else.
fn show_failure(window: &mut Window, cx: &mut App, message: &str, output: &[String]) {
    let theme = cx.theme().clone();
    let message = message.to_string();
    let output = output.to_vec();
    // What the button copies: what went wrong, then what the command wrote.
    let taken = if output.is_empty() {
        message.clone()
    } else {
        format!("{message}\n\n{}", output.join("\n"))
    };
    window.open_dialog(cx, move |dialog, _, _| {
        dialog
            .title(tr!("dialog.failure.title"))
            .child(
                v_flex()
                    .gap_3()
                    .child(
                        h_flex()
                            .items_start()
                            .gap_2()
                            .text_color(theme.danger)
                            // The mark sits on the line the message begins with, as it does in a
                            // note under a toolbar.
                            .child(
                                div()
                                    .id("failure-mark")
                                    .test_support()
                                    .h(widgets::LINE)
                                    .flex()
                                    .items_center()
                                    .child(Icon::new(IconName::CircleAlert).small()),
                            )
                            .child(
                                div()
                                    .id("failure-message")
                                    .test_support()
                                    .flex_1()
                                    .min_w_0()
                                    .line_height(widgets::LINE)
                                    .child(message.clone()),
                            ),
                    )
                    .child(
                        Label::new(tr!("dialog.failure.output", lines = output.len()))
                            .text_xs()
                            .text_color(theme.muted_foreground),
                    )
                    .child(
                        div()
                            .id("failure-output")
                            .min_h(px(80.))
                            .max_h(px(320.))
                            .overflow_y_scrollbar()
                            .p_3()
                            .rounded(theme.radius)
                            .bg(theme.muted)
                            .font_family(theme.mono_font_family.clone())
                            .text_xs()
                            .children(output.iter().cloned().map(|line| div().child(line))),
                    ),
            )
            .footer(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap_2()
                    .child(
                        Clipboard::new("copy-failure")
                            .small()
                            .label(tr!("common.copy"))
                            .value(taken.clone())
                            .tooltip(tr!("dialog.failure.copy")),
                    )
                    .child(
                        Button::new("close-failure")
                            .small()
                            .label(tr!("common.close"))
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    ),
            )
    });
}

/// The project's page while no project is open: how to come by one, and which ones came before.
fn no_project(state: &Entity<RustState>, cx: &mut Context<Workbench>) -> AnyElement {
    let recent: Vec<PathBuf> = {
        let state = state.read(cx);
        // A directory that is gone — a project deleted or on a drive not plugged in — is left out.
        state
            .recent
            .projects
            .iter()
            .filter(|root| root.is_dir())
            .take(recent::KEPT)
            .cloned()
            .collect()
    };
    let mut content = EmptyContent::new().child(
        Button::new("choose-project")
            .primary()
            .label(tr!("project.none.choose"))
            .on_click(cx.listener(|this, _, window, cx| this.choose_project(window, cx))),
    );
    if !recent.is_empty() {
        content = content.child(recent_projects(state, &recent, cx));
    }
    widgets::empty_state(
        gpui_kit::assets::IconName::Package,
        tr!("project.none.title"),
        tr!("project.none.body"),
    )
    .content(content)
    .into_any_element()
}

/// The projects opened before, newest first, each one a click away from being open again.
fn recent_projects(
    state: &Entity<RustState>,
    roots: &[PathBuf],
    cx: &mut Context<Workbench>,
) -> AnyElement {
    let theme = cx.theme().clone();
    v_flex()
        .w(px(440.))
        .gap_0p5()
        .child(
            div()
                .px_3()
                .pb_1()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(tr!("project.recent")),
        )
        .children(roots.iter().enumerate().map(|(at, root)| {
            let root = root.clone();
            let path = root.clone();
            let state = state.clone();
            h_flex()
                .id(("recent-project", at))
                .test_support()
                .gap_2()
                .items_center()
                .px_3()
                .py_2()
                .rounded(theme.radius)
                .cursor_pointer()
                .hover(|style| style.bg(theme.muted))
                .child(Icon::new(CatalogIcon::Package).text_color(theme.muted_foreground))
                .child(
                    v_flex()
                        .gap_0p5()
                        .min_w_0()
                        .child(Label::new(directory_name(&root)).text_sm())
                        .child(
                            ellipsis(shown_path(&root))
                                .text_xs()
                                .text_color(theme.muted_foreground),
                        ),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    state.update(cx, |state, cx| state.open_project(path.clone(), cx));
                    this.select(Page::Project, cx);
                }))
        }))
        .into_any_element()
}

/// Whether rsup has to draw the title bar of its window itself.
///
/// macOS and Windows always give a window a title bar, and so does Linux wherever the window
/// manager draws it. The Wayland compositor of GNOME, like every other that leaves the title bar
/// to the application, draws none: there a window without its own has neither a title nor a way
/// to be closed.
fn owns_title_bar(window: &Window) -> bool {
    matches!(window.window_decorations(), Decorations::Client { .. })
}

/// The title bar rsup draws where the system draws none.
fn title_bar() -> impl IntoElement {
    TitleBar::new().child(
        // In the middle, where GNOME puts the title of a window.
        div().w_full().text_center().child(TITLE),
    )
}

impl Render for Workbench {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let page = match self.page {
            Page::Overview => self.overview.clone().into_any_element(),
            Page::Toolchains => self.toolchains.clone().into_any_element(),
            Page::Crates => self.crates.clone().into_any_element(),
            Page::Project => match self.state.read(cx).project {
                Some(_) => self.project.clone().into_any_element(),
                None => no_project(&self.state, cx),
            },
            Page::Registry => self.registry.clone().into_any_element(),
            Page::Config => self.config.clone().into_any_element(),
        };

        let terminal_open = self.terminal.read(cx).is_open();
        v_flex()
            .size_full()
            .when(owns_title_bar(window), |this| this.child(title_bar()))
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .child(self.render_sidebar(cx))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .child(self.render_top_bar(cx))
                            .child(
                                // The page and the terminal share this space; the line between
                                // them is dragged.
                                div().flex_1().min_h_0().child(
                                    v_resizable("workspace")
                                        .child(resizable_panel().child(page))
                                        // Fixed, so that it opens and stays as high as asked:
                                        // the page takes what is left. The panel is only there
                                        // while the terminal is: a panel that starts hidden comes
                                        // back at its smallest height, not at the one asked for.
                                        .when(terminal_open, |this| {
                                            this.child(
                                                resizable_panel()
                                                    .size(TERMINAL_HEIGHT)
                                                    .fixed()
                                                    .child(self.terminal.clone()),
                                            )
                                        }),
                                ),
                            )
                            .child(self.render_status_bar(cx)),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::{
        AnyWindowHandle, App, Bounds, Decorations, ElementId, Entity, Pixels, TestAppContext,
        Tiling, Window, component::window_paddings, point, px, size, test::TestWindowExt,
    };

    use super::*;
    use crate::ui::test_support::{fake_installation, project_state, snapshot_of};
    use state::LogLine;

    /// The window around a state that holds only `log`, in a window of its own.
    fn open(cx: &mut TestAppContext, log: Vec<LogLine>) -> (AnyWindowHandle, Entity<Workbench>) {
        let state = cx.update(|cx| cx.new(|_| RustState::with_log(log)));
        around(cx, state)
    }

    /// The window around `state`, in a window of its own.
    fn around(
        cx: &mut TestAppContext,
        state: Entity<RustState>,
    ) -> (AnyWindowHandle, Entity<Workbench>) {
        test_support::open_window(cx, size(px(900.), px(640.)), |window, cx| {
            cx.new(|cx| Workbench::around(state.clone(), window, cx))
        })
    }

    /// Where the terminal's lines show once a frame is drawn, if the terminal shows.
    fn terminal_body(window: &mut Window, cx: &mut App) -> Option<Bounds<Pixels>> {
        window.render_frame(cx);
        window.try_find("terminal-log").map(|found| found.bounds())
    }

    #[gpui_kit::test]
    fn a_failure_can_be_taken_away_and_its_mark_holds_the_first_line(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (window, _workbench) = open(cx, Vec::new());
        window
            .update(cx, |_, window, cx| {
                show_failure(
                    window,
                    cx,
                    "cargo update 失败",
                    &[
                        "error: no such package".to_string(),
                        "help: see above".to_string(),
                    ],
                )
            })
            .unwrap();

        let (mark, message) = window
            .update(cx, |_, window, cx| {
                window.render_frame(cx);
                (
                    window.try_find("failure-mark").map(|found| found.bounds()),
                    window
                        .try_find("failure-message")
                        .map(|found| found.bounds()),
                )
            })
            .unwrap();
        let (mark, message) = (
            mark.expect("the mark shows"),
            message.expect("the message shows"),
        );
        let off = (f32::from(mark.center().y)
            - (f32::from(message.top()) + f32::from(widgets::LINE) / 2.0))
            .abs();
        assert!(
            off <= 1.0,
            "the mark sits {off} points off the middle of the message's first line"
        );

        let copied = window
            .update(cx, |_, window, cx| {
                window.click("copy-failure", cx);
                cx.read_from_clipboard()
                    .and_then(|item| match item.entries.first() {
                        Some(gpui_kit::ClipboardEntry::String(text)) => Some(text.text.clone()),
                        _ => None,
                    })
            })
            .unwrap();
        assert_eq!(
            copied.as_deref(),
            Some("cargo update 失败\n\nerror: no such package\nhelp: see above")
        );
    }

    #[gpui_kit::test]
    fn the_terminal_shows_under_the_page_when_asked_for_and_leaves_its_space_to_it_again(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let (window, _workbench) = open(cx, vec![LogLine::Output("    Finished".into())]);
        cx.run_until_parked();

        // Hidden, the page has the whole space.
        window
            .update(cx, |_, window, cx| {
                assert!(terminal_body(window, cx).is_none())
            })
            .unwrap();
        window
            .update(cx, |_, window, cx| window.click("toggle-terminal", cx))
            .unwrap();
        let (body, status_bar) = window
            .update(cx, |_, window, cx| {
                let body = terminal_body(window, cx).expect("the terminal shows");
                (body, window.find("toggle-terminal").bounds())
            })
            .unwrap();
        // It opens this high, with nothing between it and the status bar.
        let header = px(36.);
        assert!(
            (TERMINAL_HEIGHT - header - px(2.)..=TERMINAL_HEIGHT - header + px(2.))
                .contains(&body.size.height)
        );
        assert!(body.bottom() <= status_bar.top());

        // The line between the page and the terminal is dragged to give one of them more room.
        let divider = point(body.center().x, body.top() - header);
        window
            .update(cx, |_, window, cx| {
                window.drag(divider, divider - point(px(0.), px(100.)), cx)
            })
            .unwrap();
        let taller = window
            .update(cx, |_, window, cx| {
                terminal_body(window, cx).expect("the terminal still shows")
            })
            .unwrap();
        assert!(taller.size.height > body.size.height + px(80.));
        assert_eq!(taller.bottom(), body.bottom());

        // Asked away, the page has the whole space again.
        window
            .update(cx, |_, window, cx| window.click("toggle-terminal", cx))
            .unwrap();
        window
            .update(cx, |_, window, cx| {
                assert!(terminal_body(window, cx).is_none())
            })
            .unwrap();
    }

    /// Where the title bar is once a frame is drawn, if rsup drew one.
    fn drawn_title_bar(window: &mut Window, cx: &mut App) -> Option<Bounds<Pixels>> {
        window.render_frame(cx);
        window.try_find("title-bar").map(|found| found.bounds())
    }

    #[gpui_kit::test]
    fn the_window_draws_a_title_bar_where_the_system_draws_none(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (window, _workbench) = open(cx, Vec::new());
        cx.run_until_parked();

        // With a title bar from the system, as on macOS and Windows, rsup draws none over it.
        window
            .update(cx, |_, window, cx| {
                assert!(drawn_title_bar(window, cx).is_none())
            })
            .unwrap();

        // GNOME's Wayland compositor draws none, and leaves it to the app.
        cx.simulate_window_decorations_change(
            window,
            Decorations::Client {
                tiling: Tiling::default(),
            },
        );
        let (bar, top_bar, sidebar, status_bar, bottom) = window
            .update(cx, |_, window, cx| {
                (
                    drawn_title_bar(window, cx).expect("rsup draws its title bar"),
                    window.find("refresh").bounds(),
                    window.find(ElementId::Name("0-0".into())).bounds(),
                    window.find("toggle-terminal").bounds(),
                    // The bottom of the frame the window shows.
                    window.viewport_size().height - window_paddings(window).bottom,
                )
            })
            .unwrap();
        // It is the top of the window, from the sidebar to the far side of the status bar, with
        // the top bar under it and the status bar still inside the window.
        assert!(bar.left() < sidebar.left() && bar.right() >= status_bar.right());
        assert!(bar.bottom() <= sidebar.top() && bar.bottom() <= top_bar.top());
        assert!(status_bar.bottom() <= bottom);

        // Linux leaves the window's buttons to the app as well: they are in the title bar.
        #[cfg(target_os = "linux")]
        window
            .update(cx, |_, window, _| {
                for id in ["minimize", "maximize", "close"] {
                    let button = window.within("window-controls").find(id);
                    assert!(bar.contains(&button.bounds().center()), "{id}");
                }
            })
            .unwrap();

        // Handed back to the system, it gives way to the system's own.
        cx.simulate_window_decorations_change(window, Decorations::Server);
        window
            .update(cx, |_, window, cx| {
                assert!(drawn_title_bar(window, cx).is_none())
            })
            .unwrap();
    }

    /// The pages the sidebar lists, once a frame is drawn, in the order they are in: the names
    /// the sidebar gives them are the place of the page in its section, under the place of the
    /// section — `0-0` and `0-1` with no title over them, then `1-0-0` under the first group.
    fn sidebar(window: AnyWindowHandle, cx: &mut TestAppContext) -> Vec<String> {
        const PATH: [&str; 6] = ["0-0", "0-1", "1-0-0", "1-0-1", "2-0-0", "2-0-1"];

        window
            .update(cx, |_, window, cx| {
                window.render_frame(cx);
                PATH.into_iter()
                    .filter(|path| window.try_find(ElementId::Name((*path).into())).is_some())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap()
    }

    #[cfg(unix)]
    #[gpui_kit::test]
    fn only_the_project_page_opens_or_closes_a_project(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let home = fake_installation();
        let state = cx.update(|cx| cx.new(|_| RustState::with_log(Vec::new())));
        let (window, workbench) = around(cx, state.clone());
        state.update(cx, |state, cx| {
            state.project = Some(project_state(&home));
            cx.notify();
        });
        cx.run_until_parked();

        // The project's own page opens another and closes the one open.
        window
            .update(cx, |_, window, cx| {
                window.click(ElementId::Name("0-1".into()), cx)
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| workbench.read(cx).page), Page::Project);
        window
            .update(cx, |_, window, cx| {
                window.render_frame(cx);
                assert!(window.find("open-project").visible());
                assert!(window.find("close-project").visible());
            })
            .unwrap();

        // 全局包 is about what is installed for every project, whatever one is open: it offers
        // neither, and keeps the room for the search of the packages it lists.
        window
            .update(cx, |_, window, cx| {
                window.click(ElementId::Name("1-0-1".into()), cx)
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| workbench.read(cx).page), Page::Crates);
        window
            .update(cx, |_, window, cx| {
                window.render_frame(cx);
                assert!(window.try_find("open-project").is_none());
                assert!(window.try_find("close-project").is_none());
                assert!(window.find("refresh").visible());
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn the_project_page_says_how_to_open_one_until_there_is_one(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let home = fake_installation();
        let state = cx.update(|cx| cx.new(|_| RustState::with_log(Vec::new())));
        let (window, workbench) = around(cx, state.clone());
        cx.run_until_parked();

        // It is the second of the sidebar's pages from the start, also where no project was
        // found at start, and then offers to choose a directory.
        assert_eq!(
            sidebar(window, cx),
            ["0-0", "0-1", "1-0-0", "1-0-1", "2-0-0", "2-0-1"]
        );
        window
            .update(cx, |_, window, cx| {
                window.click(ElementId::Name("0-1".into()), cx);
            })
            .unwrap();
        assert_eq!(cx.update(|cx| workbench.read(cx).page), Page::Project);
        window
            .update(cx, |_, window, cx| {
                window.render_frame(cx);
                assert!(window.find("choose-project").visible());
                assert!(window.try_find("project-path").is_none());
            })
            .unwrap();

        // Once a project is open the page shows what the project says of itself, and no longer
        // how to open one.
        state.update(cx, |state, cx| {
            state.project = Some(project_state(&home));
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(
            sidebar(window, cx),
            ["0-0", "0-1", "1-0-0", "1-0-1", "2-0-0", "2-0-1"]
        );
        assert_eq!(cx.update(|cx| workbench.read(cx).page), Page::Project);
        window
            .update(cx, |_, window, cx| {
                window.render_frame(cx);
                assert!(window.try_find("choose-project").is_none());
                assert!(window.find("project-path").visible());
                assert!(window.find("check-dependency-updates").visible());
            })
            .unwrap();

        // The project it was just on is one of the recent ones, and is opened again by a click.
        state.update(cx, |state, cx| {
            state.recent.projects = vec![home.clone()];
            cx.notify();
        });
        window
            .update(cx, |_, window, cx| window.click("close-project", cx))
            .unwrap();
        cx.run_until_parked();
        assert!(
            cx.update(|cx| state.read(cx).project.is_none()),
            "the project is closed"
        );
        window
            .update(cx, |_, window, cx| {
                // The first frame draws the page as it now is; the next one lays it out.
                for _ in 0..3 {
                    window.render_frame(cx);
                }
                assert!(window.find("choose-project").visible());
                assert!(window.try_find("project-path").is_none());
                assert!(
                    window.find(("recent-project", 0usize)).visible(),
                    "the list of recent projects is offered"
                );
            })
            .unwrap();
        window
            .update(cx, |_, window, cx| {
                window.click(("recent-project", 0usize), cx)
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            cx.update(|cx| state
                .read(cx)
                .project
                .as_ref()
                .map(|open| open.root.clone())),
            Some(home.clone()),
            "clicking one of them opens it"
        );
        // Opened again, it is the first of the list, once.
        assert_eq!(
            cx.update(|cx| state.read(cx).recent.projects.clone()),
            std::slice::from_ref(&home)
        );
    }

    #[gpui_kit::test]
    #[cfg(unix)]
    fn without_rustup_the_toolchains_page_says_how_to_get_it_and_asks_for_nothing(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let home = fake_installation();
        // A rustup that keeps whatever it is asked waiting, so that a job that ran it would show.
        let rustup = home.join("bin").join("rustup");
        std::fs::copy(home.join("bin").join("cargo"), &rustup).expect("to write the fake rustup");
        let state = cx.update(|cx| {
            cx.new(|_| {
                let mut state = RustState::with_log(Vec::new());
                // What is read of a machine without rustup.
                let mut snapshot = snapshot_of(&home, &[]);
                snapshot.rustup_program = rustup.clone();
                snapshot.toolchains = Err("找不到可用的 rustup".into());
                state.snapshot = Some(snapshot);
                state
            })
        });
        let (window, workbench) = around(cx, state.clone());
        workbench.update(cx, |workbench, cx| workbench.select(Page::Toolchains, cx));
        cx.run_until_parked();

        window
            .update(cx, |_, window, cx| {
                window.render_frame(cx);
                // The command that installs rustup is there to copy, and nothing is asked of a
                // rustup that is not there.
                assert!(window.find("copy-install-command").visible());
                assert_eq!(window.find("install-toolchain").disabled(), Some(true));
                window.click("check-updates", cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert!(cx.update(|cx| state.read(cx).job().is_none()));

        // Once there is a rustup to ask, the page asks it.
        state.update(cx, |state, cx| {
            state.snapshot.as_mut().expect("a snapshot").rustup = Some(crate::core::env::Version {
                release: "1.29.3".into(),
                short_hash: None,
                commit_date: None,
            });
            cx.notify();
        });
        window
            .update(cx, |_, window, cx| window.click("check-updates", cx))
            .unwrap();
        assert!(cx.update(|cx| state.read(cx).job().is_some()));

        std::fs::remove_dir_all(&home).expect("to remove the fake toolchain");
    }
}

/// For the tests: an installation that is nobody's.
#[cfg(test)]
pub(crate) mod test_support {
    use std::path::{Path, PathBuf};

    use gpui_kit::{
        AnyWindowHandle, App, Context, Entity, Pixels, Render, Size, TestAppContext, Window,
        base::Root,
    };

    use crate::core::env::RustPaths;
    use crate::core::project::{self, Kind, Origin, Package, tree};
    use crate::core::{
        Cargo, CrateSource, Dependency, DependencyUpdate, DependencyUpdates, Dir, InstalledCrate,
        Project, Snapshot, Toolchain, ToolchainSet, ToolchainUse,
    };
    use crate::ui::state::{Loadable, ProjectState};

    /// Opens a window of `size` with the content `build` makes, as `gpui_kit::open_window` does
    /// in the app, but before it returns: the window of the tests is there at once, and so is the
    /// Base Root the pages draw inside.
    pub fn open_window<V: Render + 'static>(
        cx: &mut TestAppContext,
        size: Size<Pixels>,
        build: impl FnOnce(&mut Window, &mut App) -> Entity<V>,
    ) -> (AnyWindowHandle, Entity<V>) {
        let mut content = None;
        let window = cx.open_window(size, |window: &mut Window, cx: &mut Context<Root>| {
            let view = build(window, cx);
            content = Some(view.clone());
            Root::new(view, window, cx)
        });
        (window.into(), content.expect("the window ran its builder"))
    }

    /// A directory that plays a Rust installation, a new one every time: the one toolchain it
    /// holds has a `bin/cargo` that keeps whatever it is asked for waiting.
    #[cfg(unix)]
    pub fn fake_installation() -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

        static MADE: AtomicUsize = AtomicUsize::new(0);
        let home = std::env::temp_dir().join(format!(
            "rsup-test-{}-{}",
            std::process::id(),
            MADE.fetch_add(1, Relaxed)
        ));
        let bin = home.join("bin");
        std::fs::create_dir_all(&bin).expect("to make the directories of the fake toolchain");
        let cargo = bin.join("cargo");
        std::fs::write(&cargo, "#!/bin/sh\nexec sleep 30\n").expect("to write the fake cargo");
        std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755))
            .expect("to make the fake cargo runnable");
        home
    }

    /// What is read of an installation whose one toolchain is the fake one in `home`: the crates
    /// given as `(name, version)`, all from crates.io.
    pub fn snapshot_of(home: &Path, crates: &[(&str, &str)]) -> Snapshot {
        let dir = |path: PathBuf| Dir {
            path,
            from_env: false,
        };
        // Cargo is started in its home, as it always is.
        std::fs::create_dir_all(home.join("cargo")).expect("to make the directory of the fake one");
        Snapshot {
            paths: RustPaths {
                rustup_home: dir(home.join("rustup")),
                cargo_home: dir(home.join("cargo")),
            },
            rustup_program: PathBuf::new(),
            rustup: None,
            host_triple: None,
            toolchains: Ok(ToolchainSet {
                toolchains: vec![Toolchain {
                    name: "stable".into(),
                    path: home.to_path_buf(),
                    compiler: None,
                    is_default: true,
                    overrides: Vec::new(),
                }],
            }),
            crates: Ok(crates
                .iter()
                .map(|(name, version)| InstalledCrate {
                    name: name.to_string(),
                    version: version.to_string(),
                    bins: vec![name.to_string()],
                    source: CrateSource::Registry("https://index.crates.io/".into()),
                    options: Default::default(),
                })
                .collect()),
            config: Ok(None),
            credentials: Ok(None),
        }
    }

    /// What `cargo tree` printed of the project of `project_state`: ten rows of nine packages,
    /// `proc-macro2` hanging in the tree twice.
    pub const TREE: &str = "\
0 app v0.3.1 (/work/app)
1 anyhow v1.0.100
1 pathdep v0.1.0 (/work/local/pathdep)
1 serde v1.0.200
2 serde_core v1.0.200
2 serde_derive v1.0.200 (proc-macro)
3 proc-macro2 v1.0.97
3 quote v1.0.40
4 proc-macro2 v1.0.97 (*)
1 tool v1.0.0 (sparse+https://git.example.com/cargo/)
";

    /// An open project `app` 0.3.1 with five dependencies, as the state holds it after a check of
    /// the registries: `anyhow` and `serde` have a newer version, and `serde` a newer major one.
    /// Its toolchain's cargo is the fake one in `home`.
    pub fn project_state(home: &Path) -> ProjectState {
        let dependency = |name: &str,
                          requirement: &str,
                          locked: Option<&str>,
                          kinds: &[Kind],
                          origin: Origin| {
            Dependency {
                name: name.into(),
                requirement: requirement.into(),
                kinds: kinds.to_vec(),
                origin,
                members: vec!["app".into()],
                locked: locked.map(str::to_string),
            }
        };
        let package = Package {
            name: "app".into(),
            version: "0.3.1".into(),
            edition: "2024".into(),
            rust_version: Some("1.85".into()),
            license: Some("MIT".into()),
            manifest: PathBuf::from("/work/app/Cargo.toml"),
        };
        let said = |name: &str,
                    requirement: &str,
                    locked: Option<&str>,
                    compatible: &str,
                    latest: Option<&str>| {
            DependencyUpdate {
                name: name.into(),
                requirement: requirement.into(),
                locked: locked.map(str::to_string),
                compatible: Some(compatible.into()),
                latest: latest.map(str::to_string),
            }
        };
        ProjectState {
            root: PathBuf::from("/work/app"),
            info: Loadable::Loaded(project::Info {
                project: Ok(Project {
                    root: PathBuf::from("/work/app"),
                    workspace_root: PathBuf::from("/work/app"),
                    package: Some(package.clone()),
                    members: vec![package],
                    dependencies: vec![
                        dependency(
                            "anyhow",
                            "^1",
                            Some("1.0.100"),
                            &[Kind::Normal],
                            Origin::CratesIo,
                        ),
                        dependency("pathdep", "*", Some("0.1.0"), &[Kind::Normal], Origin::Path),
                        dependency(
                            "serde",
                            "^1.0",
                            Some("1.0.200"),
                            &[Kind::Normal, Kind::Dev],
                            Origin::CratesIo,
                        ),
                        dependency(
                            "tool",
                            "^1.0",
                            None,
                            &[Kind::Build],
                            Origin::Registry {
                                source: "sparse+https://git.example.com/cargo/".into(),
                            },
                        ),
                        dependency("old", "^3", Some("3.0.0"), &[Kind::Dev], Origin::CratesIo),
                    ],
                    lock: None,
                    msrv: Some(semver::Version::parse("1.85.0").unwrap()),
                    resolver: project::Resolver::Three,
                }),
                toolchain: ToolchainUse {
                    name: "stable-aarch64-apple-darwin".into(),
                    channel: "stable".into(),
                    rustc: Some("1.100.0".into()),
                    chosen_by: None,
                    installed: true,
                    cargo: Some(Cargo {
                        program: home.join("bin").join("cargo"),
                        rustc: Some(home.join("bin").join("rustc")),
                    }),
                },
            }),
            tree: None,
            tree_with_dev: true,
            updates: Some(Loadable::Loaded(DependencyUpdates {
                found: vec![
                    said("anyhow", "^1", Some("1.0.100"), "1.0.105", None),
                    said("serde", "^1.0", Some("1.0.200"), "1.0.229", Some("2.0.1")),
                    said("tool", "^1.0", None, "1.2.0", None),
                    said("old", "^3", Some("3.0.0"), "3.0.0", None),
                ],
                checked: 4,
                answered: 4,
                skipped: 1,
                failed: Vec::new(),
            })),
        }
    }

    /// The dependency tree of the project, as it was read.
    pub fn dependency_tree() -> tree::Tree {
        tree::parse(TREE, true)
    }
}
