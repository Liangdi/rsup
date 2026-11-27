//! The crates installed with `cargo install`.

use gpui_kit::{
    AnyElement, App, Context, Entity, FontWeight, IntoElement, Pixels, Render, SharedString,
    Subscription, Window,
    component::{
        ActiveTheme, Disableable as _, IconName, Sizable as _, Theme, WindowExt,
        button::{Button, ButtonVariant, ButtonVariants as _},
        h_flex,
        table::{Column, DataTable, TableDelegate, TableState},
        tag::Tag,
        v_flex,
    },
    div,
    prelude::*,
    px,
};

use super::{
    state::RustState,
    widgets::{self, ellipsis},
};
use crate::core::{CrateSource, InstalledCrate};

pub struct CratesPage {
    state: Entity<RustState>,
    table: Entity<TableState<CratesDelegate>>,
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
        let title = format!("卸载 {} {}？", krate.name, krate.version);
        let description = if krate.bins.is_empty() {
            format!("cargo uninstall {} 会把它从安装记录中删去。", krate.name)
        } else {
            format!(
                "cargo uninstall {} 会移除 {}，并把它从安装记录中删去。",
                krate.name,
                krate.bins.join("、")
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
                .ok_text("卸载")
                .ok_variant(ButtonVariant::Danger)
                .cancel_text("取消")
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
        let source_width = self.table.read(cx).delegate().source_width;
        let delegate = CratesDelegate {
            page: cx.entity(),
            busy: state.job().is_some(),
            rows: crates
                .into_iter()
                .flatten()
                .filter(|krate| krate.matches(&state.query))
                .cloned()
                .collect(),
            total: crates.map_or(0, |crates| crates.len()),
            query: state.query.trim().to_string(),
            loading: state.snapshot.is_none(),
            source_width,
        };
        self.table.update(cx, |table, cx| {
            *table.delegate_mut() = delegate;
            table.refresh(cx);
            cx.notify();
        });
    }

    /// Gives the 来源 column the width the three fixed columns leave in a table `width` wide,
    /// rounded down so the columns never overflow into a horizontal scrollbar.
    /// Returns whether that changed the column.
    fn fit_source_column(&mut self, width: Pixels, cx: &mut Context<Self>) -> bool {
        let width = (f32::from(width) - FIXED_WIDTHS).floor();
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
}

const NAME_WIDTH: f32 = 200.;
const VERSION_WIDTH: f32 = 110.;
const BINS_WIDTH: f32 = 280.;
const ACTIONS_WIDTH: f32 = 108.;
/// Everything but the 来源 column, which takes the rest of the table.
const FIXED_WIDTHS: f32 = NAME_WIDTH + VERSION_WIDTH + BINS_WIDTH + ACTIONS_WIDTH;
const MIN_SOURCE_WIDTH: f32 = 120.;

impl Render for CratesPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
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
        let view = cx.entity();

        v_flex()
            .size_full()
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
                    .child(format!("共 {total} 个全局包"))
                    .when(filtering, |this| this.child(format!("匹配 {matched} 个"))),
            )
            .into_any_element()
    }
}

/// What the table shows: the crates matching the search, and how many are installed in all.
struct CratesDelegate {
    rows: Vec<InstalledCrate>,
    total: usize,
    query: String,
    loading: bool,
    /// How wide the page is, minus the fixed columns; the 来源 column is laid out to it.
    source_width: f32,
    /// Where a row's 卸载 button leads.
    page: Entity<CratesPage>,
    /// Whether a command is changing the installation, during which none is started.
    busy: bool,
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
        }
    }
}

impl TableDelegate for CratesDelegate {
    fn columns_count(&self, _: &App) -> usize {
        5
    }

    fn rows_count(&self, _: &App) -> usize {
        self.rows.len()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        match col_ix {
            0 => Column::new("name", "名称").width(px(NAME_WIDTH)),
            1 => Column::new("version", "版本").width(px(VERSION_WIDTH)),
            2 => Column::new("bins", "可执行文件").width(px(BINS_WIDTH)),
            3 => Column::new("source", "来源").width(px(self.source_width.max(MIN_SOURCE_WIDTH))),
            _ => Column::new("actions", "操作").width(px(ACTIONS_WIDTH)),
        }
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let Some(krate) = self.rows.get(row_ix) else {
            return div().into_any_element();
        };
        let theme = cx.theme();
        match col_ix {
            0 => div()
                .font_weight(FontWeight::MEDIUM)
                .child(krate.name.clone())
                .into_any_element(),
            1 => div()
                .text_color(theme.muted_foreground)
                .child(krate.version.clone())
                .into_any_element(),
            2 => ellipsis(krate.bins.join(", "))
                .text_color(theme.muted_foreground)
                .into_any_element(),
            3 => source_cell(&krate.source, theme),
            _ => {
                let (page, busy) = (self.page.clone(), self.busy);
                let krate = krate.clone();
                h_flex()
                    .w_full()
                    .justify_end()
                    .pr_4()
                    .child(
                        Button::new(format!("uninstall/{}", krate.name))
                            .small()
                            .outline()
                            .danger()
                            .label("卸载")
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
        let krate = self.rows.get(row_ix)?;
        Some(
            match col_ix {
                0 => krate.name.clone(),
                1 => krate.version.clone(),
                2 => krate.bins.join(", "),
                3 => match krate.source.location() {
                    Some(location) => format!("{} {location}", krate.source.kind()),
                    None => krate.source.kind().to_string(),
                },
                _ => "卸载".into(),
            }
            .into(),
        )
    }

    fn render_empty(
        &mut self,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        if self.query.is_empty() {
            widgets::empty_state(
                IconName::SquareTerminal,
                "还没有全局安装的包",
                "用 cargo install <crate> 安装的命令行工具会显示在这里。",
            )
        } else {
            widgets::empty_state(
                IconName::Search,
                "没有匹配的包",
                format!("没有名称或可执行文件包含“{}”的全局包。", self.query),
            )
        }
    }

    fn loading(&self, _: &App) -> bool {
        self.loading
    }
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
