//! The terminal: what the commands of this session wrote, as they write it.

use std::time::Duration;

use gpui_kit::{
    AnyElement, App, Context, Entity, FollowMode, FontWeight, Hsla, IntoElement, ListAlignment,
    ListState, Pixels, Render, SharedString, Subscription, TestSupportExt as _, Window,
    assets::IconName as CatalogIcon,
    component::{
        ActiveTheme, Disableable as _, Icon, IconName, Sizable as _, Theme,
        button::{Button, ButtonVariants as _},
        clipboard::Clipboard,
        h_flex,
        label::Label,
        scroll::ScrollableElement as _,
        spinner::Spinner,
        tag::Tag,
        v_flex,
    },
    div, list,
    prelude::*,
    px,
};

use super::{
    state::{End, JobProgress, LogLine, Outcome, RustState, format_elapsed},
    widgets::{self, ellipsis, progress_bar},
};
use crate::tr;

/// How long a job has to run before the terminal comes up for it. A command that is over before
/// then is reported by its notification alone, and never takes the page's place.
const WORTH_WATCHING: Duration = Duration::from_secs(2);

/// The height of every row of the terminal, which the list takes without measuring them, so that
/// its scrollbar is right from the first frame.
const LINE_HEIGHT: Pixels = px(18.);

/// The terminal panel: a header saying what runs, and the lines of every command so far.
pub struct TerminalView {
    state: Entity<RustState>,
    /// The lines shown, of which only those in view are laid out.
    lines: ListState,
    panel: Panel,
    #[allow(dead_code)]
    subscription: Subscription,
}

/// Whether the terminal shows, and who decided that.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Panel {
    /// Away; a job that takes a while may bring it up.
    Hidden,
    /// Shown by the user, who is the only one to put it away again.
    Shown,
    /// Up for the job that runs; it goes away once that job works out.
    UpForJob,
    /// Put away by the user while it was up for the job that runs, and kept away until that job
    /// ends.
    PutAway,
}

impl TerminalView {
    pub fn new(state: &Entity<RustState>, cx: &mut Context<Self>) -> Self {
        let lines =
            ListState::new(0, ListAlignment::Top, px(600.)).with_uniform_item_height(LINE_HEIGHT);
        // The newest lines stay in view until the user scrolls back, and come back into view
        // once the user returns to the end.
        lines.set_follow_mode(FollowMode::Tail);
        let view = cx.weak_entity();
        // Scrolling is what starts and stops the following, so it decides whether the way back
        // is offered.
        lines.set_scroll_handler(move |_, _, cx| {
            let view = view.clone();
            cx.defer(move |cx| {
                let _ = view.update(cx, |_, cx| cx.notify());
            });
        });
        Self {
            state: state.clone(),
            lines,
            panel: Panel::Hidden,
            subscription: cx.observe(state, |_, _, cx| cx.notify()),
        }
    }

    /// Whether the terminal takes its place under the page.
    pub fn is_open(&self) -> bool {
        matches!(self.panel, Panel::Shown | Panel::UpForJob)
    }

    /// Shows the terminal, or puts it away.
    pub fn toggle(&mut self, cx: &mut Context<Self>) {
        self.panel = if self.is_open() {
            if self.panel == Panel::UpForJob {
                Panel::PutAway
            } else {
                Panel::Hidden
            }
        } else {
            Panel::Shown
        };
        cx.notify();
    }

    /// Brings the terminal up for a job that has been running a while.
    ///
    /// A terminal the user put away stays away for the rest of the job.
    pub fn watch(&mut self, running_for: Option<Duration>, cx: &mut Context<Self>) {
        if self.panel == Panel::Hidden
            && running_for.is_some_and(|for_how_long| for_how_long >= WORTH_WATCHING)
        {
            self.panel = Panel::UpForJob;
            cx.notify();
        }
    }

