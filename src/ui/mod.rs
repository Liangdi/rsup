//! The window: a sidebar to pick a page, a top bar, the page, and a status bar.

mod config;
mod crates;
mod overview;
mod state;
mod toolchains;
mod widgets;

use gpui_kit::{
    App, AppContext as _, Bounds, Context, Entity, FontWeight, Pixels, Point, Styled, Subscription,
    TitlebarOptions, Window, WindowBounds, WindowOptions,
    component::{
        ActiveTheme, Icon, IconName, Sizable as _, Theme, ThemeMode, WindowExt,
        button::{Button, ButtonVariants as _},
        h_flex,
        input::{Input, InputEvent, InputState},
        label::Label,
        notification::Notification,
        scroll::ScrollableElement as _,
        sidebar::{Sidebar, SidebarMenu, SidebarMenuItem, SidebarToggleButton},
        spinner::Spinner,
        status_bar::StatusBar,
        tag::Tag,
        v_flex,
    },
    div, point,
    prelude::*,
    px, size,
};

use crate::core::RegistrySource;
use config::ConfigPage;
use crates::CratesPage;
use overview::OverviewPage;
use state::{DirSize, Event, Loadable, Outcome, RustState};
use toolchains::ToolchainsPage;
use widgets::{ellipsis, registry_tag};

/// The pages the sidebar switches between.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Page {
    Overview,
    Toolchains,
    Crates,
    Config,
}

impl Page {
    const ALL: [Page; 4] = [Page::Overview, Page::Toolchains, Page::Crates, Page::Config];

    fn title(self) -> &'static str {
        match self {
            Page::Overview => "概览",
            Page::Toolchains => "工具链",
            Page::Crates => "全局包",
            Page::Config => "配置中心",
        }
    }

    fn icon(self) -> IconName {
        match self {
            Page::Overview => IconName::LayoutDashboard,
            Page::Toolchains => IconName::Cpu,
            Page::Crates => IconName::SquareTerminal,
            Page::Config => IconName::Settings,
        }
    }
}

