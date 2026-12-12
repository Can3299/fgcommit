//! GPUI application entity.
//!
//! Foundation milestone: the window, repository bar, commit-panel
//! skeleton with the real single-line title field, the working-copy file
//! list and the 2-second status polling loop. Diff viewer, history and
//! stash panels arrive in later milestones; `state` already carries
//! their models so those panels plug into this entity without reshaping
//! the state tree.

pub mod state;

pub use state::{AppState, ToastKind};

use crate::git;
use crate::theme;
use crate::widgets::text_field::TextFieldView;
use gpui::{
    App, Bounds, Context, Entity, Focusable, KeyBinding, MouseButton, MouseDownEvent, Task,
    TitlebarOptions, Window, WindowBounds, WindowOptions, actions, div, prelude::*, px, size,
};
use std::time::{Duration, Instant};

actions!(fgcommit_app, [QuitApp]);

/// Default window size: a landscape rectangle sized for the two-pane
/// layout (400px left pane plus the right-hand viewer).
const DEFAULT_WINDOW_WIDTH: f32 = 1280.0;
const DEFAULT_WINDOW_HEIGHT: f32 = 800.0;
const MIN_WINDOW_WIDTH: f32 = 960.0;
const MIN_WINDOW_HEIGHT: f32 = 600.0;

