//! The home page: the versions, the two directories, and how much they occupy.

use std::path::Path;

use gpui_kit::{
    AnyElement, App, Context, Entity, FontWeight, IntoElement, Render, SharedString, Subscription,
    Window,
    component::{
        ActiveTheme, Sizable as _, clipboard::Clipboard, description_list::DescriptionList, h_flex,
        skeleton::Skeleton, tag::Tag, v_flex,
    },
    div,
    prelude::*,
    px,
};

use super::{
    state::{DirSize, DiskUsage, RustState},
    widgets::{self, code, ellipsis, page, page_body, reveal_button, section},
};
use crate::core::{self, Dir, Snapshot};

pub struct OverviewPage {
    state: Entity<RustState>,
    #[allow(dead_code)]
    subscription: Subscription,
}

impl OverviewPage {
    pub fn new(state: &Entity<RustState>, cx: &mut Context<Self>) -> Self {
        Self {
            state: state.clone(),
            subscription: cx.observe(state, |_, _, cx| cx.notify()),
        }
    }
}

impl Render for OverviewPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.state.read(cx);
        let Some(snapshot) = &state.snapshot else {
            return widgets::loading(cx);
        };

        page("overview")
            .child(
                page_body()
                    .when(snapshot.rustup.is_none(), |body| {
                        body.child(install_hint(&snapshot.rustup_program, cx))
                    })
                    .child(versions(snapshot, cx))
                    .child(directories(snapshot, cx))
                    .child(disk_usage(snapshot, &state.disk, cx)),
            )
            .into_any_element()
    }
}

/// The card that stands in for the versions when there is no rustup to ask.
fn install_hint(program: &Path, cx: &App) -> impl IntoElement {
    const COMMAND: &str = "curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh";

    section(
        "未检测到 rustup",
        v_flex()
            .gap_3()
            .child(format!(
                "没有找到可用的 rustup（查找了 {}）。按下面的命令安装后，点右上角的按钮刷新。",
                program.display()
            ))
            .child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .child(code(COMMAND, cx))
                    .child(
                        Clipboard::new("copy-install-command")
                            .value(COMMAND)
                            .tooltip("复制安装命令"),
                    ),
            ),
    )
}

fn versions(snapshot: &Snapshot, cx: &App) -> impl IntoElement {
    let rustup = snapshot.rustup.as_ref();
    let primary = snapshot
        .toolchains
        .as_ref()
        .ok()
        .and_then(|toolchains| toolchains.primary());
    let compiler = primary.and_then(|toolchain| toolchain.compiler.as_ref());

    h_flex()
        .w_full()
        .items_stretch()
        .gap_3()
        .child(stat(
            "rustup",
            rustup.map_or_else(|| "未安装".to_string(), |version| version.release.clone()),
            match rustup {
                Some(version) => match (&version.short_hash, &version.commit_date) {
                    (Some(hash), Some(date)) => format!("{hash} · {date}"),
                    (Some(hash), None) => hash.clone(),
                    (None, date) => date.clone().unwrap_or_default(),
                },
                None => "没有找到可用的 rustup".to_string(),
            },
            cx,
        ))
        .child(stat(
            "默认 rustc",
            compiler.map_or_else(
                || "—".to_string(),
                |compiler| compiler.version.release.clone(),
            ),
            primary.map_or_else(
                || "尚未安装工具链".to_string(),
                |toolchain| toolchain.name.clone(),
            ),
            cx,
        ))
        .child(stat(
            "Host Triple",
            snapshot.host_triple.clone().unwrap_or_else(|| "—".into()),
            "默认工具链的编译目标".to_string(),
            cx,
        ))
}

fn stat(caption: &'static str, value: String, note: String, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    v_flex()
        .flex_1()
        .min_w_0()
        .gap_1()
        .p_4()
        .rounded(theme.radius)
        .border_1()
        .border_color(theme.border)
        .child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(caption),
        )
        .child(
            div()
                .text_lg()
                .font_weight(FontWeight::SEMIBOLD)
                .child(value),
        )
        .child(ellipsis(note).text_xs().text_color(theme.muted_foreground))
}

fn directories(snapshot: &Snapshot, cx: &App) -> impl IntoElement {
    section(
        "核心目录",
        DescriptionList::new()
            .label_width(px(170.))
            .item(
                label(cx, "RUSTUP_HOME", "工具链的安装位置"),
                directory(&snapshot.paths.rustup_home, "rustup-home", cx),
                3,
            )
            .item(
                label(cx, "CARGO_HOME", "cargo、全局工具与包缓存"),
                directory(&snapshot.paths.cargo_home, "cargo-home", cx),
                3,
            ),
    )
}

/// The left cell of a description-list row: a name above what it holds.
fn label(cx: &App, name: &'static str, purpose: &'static str) -> AnyElement {
    v_flex()
        .child(name)
        .child(
            div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(purpose),
        )
        .into_any_element()
}

/// A directory's origin, its path, and buttons to copy or reveal it.
fn directory(dir: &Dir, id: &'static str, cx: &App) -> AnyElement {
    h_flex()
        .w_full()
        .items_center()
        .gap_2()
        .child(Tag::secondary().small().outline().child(if dir.from_env {
            "环境变量"
        } else {
            "默认路径"
        }))
        .child(code(dir.path.display().to_string(), cx))
        .child(
            Clipboard::new(id)
                .value(dir.path.display().to_string())
                .tooltip("复制路径"),
        )
        .child(reveal_button(
            SharedString::from(format!("{id}-reveal")),
            &dir.path,
        ))
        .into_any_element()
}

fn disk_usage(snapshot: &Snapshot, disk: &DiskUsage, cx: &App) -> impl IntoElement {
    section(
        "磁盘占用",
        DescriptionList::new()
            .label_width(px(170.))
            .item(
                label(cx, "RUSTUP_HOME", "工具链体积"),
                size_row(&snapshot.paths.rustup_home.path, disk.rustup_home, cx),
                3,
            )
            .item(
                label(cx, "CARGO_HOME", "包缓存体积"),
                size_row(&snapshot.paths.cargo_home.path, disk.cargo_home, cx),
                3,
            ),
    )
}

fn size_row(path: &Path, size: DirSize, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let size = match size {
        DirSize::Measuring => Skeleton::new().w_16().into_any_element(),
        DirSize::Missing => "目录不存在".to_string().into_any_element(),
        DirSize::Bytes(bytes) => div()
            .font_family(theme.mono_font_family.clone())
            .child(core::env::format_size(bytes))
            .into_any_element(),
    };
    h_flex()
        .w_full()
        .items_center()
        .justify_between()
        .gap_3()
        .child(
            ellipsis(path.display().to_string())
                .text_sm()
                .text_color(theme.muted_foreground),
        )
        .child(size)
        .into_any_element()
}
