//! Small pieces more than one page is built from.

use std::path::Path;

use gpui_kit::{
    AnyElement, App, Div, ElementId, Entity, Pixels, SharedString, Stateful, Window,
    component::{
        ActiveTheme, Icon, IconName, Sizable as _,
        button::{Button, ButtonVariants as _},
        clipboard::Clipboard,
        empty::{Empty, EmptyDescription, EmptyHeader, EmptyMedia, EmptyMediaVariant, EmptyTitle},
        group_box::GroupBox,
        h_flex,
        input::InputState,
        progress::Progress,
        scroll::{Scrollable, ScrollableElement as _},
        spinner::Spinner,
        tag::Tag,
        v_flex,
    },
    div,
    prelude::*,
    px,
};

use crate::core::RegistrySource;
use crate::tr;

/// A tag colored by how the registry source was recognised: a known mirror, a custom one, or a
/// configuration file that does not parse.
pub fn registry_tag(source: &RegistrySource) -> Tag {
    match source {
        RegistrySource::Official => Tag::secondary(),
        RegistrySource::Mirror(_) => Tag::success(),
        RegistrySource::Custom { .. } => Tag::info(),
        RegistrySource::Invalid(_) => Tag::danger(),
    }
}

/// A page body: a column that scrolls once it outgrows the window.
pub fn page(id: &'static str) -> Scrollable<Stateful<Div>> {
    v_flex().id(id).size_full().overflow_y_scrollbar()
}

/// The column inside a page, kept to a width that stays comfortable to read.
pub fn page_body() -> Div {
    v_flex().w_full().max_w(px(880.)).p_6().gap_6()
}

/// A titled block of a page.
pub fn section(title: impl Into<String>, content: impl IntoElement) -> impl IntoElement {
    GroupBox::new().title(title.into()).child(content)
}

/// What a page shows while its data is still being read.
pub fn loading(cx: &App) -> AnyElement {
    centered(
        h_flex()
            .gap_2()
            .child(Spinner::new().small())
            .child(tr!("common.loading")),
        cx,
    )
}

/// The command that installs rustup, for a machine that has none.
pub const INSTALL_RUSTUP: &str = "curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh";

/// The block that stands in where there is no rustup to ask: where it was looked for, and the
/// command that installs it, to copy.
pub fn install_hint(program: &Path, cx: &App) -> impl IntoElement {
    section(
        tr!("widgets.rustup.title"),
        v_flex()
            .gap_3()
            .child(tr!("widgets.rustup.body", path = program.display()))
            .child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .child(code(INSTALL_RUSTUP, cx))
                    .child(
                        Clipboard::new("copy-install-command")
                            .value(INSTALL_RUSTUP)
                            .tooltip(tr!("widgets.rustup.copy")),
                    ),
            ),
    )
}

/// Why a part of the installation could not be read.
pub fn failure(message: &str) -> AnyElement {
    empty_state(
        IconName::TriangleAlert,
        tr!("common.failed"),
        message.to_string(),
    )
    .into_any_element()
}

/// How tall one line of a note is. A mark that starts a line of text is centred in a box this
/// tall so that it sits on that line and not above it.
pub const LINE: Pixels = px(20.);

/// How seriously a line under a toolbar is to be taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// Something worth knowing.
    Muted,
    /// Something that went wrong.
    Danger,
}

/// A field made again so that its placeholder is said in the language in use now, with what was
/// typed in it and whether it is masked kept: a placeholder is part of the field, made with it,
/// and cannot be changed.
pub fn relabel(
    input: &mut Entity<InputState>,
    placeholder: impl Into<SharedString>,
    window: &mut Window,
    cx: &mut App,
) {
    let (typed, masked) = {
        let state = input.read(cx);
        (state.value().to_string(), state.presentation().is_masked())
    };
    *input = cx.new(|cx| InputState::new(window, cx).masked(masked).placeholder(placeholder));
    if !typed.is_empty() {
        input.update(cx, |input, cx| input.set_value(typed, window, cx));
    }
}