/// Opens the main window.
pub fn open(cx: &mut App) {
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(centered(cx))),
        titlebar: Some(TitlebarOptions {
            title: Some("rsup".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    // On macOS an app otherwise stays open once its last window closes.
    cx.set_quit_mode(gpui_kit::QuitMode::LastWindowClosed);

    gpui_kit::open_window(options, cx, |window, cx| {
        Theme::sync_system_appearance(Some(window), cx);
        cx.new(|cx| Workbench::new(window, cx))
    })
    .expect("failed to open the rsup window");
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
    config: Entity<ConfigPage>,
    #[allow(dead_code)]
    subscriptions: Vec<Subscription>,
}

impl Workbench {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = cx.new(RustState::new);
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("搜索名称或命令"));

        let mut this = Self {
            state: state.clone(),
            page: Page::Overview,
            sidebar_collapsed: false,
            search,
            overview: cx.new(|cx| OverviewPage::new(&state, cx)),
            toolchains: cx.new(|cx| ToolchainsPage::new(&state, window, cx)),
            crates: cx.new(|cx| CratesPage::new(&state, window, cx)),
            config: cx.new(|cx| ConfigPage::new(&state, window, cx)),
            subscriptions: Vec::new(),
        };
        this.subscriptions
            .push(cx.observe(&this.state, |_, _, cx| cx.notify()));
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

    fn select(&mut self, page: Page, cx: &mut Context<Self>) {
        if self.page != page {
            self.page = page;
            cx.notify();
        }
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| state.refresh(cx));
    }

    /// Shows what the state reports: how a command ended, or how a change went.
    fn react(&mut self, event: &Event, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            Event::JobEnded(Outcome::Done(message)) => {
                window.push_notification(Notification::success(message.clone()), cx);
            }
            Event::JobEnded(Outcome::Cancelled(subject)) => {
                window.push_notification(Notification::warning(format!("已取消：{subject}")), cx);
            }
            Event::JobEnded(Outcome::Failed { message, output }) => {
                show_failure(window, cx, message, output);
            }
            Event::Notice { message, error } => {
                let note = if *error {
                    Notification::error(message.clone()).title("操作没有完成")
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
            "切换为浅色主题"
        } else {
            "切换为深色主题"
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
        let toggle_theme = Button::new("toggle-theme")
            .ghost()
            .small()
            .icon(Icon::new(theme_icon))
            .when(collapsed, |this| this.tooltip(theme_label))
            .when(!collapsed, |this| this.label(theme_label))
            .on_click(cx.listener(|_, _, window, cx| {
                let mode = if cx.theme().is_dark() {
                    ThemeMode::Light
                } else {
                    ThemeMode::Dark
                };
                Theme::change(mode, Some(window), cx);
            }));

        Sidebar::new("rsup-sidebar")
            .w(px(216.))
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
                                .child(Label::new("rsup").font_weight(FontWeight::SEMIBOLD))
                                .child(
                                    Label::new("Rust 环境管理")
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground),
                                ),
                        )
                    }),
            )
            .child(
                SidebarMenu::new().children(Page::ALL.into_iter().map(|page| {
                    SidebarMenuItem::new(page.title())
                        .icon(Icon::new(page.icon()))
                        .active(self.page == page)
                        .on_click({
                            let view = view.clone();
                            move |_, _, cx| view.update(cx, |this, cx| this.select(page, cx))
                        })
                })),
            )
            .footer(toggle_theme)
    }

    fn render_top_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.state.read(cx).refreshing;
        let title = self.page.title();

        h_flex()
            .w_full()
            .h_12()
            .flex_shrink_0()
            .items_center()
            .gap_4()
            .px_4()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                Label::new(title)
                    .text_base()
                    .font_weight(FontWeight::MEDIUM),
            )
            .child(div().flex_1())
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
                    .tooltip("刷新")
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            )
    }

    fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.state.read(cx);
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

        let mut tasks: Vec<&str> = Vec::new();
        if state.refreshing {
            tasks.push("读取环境");
        }
        // Measuring starts only once there is a snapshot to measure from.
        let measuring = state.snapshot.is_some() && state.disk.rustup_home == DirSize::Measuring;
        if measuring {
            tasks.push("统计磁盘占用");
        }
        if state
            .details
            .values()
            .any(|details| matches!(details, Loadable::Loading))
        {
            tasks.push("读取组件");
        }

        if let Some(toolchain) = toolchain {
            bar = bar
                .left("默认工具链")
                .left(Tag::primary().small().child(toolchain.name.clone()));
        }
        if let Some(registry) = registry {
            bar = bar
                .left("镜像源")
                .left(registry_tag(registry).small().child(registry.label()));
        }
        if let Some(job) = state.job() {
            // The newest line is the progress: whatever rustup or cargo is writing right now.
            let latest = job
                .output
                .last()
                .cloned()
                .unwrap_or_else(|| "正在启动…".to_string());
            bar = bar
                .right(Spinner::new().xsmall())
                .right(job.title.clone())
                .right(
                    ellipsis(latest)
                        .max_w(px(420.))
                        .text_color(cx.theme().muted_foreground),
                )
                .right(
                    Button::new("cancel-job")
                        .ghost()
                        .small()
                        .label("取消")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.update(cx, |state, cx| state.cancel_job(cx));
                        })),
                );
        } else if !tasks.is_empty() {
            bar = bar
                .right(Spinner::new().xsmall())
                .right(format!("正在{}…", tasks.join("、")));
        }
        bar
    }
}

/// A dialog that says why a command failed, with everything it wrote.
fn show_failure(window: &mut Window, cx: &mut App, message: &str, output: &[String]) {
    let theme = cx.theme().clone();
    let message = message.to_string();
    let output = output.to_vec();
    window.open_dialog(cx, move |dialog, _, _| {
        dialog
            .title("操作失败")
            .child(
                v_flex()
                    .gap_3()
                    .child(
                        h_flex()
                            .items_start()
                            .gap_2()
                            .text_color(theme.danger)
                            .child(Icon::new(IconName::CircleAlert).small())
                            .child(message.clone()),
                    )
                    .child(
                        Label::new(format!("命令输出（{} 行）", output.len()))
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
                h_flex().w_full().justify_end().child(
                    Button::new("close-failure")
                        .small()
                        .label("关闭")
                        .on_click(|_, window, cx| window.close_dialog(cx)),
                ),
            )
    });
}

impl Render for Workbench {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let page = match self.page {
            Page::Overview => self.overview.clone().into_any_element(),
            Page::Toolchains => self.toolchains.clone().into_any_element(),
            Page::Crates => self.crates.clone().into_any_element(),
            Page::Config => self.config.clone().into_any_element(),
        };

        h_flex().size_full().child(self.render_sidebar(cx)).child(
            v_flex()
                .flex_1()
                .min_w_0()
                .h_full()
                .child(self.render_top_bar(cx))
                .child(div().flex_1().min_h_0().child(page))
                .child(self.render_status_bar(cx)),
        )
    }
}