    /// Says how the job ended. A terminal that came up for a job which worked goes away again;
    /// one whose job did not work stays, for its output to be read.
    pub fn job_ended(&mut self, outcome: &Outcome, cx: &mut Context<Self>) {
        self.panel = match self.panel {
            Panel::UpForJob if matches!(outcome, Outcome::Done(_)) => Panel::Hidden,
            Panel::UpForJob => Panel::Shown,
            // The job it was put away for is over: the next one may bring it up.
            Panel::PutAway => Panel::Hidden,
            _ => return,
        };
        cx.notify();
    }

    /// Back to the newest lines, which then stay in view as they come.
    fn follow_end(&mut self, cx: &mut Context<Self>) {
        self.lines.set_follow_mode(FollowMode::Tail);
        self.lines.scroll_to_end();
        cx.notify();
    }
}

impl Render for TerminalView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (shown, running, last) = {
            let state = self.state.read(cx);
            let job = state.job();
            // What the command that runs has written comes after the lines of those that ended.
            (
                state.log.len() + job.map_or(0, |job| job.output().len()),
                job.map(|job| job.report()),
                // While a command runs, the last one that ended is not the one it belongs to.
                if job.is_none() {
                    state
                        .last_command()
                        .map(|(heading, end)| (heading.to_string(), end))
                } else {
                    None
                },
            )
        };
        // Lines are only appended, or all cleared, so the list is kept as long as there are lines.
        let known = self.lines.item_count();
        if shown > known {
            self.lines.splice(known..known, shown - known);
        } else if shown < known {
            self.lines.splice(shown..known, 0);
        }

        let theme = cx.theme().clone();
        let working = running.is_some();
        let status = match (running, last) {
            (Some(progress), _) => h_flex()
                .flex_1()
                .min_w_0()
                .gap_2()
                .items_center()
                .child(Spinner::new().xsmall())
                .child(ellipsis(progress.title.clone()))
                // How far it has got, as a bar: through the batch, and through the command it
                // runs now when that one counts what is left of it.
                .child(how_far(&progress, cx))
                .when_some(progress.phase.clone(), |this, phase| {
                    this.child(
                        // As wide as it needs to be, up to a point: it is the title that gives
                        // way when the header runs out of room.
                        div()
                            .flex_shrink_0()
                            .max_w(px(160.))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_color(theme.muted_foreground)
                            .child(phase),
                    )
                })
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(theme.mono_font_family.clone())
                        .child(format_elapsed(progress.elapsed)),
                )
                .into_any_element(),
            (None, Some((heading, end))) => h_flex()
                .flex_1()
                .min_w_0()
                .items_center()
                .gap_1p5()
                .text_color(end_color(end, &theme))
                .child(Icon::new(end_icon(end)).xsmall())
                .child(ellipsis(tr!(
                    "terminal.last",
                    heading = heading,
                    end = end.label()
                )))
                .into_any_element(),
            (None, None) => div().flex_1().into_any_element(),
        };
        let state = self.state.clone();
        let header = h_flex()
            .flex_shrink_0()
            .h_9()
            .px_3()
            .gap_1()
            .text_sm()
            .border_b_1()
            .border_color(theme.border)
            .child(
                Icon::new(IconName::SquareTerminal)
                    .small()
                    .text_color(theme.muted_foreground),
            )
            .child(Label::new(tr!("terminal.title")))
            .child(status)
            .child(
                Clipboard::new("copy-terminal")
                    .xsmall()
                    .value_fn(move |_, cx| SharedString::from(state.read(cx).terminal_text()))
                    .tooltip(tr!("terminal.copy")),
            )
            .child(
                Button::new("clear-terminal")
                    .ghost()
                    .xsmall()
                    .icon(Icon::new(CatalogIcon::Eraser))
                    .tooltip(tr!("terminal.clear"))
                    .disabled(shown == 0)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.state.update(cx, |state, cx| state.clear_log(cx))
                    })),
            )
            .when(working, |this| {
                this.child(
                    Button::new("terminal-cancel")
                        .small()
                        .outline()
                        .label(tr!("common.cancel"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.update(cx, |state, cx| state.cancel_job(cx))
                        })),
                )
            })
            .child(
                Button::new("hide-terminal")
                    .ghost()
                    .xsmall()
                    .icon(Icon::new(IconName::ChevronDown))
                    .tooltip(tr!("terminal.hide"))
                    .on_click(cx.listener(|this, _, _, cx| this.toggle(cx))),
            );

        let state = self.state.clone();
        let lines = list(self.lines.clone(), move |index, _, cx| {
            let state = state.read(cx);
            let line = match state.log.get(index) {
                Some(line) => line.clone(),
                None => LogLine::Output(
                    state
                        .job()
                        .and_then(|job| job.output().get(index - state.log.len()).cloned())
                        .unwrap_or_default(),
                ),
            };
            div()
                .id(("terminal-row", index))
                .test_support()
                .w_full()
                .px_3()
                .child(row(&line, cx))
                .into_any_element()
        })
        .size_full()
        .min_h_0();

        v_flex().size_full().min_h_0().child(header).child(
            div()
                .id("terminal-log")
                .test_support()
                .flex_1()
                .min_h_0()
                .relative()
                .font_family(theme.mono_font_family.clone())
                .text_xs()
                .line_height(LINE_HEIGHT)
                .when(shown == 0, |this| {
                    this.child(widgets::centered(tr!("terminal.empty"), cx))
                })
                .when(shown > 0, |this| {
                    this.child(lines).vertical_scrollbar(&self.lines)
                })
                .when(shown > 0 && !self.lines.is_following_tail(), |this| {
                    this.child(
                        div()
                            .absolute()
                            .bottom_2()
                            .left_0()
                            .right_0()
                            .flex()
                            .justify_center()
                            .child(
                                Button::new("terminal-latest")
                                    .secondary()
                                    .xsmall()
                                    .icon(Icon::new(IconName::ArrowDown))
                                    .label(tr!("terminal.latest"))
                                    .on_click(cx.listener(|this, _, _, cx| this.follow_end(cx))),
                            ),
                    )
                }),
        )
    }
}