/// How often the repository status is polled in the background.
const POLL_INTERVAL: Duration = Duration::from_secs(2);
/// Delay before the working indicator appears. Fast operations finish
/// silently; only longer ones show the indicator.
const WORKING_DELAY: Duration = Duration::from_millis(500);
/// Animation interval of the working indicator spinner.
const SPINNER_INTERVAL: Duration = Duration::from_millis(120);
/// How long a toast stays visible before its expiry timer fires.
const TOAST_LIFETIME: Duration = Duration::from_secs(4);
/// Braille spinner frames for the working indicator.
const SPINNER_FRAMES: &[char] = &['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

/// Current spinner glyph for the working indicator.
fn spinner_glyph(frame: usize) -> char {
    SPINNER_FRAMES
        .get(frame % SPINNER_FRAMES.len())
        .copied()
        .unwrap_or('⠋')
}

/// Root view of the application window.
pub struct AppView {
    state: AppState,
    /// Commit-title single-line editor. The entity owns the editing
    /// state; `state.commit_title` is synced from it on every render.
    title_input: Entity<TextFieldView>,
    /// The 2-second polling loop; held so dropping it cannot cancel it.
    _poll_task: Option<Task<()>>,
    /// In-flight status load or folder pick; held for the same reason.
    _task: Option<Task<()>>,
}

impl AppView {
    fn new(cx: &mut Context<Self>) -> Self {
        let repo_path = git::default_repo_path();
        log::info!("starting with repository {}", repo_path.display());
        let title_input = cx.new(|cx| TextFieldView::new(cx, "Commit title..."));
        let mut view = Self {
            state: AppState::new(repo_path),
            title_input,
            _poll_task: None,
            _task: None,
        };
        view.refresh_status(cx);
        view.start_poll_loop(cx);
        view
    }

    /// Show a toast and schedule its expiry. The sequence returned by
    /// the state guards against a stale timer clearing a successor.
    fn show_toast(&mut self, text: String, kind: ToastKind, cx: &mut Context<Self>) {
        let seq = self.state.set_toast(text, kind);
        cx.spawn(async move |view, cx| {
            cx.background_executor().timer(TOAST_LIFETIME).await;
            match view.update(cx, |view, cx| {
                view.state.dismiss_expired(seq);
                cx.notify();
            }) {
                Ok(()) => {}
                Err(err) => log::error!("view gone while expiring toast: {err:#}"),
            }
        })
        .detach();
        cx.notify();
    }

    /// Load the working-copy status on the background executor and apply
    /// the result on the foreground thread. The blocking `git2` call
    /// runs inside a no-await background future, so it never touches the
    /// UI thread; its result and the view update are matched explicitly.
    /// Skipped while another operation is busy so polls cannot pile up.
    fn refresh_status(&mut self, cx: &mut Context<Self>) {
        if self.state.busy {
            log::debug!("status refresh skipped while busy");
            return;
        }
        let seq = self.state.mark_busy();
        // Delayed working indicator: reveal only if this operation is
        // still the current busy one when the delay expires.
        cx.spawn(async move |view, cx| {
            cx.background_executor().timer(WORKING_DELAY).await;
            match view.update(cx, |view, cx| {
                if view.state.show_working_if_current(seq) {
                    cx.notify();
                }
            }) {
                Ok(()) => {}
                Err(err) => log::error!("view gone while showing working indicator: {err:#}"),
            }
        })
        .detach();

        let repo_path = self.state.repo_path.clone();
        let background = cx.background_spawn(async move {
            match git::load_status(&repo_path) {
                Ok(files) => Ok(files),
                Err(err) => Err(format!("{err:#}")),
            }
        });
        self._task = Some(cx.spawn(async move |view, cx| {
            let result = background.await;
            match view.update(cx, |view, cx| match result {
                Ok(files) => {
                    let changed = view.state.files != files;
                    view.state.files = files;
                    view.state.prune_cache();
                    view.state.prune_tabs();
                    if changed {
                        view.state.invalidate_changes_stats();
                    }
                    view.state.clear_busy();
                    cx.notify();
                }
                Err(message) => {
                    log::error!("git::load_status failed: {message}");
                    view.state.clear_busy();
                    view.show_toast(format!("Status failed: {message}"), ToastKind::Error, cx);
                }
            }) {
                Ok(()) => {}
                Err(err) => log::error!("view gone while applying status: {err:#}"),
            }
        }));
    }

    /// Poll the repository every 2 seconds (cheap `git status`) and
    /// advance the working spinner while it is visible.
    fn start_poll_loop(&mut self, cx: &mut Context<Self>) {
        self._poll_task = Some(cx.spawn(async move |view, cx| {
            let mut last_poll = Instant::now();
            loop {
                cx.background_executor().timer(SPINNER_INTERVAL).await;
                let due = last_poll.elapsed() >= POLL_INTERVAL;
                if due {
                    last_poll = Instant::now();
                }
                match view.update(cx, |view, cx| {
                    if view.state.working_visible {
                        view.state.advance_spinner();
                        cx.notify();
                    }
                    if due {
                        view.refresh_status(cx);
                    }
                }) {
                    Ok(()) => {}
                    Err(err) => {
                        log::error!("view gone, stopping polling loop: {err:#}");
                        break;
                    }
                }
            }
        }));
    }

    /// Open the repository folder picker. The dialog is built with this
    /// window as parent on the foreground thread (`gpui::Window`
    /// implements the raw-window-handle traits rfd requires), then the
    /// blocking `pick_folder` plus repo discovery run on the background
    /// executor so the modal dialog never blocks the UI thread.
    fn pick_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let dialog = rfd::FileDialog::new()
            .set_title("Open git repository")
            .set_parent(window);
        let background = cx.background_spawn(async move {
            match dialog.pick_folder() {
                Some(picked) => match git::discover_repo(&picked) {
                    Ok(workdir) => Ok(Some(workdir)),
                    Err(err) => Err(format!("{err:#}")),
                },
                None => Ok(None),
            }
        });
        self._task = Some(cx.spawn(async move |view, cx| {
            let result = background.await;
            match view.update(cx, |view, cx| match result {
                Ok(Some(workdir)) => {
                    log::info!("switching repository to {}", workdir.display());
                    let state = &mut view.state;
                    state.repo_path = workdir;
                    state.files.clear();
                    state.tabs.clear();
                    state.active_tab = None;
                    state.diff_cache.clear();
                    state.history.clear();
                    state.history_cache.clear();
                    state.history_tabs.clear();
                    state.show_working_copy();
                    state.clear_toast();
                    state.confirm_discard = false;
                    state.commit_options_open = false;
                    state.pending_discard = None;
                    view.refresh_status(cx);
                }
                Ok(None) => log::info!("folder picker cancelled by user"),
                Err(message) => {
                    log::error!("opening repository failed: {message}");
                    view.show_toast(format!("Open failed: {message}"), ToastKind::Error, cx);
                }
            }) {
                Ok(()) => {}
                Err(err) => log::error!("view gone after folder pick: {err:#}"),
            }
        }));
    }

    fn on_open_clicked(
        &mut self,
        _event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pick_folder(window, cx);
    }

    fn on_refresh_clicked(
        &mut self,
        _event: &MouseDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.refresh_status(cx);
    }

    fn on_dismiss_toast(
        &mut self,
        _event: &MouseDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.clear_toast();
        cx.notify();
    }
}