/// A line under a toolbar: a small mark, an icon or a spinner, and a text that wraps once it is
/// too long for the page.
pub fn note(
    mark: impl IntoElement,
    tone: Tone,
    text: impl Into<SharedString>,
    cx: &App,
) -> AnyElement {
    let color = match tone {
        Tone::Muted => cx.theme().muted_foreground,
        Tone::Danger => cx.theme().danger,
    };
    h_flex()
        .w_full()
        .items_start()
        .gap_2()
        .text_sm()
        .text_color(color)
        // The mark sits on the first line of the text: it is centred in a box as tall as a line,
        // and every line of the text is that tall, so the two line up whatever size the text is.
        .child(div().h(LINE).flex().items_center().child(mark))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .line_height(LINE)
                .child(text.into()),
        )
        .into_any_element()
}

/// A page with nothing to show yet: an icon, a title and an explanation, with room for actions.
pub fn empty_state(
    icon: impl Into<Icon>,
    title: impl Into<String>,
    description: impl Into<String>,
) -> Empty {
    Empty::new().size_full().header(
        EmptyHeader::new()
            .media(
                EmptyMedia::new()
                    .with_variant(EmptyMediaVariant::Icon)
                    .child(Icon::new(icon)),
            )
            .title(EmptyTitle::new().child(title.into()))
            .description(EmptyDescription::new().child(description.into())),
    )
}

/// Text in the monospace font on a muted background, cut short with an ellipsis when too long.
/// Fills the width it is given.
pub fn code(text: impl Into<SharedString>, cx: &App) -> Div {
    let theme = cx.theme();
    div()
        .flex_1()
        .min_w_0()
        .px_2()
        .py_0p5()
        .rounded(theme.radius / 2.)
        .bg(theme.muted)
        .font_family(theme.mono_font_family.clone())
        .text_sm()
        .text_color(theme.foreground)
        .overflow_hidden()
        .whitespace_nowrap()
        .text_ellipsis()
        .child(text.into())
}

/// A button that shows a path in the system's file manager.
pub fn reveal_button(id: impl Into<ElementId>, path: &std::path::Path) -> Button {
    let path = path.to_path_buf();
    Button::new(id)
        .ghost()
        .xsmall()
        .icon(Icon::new(IconName::FolderOpen))
        .tooltip(tr!("widgets.reveal"))
        .on_click(move |_, _, cx| cx.reveal_path(&path))
}

/// How far something has got, drawn: a bar filled to `share` percent, or one that keeps moving
/// while there is no telling how much of it is left.
pub fn progress_bar(id: &'static str, share: Option<f32>, width: f32) -> impl IntoElement {
    let bar = Progress::new(id).small().w(px(width));
    match share {
        Some(share) => bar.value(share),
        None => bar.loading(true),
    }
}

/// Text cut short with an ellipsis when it does not fit.
pub fn ellipsis(text: impl Into<SharedString>) -> Div {
    div()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .whitespace_nowrap()
        .text_ellipsis()
        .child(text.into())
}

/// Content alone in the middle of the area it is given, in the muted color.
pub fn centered(content: impl IntoElement, cx: &App) -> AnyElement {
    h_flex()
        .size_full()
        .items_center()
        .justify_center()
        .text_color(cx.theme().muted_foreground)
        .child(content)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use gpui_kit::{TestAppContext, px, size};

    use super::*;

    struct Field(Entity<InputState>);

    impl Render for Field {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
        }
    }

    #[gpui_kit::test]
    fn relabel_keeps_the_mask_and_what_was_typed(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (window, field) = crate::ui::test_support::open_window(
            cx,
            size(px(400.), px(300.)),
            |window, cx| {
                let input =
                    cx.new(|cx| InputState::new(window, cx).masked(true).placeholder("old"));
                cx.new(|_| Field(input))
            },
        );
        window
            .update(cx, |_, window, cx| {
                let mut input = field.read(cx).0.clone();
                input.update(cx, |input, cx| input.set_value("secret-token", window, cx));
                assert!(input.read(cx).presentation().is_masked());

                relabel(&mut input, "new", window, cx);

                assert!(input.read(cx).presentation().is_masked());
                assert_eq!(input.read(cx).value().as_ref(), "secret-token");
            })
            .unwrap();
    }
}