/// How far a job has got: a bar, how many of how many of its commands are done, and how many of
/// them did not work.
///
/// A command that counts what is left of it, as cargo does while it builds, moves the bar on
/// between one command of the batch and the next; how many of the build's units are done is in
/// the phase beside it. The count of commands is left out when there is only the one, whose own
/// count says more.
fn how_far(progress: &JobProgress, cx: &App) -> AnyElement {
    let theme = cx.theme();
    h_flex()
        .flex_shrink_0()
        .items_center()
        .gap_1p5()
        .child(progress_bar("job-progress", progress.overall(), 96.))
        .when(progress.total > 1, |this| {
            this.child(div().text_color(theme.muted_foreground).child(format!(
                "{}/{}",
                progress.current(),
                progress.total
            )))
        })
        .when(progress.failed > 0, |this| {
            this.child(
                Tag::danger()
                    .small()
                    .child(tr!("status.job.failed", count = progress.failed)),
            )
        })
        .into_any_element()
}

/// One line of the terminal, as high as every other, since the list lays them out a line apart
/// without measuring them. A line longer than the terminal is cut short with an ellipsis rather
/// than wrapped, which would run it into the line after it; the copy button has it whole.
fn row(line: &LogLine, cx: &App) -> AnyElement {
    let theme = cx.theme();
    match line {
        LogLine::Heading(heading) => h_flex()
            .w_full()
            .items_center()
            .gap_1()
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.muted_foreground)
            .child(Icon::new(IconName::ChevronRight).xsmall())
            .child(ellipsis(heading.clone()))
            .into_any_element(),
        LogLine::Output(output) => ellipsis(output.clone())
            .text_color(tone(output, theme))
            .into_any_element(),
        LogLine::Ended(end) => h_flex()
            .w_full()
            .items_center()
            .gap_1()
            .text_color(end_color(*end, theme))
            .child(Icon::new(end_icon(*end)).xsmall())
            .child(end.label())
            .into_any_element(),
    }
}

/// The colour a line of command output reads best in: a failure or a warning stands out, as it
/// does in a terminal.
fn tone(line: &str, theme: &Theme) -> Hsla {
    let line = line.trim_start();
    if line.starts_with("error") {
        theme.danger
    } else if line.starts_with("warning") {
        theme.warning
    } else {
        theme.foreground
    }
}