/// Accent "Open repo..." header button.
fn open_button() -> gpui::Stateful<gpui::Div> {
    div()
        .id("open-repo")
        .px_3()
        .py_1()
        .rounded(px(theme::RADIUS_BUTTON))
        .bg(theme::accent())
        .text_color(theme::text_on_accent())
        .text_size(px(theme::TEXT_SIZE_BUTTON))
        .cursor_pointer()
        .child("Open repo...")
}

/// Soft "Refresh" header button.
fn refresh_button() -> gpui::Stateful<gpui::Div> {
    div()
        .id("refresh-status")
        .px_3()
        .py_1()
        .rounded(px(theme::RADIUS_BUTTON))
        .bg(theme::soft_button_color(false, false, false))
        .border_1()
        .border_color(theme::border_color())
        .text_color(theme::text_primary())
        .text_size(px(theme::TEXT_SIZE_BUTTON))
        .cursor_pointer()
        .child("Refresh")
}

impl Render for AppView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The title entity owns editing; mirror its text into the model
        // so `can_commit` and later commit flows read one source.
        let title_text = self.title_input.read(cx).state().text().to_string();
        if self.state.commit_title != title_text {
            self.state.commit_title = title_text;
        }
        let can_commit = self.state.can_commit();
        let staged = self.state.staged_count();
        let working = self.state.working_visible;
        let spinner = spinner_glyph(self.state.spinner_frame);

        let file_rows: Vec<_> = self
            .state
            .files
            .iter()
            .map(|file| {
                let mut flags = String::new();
                if file.staged {
                    flags.push('S');
                }
                if file.unstaged {
                    flags.push('U');
                }
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .rounded(px(theme::RADIUS_ROW))
                    .bg(theme::row_background())
                    .border_1()
                    .border_color(theme::row_border())
                    .child(
                        div()
                            .w(px(18.))
                            .text_center()
                            .rounded(px(theme::RADIUS_BADGE))
                            .bg(theme::status_tint(file.kind))
                            .border_1()
                            .border_color(theme::status_color(file.kind))
                            .text_color(theme::status_color(file.kind))
                            .text_size(px(theme::TEXT_SIZE_BADGE))
                            .child(file.kind.code().to_string()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(file.path.display().to_string()),
                    )
                    .child(
                        div()
                            .text_color(theme::text_muted())
                            .text_size(px(theme::TEXT_SIZE_BADGE))
                            .child(flags),
                    )
                    .into_any_element()
            })
            .collect();

        let toast_element = match self.state.toast.clone() {
            Some(toast) => {
                let (background, border) = theme::toast_colors(toast.kind);
                div()
                    .flex()
                    .flex_row()
                    .justify_center()
                    .p_2()
                    .child(
                        div()
                            .id("dismiss-toast")
                            .px_4()
                            .py_2()
                            .rounded(px(theme::RADIUS_TOAST))
                            .bg(background)
                            .border_1()
                            .border_color(border)
                            .text_color(theme::text_on_accent())
                            .text_size(px(theme::TEXT_SIZE_BODY))
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_dismiss_toast))
                            .child(toast.text),
                    )
                    .into_any_element()
            }
            None => div().into_any_element(),
        };

        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(theme::background())
            .text_color(theme::text_primary())
            .text_size(px(theme::TEXT_SIZE_BODY))
            // Header: repository bar.
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .p_2()
                    .border_b_1()
                    .border_color(theme::border_color())
                    .bg(theme::surface())
                    .child(
                        div()
                            .text_size(px(theme::TEXT_SIZE_TITLE))
                            .text_color(theme::accent())
                            .child("FGCommit"),
                    )
                    .child(
                        open_button()
                            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_open_clicked)),
                    )
                    .child(
                        refresh_button().on_mouse_down(
                            MouseButton::Left,
                            cx.listener(Self::on_refresh_clicked),
                        ),
                    )
                    .child(
                        div()
                            .text_color(theme::text_muted())
                            .child(format!("Repo: {}", self.state.repo_path.display())),
                    )
                    .child(
                        div()
                            .flex_1()
                            .flex()
                            .flex_row()
                            .justify_end()
                            .gap_2()
                            .text_color(theme::accent())
                            .child(if working {
                                format!("{spinner} Working...")
                            } else {
                                String::new()
                            }),
                    ),
            )
            // Body: two panes.
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    // Left pane: commit panel skeleton + file list.
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .w(px(theme::PANE_WIDTH))
                            .h_full()
                            .min_h_0()
                            .border_r_1()
                            .border_color(theme::border_color())
                            .bg(theme::surface())
                            .p_2()
                            .gap_2()
                            // Commit panel skeleton.
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .p_3()
                                    .rounded(px(theme::RADIUS_CARD))
                                    .bg(theme::background())
                                    .border_1()
                                    .border_color(theme::border_color())
                                    .child(
                                        div()
                                            .text_size(px(theme::TEXT_SIZE_SECTION))
                                            .text_color(theme::text_muted())
                                            .child("COMMIT ACTIONS"),
                                    )
                                    .child(self.title_input.clone())
                                    .child(
                                        div().flex().flex_row().child(
                                            div()
                                                .px_3()
                                                .py_1()
                                                .rounded(px(theme::RADIUS_BUTTON))
                                                .bg(theme::primary_button_color(
                                                    false,
                                                    false,
                                                    !can_commit,
                                                ))
                                                .text_color(if can_commit {
                                                    theme::text_on_accent()
                                                } else {
                                                    theme::text_muted()
                                                })
                                                .text_size(px(theme::TEXT_SIZE_BUTTON))
                                                .child("Commit"),
                                        ),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(theme::TEXT_SIZE_BADGE))
                                            .text_color(theme::text_muted())
                                            .child(format!("{} staged file(s)", staged)),
                                    ),
                            )
                            // File list.
                            .child(
                                div()
                                    .text_size(px(theme::TEXT_SIZE_SECTION))
                                    .text_color(theme::text_muted())
                                    .child("CHANGES"),
                            )
                            .child(
                                div()
                                    .id("file-list")
                                    .flex()
                                    .flex_col()
                                    .flex_1()
                                    .min_h_0()
                                    .gap_1()
                                    .overflow_scroll()
                                    .children(file_rows),
                            ),
                    )
                    // Right pane: diff viewer arrives in a later milestone.
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .p_2()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .flex_1()
                                    .items_center()
                                    .justify_center()
                                    .gap_2()
                                    .rounded(px(theme::RADIUS_CARD))
                                    .bg(theme::surface())
                                    .border_1()
                                    .border_color(theme::border_color())
                                    .child(
                                        div()
                                            .text_color(theme::text_muted())
                                            .child("Diff viewer arrives in a later milestone."),
                                    ),
                            ),
                    ),
            )
            .child(toast_element)
    }
}

