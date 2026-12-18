//! The application: screen stack, palette, worker ownership and status line.

use std::collections::HashMap;
use std::sync::mpsc::{RecvTimeoutError, SyncSender};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::{Constraint, HorizontalAlignment, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::Span;
use ratatui::widgets::{Block, Paragraph};

use crate::chrome;
use crate::model::colors::TerminalColors;
use crate::paths::Paths;
use crate::runtime::{CancelToken, JobId, JobResult, Msg, Runtime, ScreenId, Task, spawn_task};
use crate::screens::{Screen, ScreenAction, ScreenKind};
use crate::theme::Palette;
use crate::ui::dialog::{Dialog, DialogResult};
use crate::ui::{Glyphs, Ui};

/// Smallest terminal width the screens are drawn at.
pub const MIN_WIDTH: u16 = 40;

/// Smallest terminal height the screens are drawn at.
pub const MIN_HEIGHT: u16 = 10;

/// How long a status message stays on screen.
const STATUS_TTL: Duration = Duration::from_secs(4);

/// A save or revert request, usually mapped from a `Ctrl` chord.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Command {
    /// Save the current editor to its theme.
    Save,
    /// Save the current editor under a new name.
    SaveAs,
    /// Reload the editor from its theme.
    Revert,
}

/// One screen instance plus the id worker results route back to.
struct ScreenEntry {
    id: ScreenId,
    screen: Screen,
}

/// Everything the running application owns.
pub struct App {
    paths: Paths,
    screens: Vec<ScreenEntry>,
    dialog: Option<Dialog>,
    colors: TerminalColors,
    palette: Palette,
    glyphs: Glyphs,
    status: Option<(String, Instant)>,
    too_small: bool,
    area: Rect,
    runtime: Runtime,
    next_screen_id: u64,
    next_job_id: JobId,
    jobs: HashMap<JobId, (ScreenId, CancelToken)>,
    quit: bool,
    quit_preparing: bool,
    quit_deferred: bool,
}

impl App {
    /// Build the app on the main menu with Unicode glyphs.
    pub fn new(paths: Paths) -> Self {
        Self::with_glyphs(paths, Glyphs::new(false))
    }

    /// Build the app on the main menu with the given glyph set.
    pub fn with_glyphs(paths: Paths, glyphs: Glyphs) -> Self {
        let colors = TerminalColors::default();
        let palette = Palette::from_colors(&colors);
        let mut app = Self {
            palette,
            colors,
            screens: Vec::new(),
            dialog: None,
            status: None,
            too_small: false,
            area: Rect::default(),
            runtime: Runtime::new(),
            next_screen_id: 1,
            next_job_id: 1,
            jobs: HashMap::new(),
            quit: false,
            quit_preparing: false,
            quit_deferred: false,
            paths: paths.clone(),
            glyphs,
        };
        let mut main = Screen::new(ScreenKind::Main, &paths);
        let action = main.opened(&paths);
        app.screens.push(ScreenEntry {
            id: ScreenId(app.next_screen_id),
            screen: main,
        });
        app.next_screen_id += 1;
        app.apply(action);
        app
    }