fn end_color(end: End, theme: &Theme) -> Hsla {
    match end {
        End::Done(_) => theme.success,
        End::Failed(_) => theme.danger,
        End::Cancelled(_) => theme.muted_foreground,
    }
}

fn end_icon(end: End) -> IconName {
    match end {
        End::Done(_) => IconName::CircleCheck,
        End::Failed(_) => IconName::CircleAlert,
        End::Cancelled(_) => IconName::CircleX,
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::{
        AnyWindowHandle, Bounds, Pixels, ScrollDelta, TestAppContext, point, px, size,
        test::TestWindowExt,
    };

    use super::*;
    use crate::ui::test_support::open_window;

    /// A terminal showing `log`, in a window of its own.
    fn open(cx: &mut TestAppContext, log: Vec<LogLine>) -> (AnyWindowHandle, Entity<TerminalView>) {
        open_window(cx, size(px(600.), px(300.)), |_, cx| {
            let state = cx.new(|_| RustState::with_log(log));
            cx.new(|cx| TerminalView::new(&state, cx))
        })
    }

    fn output(count: usize) -> Vec<LogLine> {
        (0..count)
            .map(|index| LogLine::Output(format!("line {index}")))
            .collect()
    }

    /// Where line `index` was laid out in the last frame, if it was.
    fn laid_out(lines: &ListState, index: usize) -> Option<Bounds<Pixels>> {
        lines.bounds_for_item(index)
    }

    #[gpui_kit::test]
    fn the_lines_of_a_short_log_show_from_the_top_of_the_terminal(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (window, terminal) = open(
            cx,
            vec![
                LogLine::Heading("更新 ripgrep 14.1.0 → 16.0.0".into()),
                LogLine::Output("   Compiling ripgrep v16.0.0".into()),
                LogLine::Ended(End::Done(Duration::from_secs(3))),
            ],
        );
        cx.run_until_parked();

        window
            .update(cx, |_, window, cx| {
                window.render_frame(cx);
                let body = window.find("terminal-log").bounds();
                let lines = terminal.read(cx).lines.clone();
                assert_eq!(lines.item_count(), 3);
                let heading = laid_out(&lines, 0).expect("the heading is laid out");
                let output = laid_out(&lines, 1).expect("the output is laid out");
                let end = laid_out(&lines, 2).expect("the end is laid out");
                assert!(heading.size.height > px(0.));
                assert!(output.size.height > px(0.));
                // One under the other, from the top of the terminal down.
                assert!(heading.top() >= body.top());
                assert!(output.top() >= heading.bottom());
                assert!(end.top() >= output.bottom());
                assert!(end.bottom() <= body.bottom());
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn a_line_longer_than_the_terminal_is_cut_short_and_stays_in_its_own_row(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let (window, terminal) = open(
            cx,
            vec![
                LogLine::Heading("更新 ripgrep 14.1.0 → 16.0.0".into()),
                LogLine::Output("x".repeat(400)),
                LogLine::Ended(End::Done(Duration::from_secs(3))),
                LogLine::Output("   Installed package `ripgrep v16.0.0`".into()),
            ],
        );
        cx.run_until_parked();

        window
            .update(cx, |_, window, cx| {
                window.render_frame(cx);
                let body = window.find("terminal-log").bounds();
                let lines = terminal.read(cx).lines.clone();
                // Every row is exactly one line high, inside the terminal: a heading, a line
                // longer than the terminal, and how a command ended.
                for index in 0..4_usize {
                    let row = window.find(("terminal-row", index)).bounds();
                    assert_eq!(row.size.height, LINE_HEIGHT);
                    assert!(row.right() <= body.right());
                    assert_eq!(
                        laid_out(&lines, index).map(|slot| slot.size.height),
                        Some(LINE_HEIGHT)
                    );
                }
                // And each a line below the one before it.
                let tops: Vec<Pixels> = (0..4_usize)
                    .map(|index| window.find(("terminal-row", index)).bounds().top())
                    .collect();
                for pair in tops.windows(2) {
                    assert_eq!(pair[1] - pair[0], LINE_HEIGHT);
                }
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn a_log_that_grows_shows_its_end_until_scrolled_away_and_the_way_back_is_offered(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let (window, terminal) = open(cx, output(3));
        cx.run_until_parked();

        // The command that runs goes on writing while the terminal shows.
        let state = window
            .update(cx, |_, _, cx| terminal.read(cx).state.clone())
            .unwrap();
        state.update(cx, |state, cx| {
            state.log.extend(output(57));
            cx.notify();
        });
        cx.run_until_parked();

        window
            .update(cx, |_, window, cx| {
                window.render_frame(cx);
                let body = window.find("terminal-log").bounds();
                let lines = terminal.read(cx).lines.clone();
                assert_eq!(lines.item_count(), 60);
                // It follows the end: the last line is at the bottom, and the first is far above.
                let last = laid_out(&lines, 59).expect("the last line is laid out");
                assert!(last.bottom() <= body.bottom() + px(1.));
                assert!(last.bottom() >= body.bottom() - px(24.));
                assert!(laid_out(&lines, 0).is_none());
                assert!(window.try_find("terminal-latest").is_none());

                window.scroll(
                    "terminal-log",
                    ScrollDelta::Pixels(point(px(0.), px(120.))),
                    cx,
                );
            })
            .unwrap();
        cx.run_until_parked();

        window
            .update(cx, |_, window, cx| {
                window.render_frame(cx);
                assert!(!terminal.read(cx).lines.is_following_tail());
                assert!(window.find("terminal-latest").visible());

                window.click("terminal-latest", cx);
                assert!(terminal.read(cx).lines.is_following_tail());
                assert!(window.try_find("terminal-latest").is_none());
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn the_terminal_comes_up_for_a_job_that_takes_a_while_and_leaves_once_it_works(
        cx: &mut TestAppContext,
    ) {
        let terminal = cx.update(|cx| {
            let state = cx.new(|_| RustState::with_log(Vec::new()));
            cx.new(|cx| TerminalView::new(&state, cx))
        });
        let shown = |cx: &mut TestAppContext| cx.update(|cx| terminal.read(cx).is_open());
        let watch = |cx: &mut TestAppContext, running_for: Duration| {
            cx.update(|cx| {
                terminal.update(cx, |terminal, cx| terminal.watch(Some(running_for), cx))
            });
            shown(cx)
        };
        let ended = |cx: &mut TestAppContext, outcome: &Outcome| {
            cx.update(|cx| terminal.update(cx, |terminal, cx| terminal.job_ended(outcome, cx)))
        };
        let toggle = |cx: &mut TestAppContext| {
            cx.update(|cx| terminal.update(cx, |terminal, cx| terminal.toggle(cx)))
        };

        assert!(!shown(cx));
        // A job that is over in a moment never brings the terminal up.
        assert!(!watch(cx, Duration::from_millis(500)));
        assert!(watch(cx, Duration::from_secs(3)));

        // Put away by hand, it stays away for the rest of the job.
        toggle(cx);
        assert!(!watch(cx, Duration::from_secs(4)));
        ended(cx, &Outcome::Done(String::new()));
        assert!(!shown(cx));

        // The next job that takes a while brings it up again, and one that worked takes it away.
        assert!(watch(cx, Duration::from_secs(3)));
        ended(cx, &Outcome::Done(String::new()));
        assert!(!shown(cx));

        // One that did not work leaves it up, for its output to be read.
        assert!(watch(cx, Duration::from_secs(3)));
        ended(cx, &Outcome::Cancelled("更新工具链 stable".into()));
        assert!(shown(cx));

        // From then on it is the user's: a job that ends leaves it where it is.
        watch(cx, Duration::from_secs(3));
        ended(cx, &Outcome::Done(String::new()));
        assert!(shown(cx));
        toggle(cx);
        assert!(!shown(cx));
        // Shown by hand, likewise.
        toggle(cx);
        watch(cx, Duration::from_secs(3));
        ended(cx, &Outcome::Done(String::new()));
        assert!(shown(cx));
    }
}