/// Build and run the GPUI application.
pub fn run() {
    gpui_platform::application().run(|cx: &mut App| {
        crate::widgets::text_field::init(cx);
        cx.bind_keys([KeyBinding::new("secondary-q", QuitApp, None)]);
        cx.on_action(|_: &QuitApp, cx: &mut App| cx.quit());

        let bounds = Bounds::centered(
            None,
            size(px(DEFAULT_WINDOW_WIDTH), px(DEFAULT_WINDOW_HEIGHT)),
            cx,
        );
        let opening = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(MIN_WINDOW_WIDTH), px(MIN_WINDOW_HEIGHT))),
                titlebar: Some(TitlebarOptions {
                    title: Some("FGCommit — Git Commit GUI".into()),
                    ..Default::default()
                }),
                app_id: Some("fgcommit".to_string()),
                ..Default::default()
            },
            |_, cx| cx.new(AppView::new),
        );
        cx.spawn(async move |cx| match opening.await {
            Ok(window) => {
                if let Err(err) = window.update(cx, |view, window, cx| {
                    let focus_handle = view.title_input.focus_handle(cx);
                    window.focus(&focus_handle, cx);
                    cx.activate(true);
                }) {
                    log::error!("failed to focus commit title field: {err:#}");
                }
            }
            Err(err) => log::error!("failed to open window: {err:#}"),
        })
        .detach();
    });
}

#[cfg(test)]
mod tests {
    use super::{SPINNER_FRAMES, spinner_glyph};

    #[test]
    fn spinner_glyph_cycles_through_frames() {
        assert_eq!(spinner_glyph(0), SPINNER_FRAMES[0]);
        assert_eq!(spinner_glyph(1), SPINNER_FRAMES[1]);
        assert_eq!(spinner_glyph(SPINNER_FRAMES.len()), SPINNER_FRAMES[0]);
        assert_eq!(spinner_glyph(SPINNER_FRAMES.len() + 2), SPINNER_FRAMES[2]);
    }
}