    /// Handle a key press from the event loop.
    pub fn handle_key(&mut self, key: KeyEvent) {
        if self.quit_preparing {
            return;
        }
        let quit_chord = key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('q'));
        if quit_chord {
            self.request_quit();
            return;
        }
        if self.too_small {
            if matches!(key.code, KeyCode::Esc | KeyCode::Char('q')) {
                self.request_quit();
            }
            return;
        }
        if let Some(dialog) = self.dialog.as_mut() {
            if let Some(result) = dialog.handle_key(key) {
                self.resolve_dialog(result);
            }
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            let command = if key.modifiers.contains(KeyModifiers::SHIFT)
                && matches!(key.code, KeyCode::Char('s') | KeyCode::Char('S'))
            {
                Some(Command::SaveAs)
            } else {
                match key.code {
                    KeyCode::Char('s') => Some(Command::Save),
                    KeyCode::Char('r') => Some(Command::Revert),
                    _ => None,
                }
            };
            if let Some(command) = command {
                self.command(command);
                return;
            }
        }
        let paths = self.paths.clone();
        let Some(entry) = self.screens.last_mut() else {
            return;
        };
        let action = entry.screen.handle_key(key, &paths);
        self.apply(action);
    }

    /// Run a save or revert command against the current screen.
    pub fn command(&mut self, command: Command) {
        let paths = self.paths.clone();
        let action = match self.screens.last_mut() {
            Some(entry) => entry.screen.command(command, &paths),
            None => ScreenAction::None,
        };
        self.apply(action);
    }

    /// The dialog currently on screen, if any.
    pub fn dialog(&self) -> Option<&Dialog> {
        self.dialog.as_ref()
    }

    /// Show `dialog` over the current screen.
    pub fn open_dialog(&mut self, dialog: Dialog) {
        self.dialog = Some(dialog);
    }

    /// Close the current dialog and deliver `result` to the screen that asked.
    pub fn resolve_dialog(&mut self, result: DialogResult) {
        self.dialog = None;
        let paths = self.paths.clone();
        let action = match self.screens.last_mut() {
            Some(entry) => entry.screen.on_dialog(result, &paths),
            None => ScreenAction::None,
        };
        self.apply(action);
    }

    /// Draw the current screen and, when set, the status line.
    ///
    /// The layout is derived from the frame's live area, so the UI reflows as
    /// soon as the terminal shrinks — when the on-screen keyboard opens, for
    /// instance — even if no resize event has been read yet. Resize state is
    /// updated by [`App::update`], keeping drawing read-only.
    pub fn render(&self, frame: &mut Frame) {
        let area = frame.area();
        if area.width < MIN_WIDTH || area.height < MIN_HEIGHT {
            self.render_too_small(frame, area);
            return;
        }
        let ui = Ui {
            palette: self.palette,
            glyphs: self.glyphs,
        };
        let [header_area, content_area, footer_area] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .areas(area);
        self.render_header(frame, header_area, &ui);
        if let Some(entry) = self.screens.last() {
            entry.screen.render(frame, content_area, &ui);
        }
        self.render_footer(frame, footer_area, &ui);
        if let Some(dialog) = &self.dialog {
            frame.render_widget(dialog.widget(&ui), area);
        }
    }

    /// Draw the one-row header: the gradient title and, on sub-screens, the
    /// breadcrumb section.
    fn render_header(&self, frame: &mut Frame, area: Rect, ui: &Ui) {
        let mut title = chrome::gradient_title("termux-settings", ui.palette.dark);
        if self.screens.len() > 1 {
            title.spans.push(Span::styled(
                format!(" {} ", ui.glyphs.breadcrumb()),
                Style::default().fg(ui.palette.muted),
            ));
            title.spans.push(Span::styled(
                self.current().title(),
                Style::default()
                    .fg(chrome::accent(ui.palette.dark))
                    .add_modifier(Modifier::BOLD),
            ));
        }
        frame.render_widget(
            Paragraph::new(title).style(Style::default().bg(ui.palette.panel)),
            area,
        );
    }

    /// Draw the bottom row: the status message when set, otherwise the
    /// context-sensitive help bar.
    fn render_footer(&self, frame: &mut Frame, area: Rect, ui: &Ui) {
        if let Some((message, _)) = &self.status {
            frame.render_widget(
                Paragraph::new(message.as_str())
                    .alignment(HorizontalAlignment::Center)
                    .style(
                        Style::default()
                            .bg(ui.palette.panel)
                            .fg(ui.palette.foreground),
                    ),
                area,
            );
        } else {
            let line = chrome::help_bar(
                &self.current().help(),
                chrome::accent(ui.palette.dark),
                ui.palette.muted,
                ui.glyphs,
            );
            frame.render_widget(
                Paragraph::new(line).style(Style::default().bg(ui.palette.panel)),
                area,
            );
        }
    }

    /// Advance time-driven state: expire a stale status message.
    pub fn tick(&mut self, now: Instant) {
        if let Some((_, shown)) = &self.status
            && now.duration_since(*shown) >= STATUS_TTL
        {
            self.status = None;
        }
    }

    /// Apply one message from the event loop or a worker.
    pub fn update(&mut self, msg: Msg) {
        match msg {
            Msg::Tick(now) => self.tick(now),
            Msg::Key(key) => self.handle_key(key),
            Msg::Resize(width, height) => self.set_area(Rect::new(0, 0, width, height)),
            Msg::Reloaded(false) => self.reload_failed(),
            Msg::Reloaded(true) => {}
            Msg::PromptCaptured(lines) => {
                self.deliver_to_current(JobResult::PromptCaptured(lines));
            }
            Msg::FontsScanned(result) => {
                self.deliver_to_current(JobResult::FontsScanned(result));
            }
            Msg::InputClosed => {}
            Msg::TaskProgress {
                owner,
                job,
                name,
                received,
                total,
            } => {
                if self
                    .jobs
                    .get(&job)
                    .is_some_and(|(job_owner, token)| *job_owner == owner && !token.is_cancelled())
                {
                    self.deliver_to_owner(
                        owner,
                        JobResult::DownloadProgress {
                            name,
                            received,
                            total,
                        },
                    );
                }
            }
            Msg::TaskResult { owner, job, result } => {
                let Some((tracked_owner, token)) = self.jobs.remove(&job) else {
                    return;
                };
                if token.is_cancelled() || tracked_owner != owner {
                    return;
                }
                if owner == ScreenId::APP {
                    self.apply_app_job_result(result);
                } else {
                    self.deliver_to_owner(owner, result);
                }
                self.maybe_finish_deferred_quit();
            }
        }
    }

    fn deliver_to_current(&mut self, result: JobResult) {
        let Some(owner) = self.screens.last().map(|entry| entry.id) else {
            return;
        };
        self.deliver_to_owner(owner, result);
    }

    fn deliver_to_owner(&mut self, owner: ScreenId, result: JobResult) {
        let paths = self.paths.clone();
        let action = match self.screens.iter_mut().find(|entry| entry.id == owner) {
            Some(entry) => entry.screen.on_job_result(result, &paths),
            None => return,
        };
        self.apply(action);
        self.maybe_finish_deferred_quit();
    }

    fn reload_failed(&mut self) {
        let combined = self.status.as_ref().and_then(|(message, _)| {
            (!message.contains("termux-reload-settings"))
                .then(|| format!("{message} Run termux-reload-settings to refresh."))
        });
        let message =
            combined.unwrap_or_else(|| "Run termux-reload-settings to refresh.".to_owned());
        self.set_status(&message);
    }

    fn apply_app_job_result(&mut self, result: JobResult) {
        match result {
            JobResult::Reloaded(false) => self.reload_failed(),
            JobResult::Reloaded(true) => {}
            JobResult::FontRestored(Ok(_)) => {
                self.quit_preparing = false;
                self.request_quit();
            }
            JobResult::FontRestored(Err(error)) => {
                self.quit_preparing = false;
                self.open_dialog(Dialog::message(
                    &format!("Could not restore preview font: {error}"),
                    "Restore failed",
                ));
            }
            _ => {}
        }
    }

    fn maybe_finish_deferred_quit(&mut self) {
        if self.quit
            || self.quit_preparing
            || !self.quit_deferred
            || self.screens.iter().any(|entry| entry.screen.defers_quit())
        {
            return;
        }
        self.quit_deferred = false;
        self.request_quit();
    }

    /// Record the terminal size and let the current screen re-derive geometry.
    pub fn set_area(&mut self, area: Rect) {
        self.area = area;
        self.too_small = area.width < MIN_WIDTH || area.height < MIN_HEIGHT;
        if self.too_small {
            return;
        }
        let content = Self::content_area(area);
        if let Some(entry) = self.screens.last_mut() {
            entry.screen.on_resize(content);
        }
    }

    fn content_area(area: Rect) -> Rect {
        let [_header, content, _footer] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .areas(area);
        content
    }

    /// Draw the guard shown when the terminal is below [`MIN_WIDTH`] by
    /// [`MIN_HEIGHT`].
    fn render_too_small(&self, frame: &mut Frame, area: Rect) {
        frame.render_widget(
            Block::default().style(
                Style::default()
                    .bg(self.palette.background)
                    .fg(self.palette.foreground),
            ),
            area,
        );
        if area.width == 0 || area.height == 0 {
            return;
        }
        let row = Rect {
            x: area.x,
            y: area.y + area.height / 2,
            width: area.width,
            height: 1,
        };
        frame.render_widget(
            Paragraph::new(format!(
                "terminal too small ({MIN_WIDTH}×{MIN_HEIGHT} minimum)"
            ))
            .alignment(HorizontalAlignment::Center)
            .style(Style::default().fg(chrome::accent(self.palette.dark))),
            row,
        );
    }

    /// The screen on top of the stack.
    pub fn current(&self) -> &Screen {
        &self
            .screens
            .last()
            .expect("the screen stack is never empty")
            .screen
    }

    /// The screen on top of the stack, mutably.
    pub fn current_mut(&mut self) -> &mut Screen {
        &mut self
            .screens
            .last_mut()
            .expect("the screen stack is never empty")
            .screen
    }

    /// The derived UI palette.
    pub fn palette(&self) -> &Palette {
        &self.palette
    }

    /// Whether the event loop should stop.
    pub fn should_quit(&self) -> bool {
        self.quit
    }

    /// Whether any worker tasks are in flight.
    pub fn has_pending_tasks(&self) -> bool {
        !self.jobs.is_empty()
    }

    /// Whether a transient status message is currently shown.
    pub fn has_status(&self) -> bool {
        self.status.is_some()
    }

    /// Every worker message that has arrived since the last drain.
    pub fn drain(&self) -> Vec<Msg> {
        self.runtime.drain()
    }

    /// Wait up to `timeout` for input or a worker message.
    pub fn recv_timeout(&self, timeout: Duration) -> Result<Msg, RecvTimeoutError> {
        self.runtime.recv_timeout(timeout)
    }

    /// A clone of the bounded channel sender for the terminal input thread.
    pub fn sender(&self) -> SyncSender<Msg> {
        self.runtime.sender()
    }

    /// Restore every screen's uncommitted state, then mark the app as quitting.
    pub fn request_quit(&mut self) {
        if self.quit || self.quit_preparing {
            return;
        }
        if self.screens.iter().any(|entry| entry.screen.defers_quit()) {
            self.quit_deferred = true;
            return;
        }
        let paths = self.paths.clone();
        let mut cleanup = None;
        for entry in &mut self.screens {
            if let Some(task) = entry.screen.quit_task(&paths) {
                cleanup = Some(task);
                break;
            }
        }
        if let Some(task) = cleanup {
            self.quit_preparing = true;
            self.spawn_job(ScreenId::APP, task);
            return;
        }
        self.quit_deferred = false;
        for (_, (_, token)) in self.jobs.drain() {
            token.cancel();
        }
        self.quit = true;
    }

    /// Show `message` in the status line for [`STATUS_TTL`].
    pub fn set_status(&mut self, message: &str) {
        self.status = Some((message.to_owned(), Instant::now()));
    }

    fn spawn_job(&mut self, owner: ScreenId, task: Task) {
        let job = self.next_job_id;
        self.next_job_id += 1;
        let cancel = CancelToken::new();
        self.jobs.insert(job, (owner, cancel.clone()));
        spawn_task(self.runtime.sender(), owner, job, cancel, task);
    }

    fn cancel_owner(&mut self, owner: ScreenId) {
        let ids: Vec<JobId> = self
            .jobs
            .iter()
            .filter(|(_, (job_owner, _))| *job_owner == owner)
            .map(|(job, _)| *job)
            .collect();
        for id in ids {
            if let Some((_, token)) = self.jobs.remove(&id) {
                token.cancel();
            }
        }
    }

    /// Apply the action a screen returned.
    fn apply(&mut self, action: ScreenAction) {
        match action {
            ScreenAction::None => {}
            ScreenAction::Quit => self.request_quit(),
            ScreenAction::Push(kind) => {
                let id = ScreenId(self.next_screen_id);
                self.next_screen_id += 1;
                let mut screen = Screen::new(kind, &self.paths);
                let action = screen.opened(&self.paths);
                self.screens.push(ScreenEntry { id, screen });
                self.apply(action);
            }
            ScreenAction::Pop => {
                if self.screens.len() > 1 {
                    if let Some(entry) = self.screens.pop() {
                        self.cancel_owner(entry.id);
                    }
                    let paths = self.paths.clone();
                    let action = self
                        .screens
                        .last_mut()
                        .map(|entry| entry.screen.reload(&paths));
                    if let Some(action) = action {
                        self.apply(action);
                    }
                    if !self.too_small {
                        let content = Self::content_area(self.area);
                        if content.width > 0
                            && content.height > 0
                            && let Some(entry) = self.screens.last_mut()
                        {
                            entry.screen.on_resize(content);
                        }
                    }
                }
            }
            ScreenAction::Applied {
                colors,
                message,
                reload,
            } => {
                if let Some(colors) = colors {
                    self.colors = colors;
                    self.palette = Palette::from_colors(&self.colors);
                }
                if let Some(message) = message {
                    self.set_status(&message);
                }
                if reload {
                    self.spawn_job(ScreenId::APP, Task::Reload);
                }
            }
            ScreenAction::OpenDialog(dialog) => self.open_dialog(dialog),
            ScreenAction::Job(task) => {
                if let Some(owner) = self.screens.last().map(|entry| entry.id) {
                    self.spawn_job(owner, task);
                }
            }
            ScreenAction::Tasks(tasks) => {
                if let Some(owner) = self.screens.last().map(|entry| entry.id) {
                    for task in tasks {
                        self.spawn_job(owner, task);
                    }
                }
            }
        }
    }
}
