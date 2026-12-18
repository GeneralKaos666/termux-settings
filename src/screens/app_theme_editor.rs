//! Edit the curated `termux.properties` settings.

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::Frame;
use ratatui::layout::{Constraint, HorizontalAlignment, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::widgets::{Block, Paragraph};

use crate::app::Command;
use crate::chrome;
use crate::model::app_theme::{AppTheme, CURATED_FIELDS, FieldKind, FieldSpec, validate_value};
use crate::paths::Paths;
use crate::runtime::{AppThemeSaveStep, JobResult, Task};
use crate::screens::ScreenAction;
use crate::ui::dialog::{Dialog, DialogResult};
use crate::ui::form;
use crate::ui::input::Field;
use crate::ui::{Ui, pane};

/// Form rows the editor assumes are visible until the first render measures
/// the pane.
const DEFAULT_VISIBLE_ROWS: usize = 12;

/// Columns reserved for a field's label.
const LABEL_WIDTH: u16 = 26;

/// Columns reserved for the muted key name at the row's end.
const KEY_WIDTH: u16 = 18;

/// One editable row of the form.
pub struct Row {
    /// The curated field this row edits.
    pub spec: &'static FieldSpec,
    /// The selected choice of a selector row; [`None`] means unset.
    pub selection: Option<usize>,
    /// The text buffer of a text or integer row.
    pub field: Field,
    /// Whether the current value fails validation.
    pub invalid: bool,
}

impl Row {
    /// The value the row currently describes.
    fn current(&self) -> String {
        match self.spec.kind {
            FieldKind::Bool | FieldKind::Choice => self
                .selection
                .and_then(|index| self.choices().get(index).copied())
                .unwrap_or_default()
                .to_owned(),
            FieldKind::Text | FieldKind::Int => self.field.value().trim().to_owned(),
        }
    }

    /// Whether the row renders as a selector rather than a text field.
    fn is_selector(&self) -> bool {
        matches!(self.spec.kind, FieldKind::Bool | FieldKind::Choice)
    }

    /// The values a selector cycles through, in order.
    fn choices(&self) -> Vec<&'static str> {
        choices_for(self.spec)
    }

    /// Store `value`, updating the selector index or text field as appropriate.
    pub fn set_value(&mut self, value: &str) {
        if self.is_selector() {
            self.selection = (!value.is_empty())
                .then(|| self.choices().iter().position(|choice| *choice == value))
                .flatten();
        } else {
            self.field.set_value(value);
        }
        self.invalid = (!value.is_empty()) && validate_value(self.spec, value).is_err();
    }
}

/// The values a selector field cycles through, in order.
fn choices_for(spec: &FieldSpec) -> Vec<&'static str> {
    match spec.kind {
        FieldKind::Bool => vec!["true", "false"],
        FieldKind::Choice => spec.choices.to_vec(),
        FieldKind::Text | FieldKind::Int => Vec::new(),
    }
}

/// The step a dialog answer resumes.
#[derive(Clone, Debug)]
pub enum ThemePending {
    /// Back up, then write these values.
    BackupThenWrite { values: AppTheme },
}

/// A slot of the rendered form.
#[derive(Copy, Clone)]
enum Slot {
    Hint,
    Section(&'static str),
    Field(usize),
}

/// The app-theme editor's state.
pub struct AppThemeEditor {
    /// One row per curated field, in schema order.
    pub rows: Vec<Row>,
    /// Index into [`AppThemeEditor::rows`] with the keyboard.
    pub focus: usize,
    /// First form row drawn, so the focused field stays visible.
    pub scroll: usize,
    /// The values last read from or written to `termux.properties`.
    theme: AppTheme,
    /// The file the rows edit, shown above them.
    path_hint: String,
    /// The step a dialog answer resumes.
    pending: Option<ThemePending>,
    /// Values currently being saved across the asynchronous save flow.
    save_values: Option<AppTheme>,
    visible_rows: usize,
    /// Why `termux.properties` could not be read, when it could not.
    load_error: Option<String>,
    load_pending: bool,
    save_pending: bool,
    load_revert: bool,
}

impl AppThemeEditor {
    /// Build the rows from defaults; `termux.properties` loads on open.
    pub fn new(paths: &Paths) -> Self {
        let theme = AppTheme::default();
        let rows: Vec<Row> = CURATED_FIELDS
            .iter()
            .map(|spec| {
                let current = theme.get(spec.key).to_owned();
                let mut row = Row {
                    spec,
                    selection: None,
                    field: Field::new(""),
                    invalid: false,
                };
                row.set_value(&current);
                row
            })
            .collect();
        Self {
            rows,
            focus: 0,
            scroll: 0,
            theme,
            path_hint: paths.termux_properties().display().to_string(),
            pending: None,
            save_values: None,
            visible_rows: DEFAULT_VISIBLE_ROWS,
            load_error: None,
            load_pending: true,
            save_pending: false,
            load_revert: false,
        }
    }

    /// Ask a worker to read `termux.properties`.
    pub fn opened(&mut self, paths: &Paths) -> ScreenAction {
        self.load_pending = true;
        self.load_revert = false;
        self.load_error = None;
        ScreenAction::Job(Task::LoadAppTheme {
            paths: paths.clone(),
        })
    }

    /// Whether quitting must wait for an in-flight save.
    pub fn defers_quit(&self) -> bool {
        self.save_pending
    }

    /// Apply one worker result to this editor.
    pub fn on_job_result(&mut self, result: JobResult, _paths: &Paths) -> ScreenAction {
        match result {
            JobResult::AppThemeLoaded(Ok(theme)) => {
                self.load_pending = false;
                let revert = std::mem::take(&mut self.load_revert);
                self.load_error = None;
                self.theme = theme;
                self.load_rows();
                if revert {
                    ScreenAction::status("Reverted to the file's current values.")
                } else {
                    ScreenAction::None
                }
            }
            JobResult::AppThemeLoaded(Err(error)) => {
                self.load_pending = false;
                let revert = std::mem::take(&mut self.load_revert);
                if revert {
                    return ScreenAction::status(&format!("Revert failed: {error}"));
                }
                self.load_error = Some(error.clone());
                self.theme = AppTheme::default();
                self.load_rows();
                ScreenAction::OpenDialog(Dialog::message(
                    &format!("Could not read termux.properties: {error}"),
                    "App theme",
                ))
            }
            JobResult::AppThemeSaved(Ok(AppThemeSaveStep::NeedsBackup)) => {
                self.save_pending = false;
                let values = self.save_values.take().unwrap_or_default();
                self.pending = Some(ThemePending::BackupThenWrite {
                    values: values.clone(),
                });
                self.save_values = Some(values);
                ScreenAction::OpenDialog(Dialog::confirm(
                    "Back up termux.properties before saving?",
                    "Back up",
                    "Skip",
                ))
            }
            JobResult::AppThemeSaved(Ok(AppThemeSaveStep::Saved)) => {
                self.save_pending = false;
                self.pending = None;
                if let Some(values) = self.save_values.take() {
                    self.theme = values;
                }
                self.load_rows();
                ScreenAction::status_and_reload("Saved termux.properties.")
            }
            JobResult::AppThemeSaved(Err(error)) => {
                self.save_pending = false;
                self.pending = None;
                self.save_values = None;
                if error.starts_with("could not back up") {
                    ScreenAction::OpenDialog(Dialog::message(&error, "Backup failed"))
                } else {
                    ScreenAction::status(&error)
                }
            }
            _ => ScreenAction::None,
        }
    }

    /// Run the save or revert flow `command` asks for.
    pub fn command(&mut self, command: Command, paths: &Paths) -> ScreenAction {
        if self.load_pending {
            return ScreenAction::status("Loading app theme…");
        }
        match command {
            Command::Save => {
                if self.save_pending {
                    return ScreenAction::status("Save in progress");
                }
                if self.load_error.is_some() {
                    return ScreenAction::status("Not saved: settings unreadable");
                }
                self.start_save(paths)
            }
            Command::Revert => {
                if self.save_pending {
                    return ScreenAction::status("Save in progress");
                }
                self.start_revert(paths)
            }
            Command::SaveAs => ScreenAction::None,
        }
    }

    /// The key bindings the help bar shows for this screen.
    pub fn help(&self) -> Vec<(&'static str, &'static str)> {
        vec![
            ("↑/↓", "field"),
            ("←/→", "cycle"),
            ("ctrl+s", "save"),
            ("ctrl+r", "revert"),
            ("Esc", "back"),
        ]
    }

    /// Save the validated values on a worker, asking for a backup when needed.
    pub fn start_save(&mut self, paths: &Paths) -> ScreenAction {
        let values = match self.collect() {
            Ok(values) => values,
            Err((_key, message)) => {
                return ScreenAction::OpenDialog(Dialog::message(&message, "Invalid setting"));
            }
        };
        self.save_values = Some(values.clone());
        self.save_pending = true;
        ScreenAction::Job(Task::SaveAppTheme {
            paths: paths.clone(),
            values,
            backup: None,
        })
    }

    /// Reload every row from `termux.properties` on a worker.
    pub fn start_revert(&mut self, paths: &Paths) -> ScreenAction {
        self.load_pending = true;
        self.load_revert = true;
        self.load_error = None;
        ScreenAction::Job(Task::LoadAppTheme {
            paths: paths.clone(),
        })
    }

    /// Advance the save flow once a dialog has answered.
    pub fn on_dialog(&mut self, result: DialogResult, paths: &Paths) -> ScreenAction {
        let Some(pending) = self.pending.take() else {
            return ScreenAction::None;
        };
        match (pending, result) {
            (ThemePending::BackupThenWrite { values }, DialogResult::Confirmed(confirmed)) => {
                self.save_values = Some(values.clone());
                self.save_pending = true;
                ScreenAction::Job(Task::SaveAppTheme {
                    paths: paths.clone(),
                    values,
                    backup: Some(confirmed),
                })
            }
            (ThemePending::BackupThenWrite { .. }, _) => ScreenAction::None,
        }
    }

    /// The validated values, or the first row's key and its error message.
    pub fn collect(&self) -> Result<AppTheme, (String, String)> {
        let mut theme = AppTheme::default();
        for row in &self.rows {
            match validate_value(row.spec, &row.current()) {
                Ok(value) => theme.set(row.spec.key, &value),
                Err(message) => return Err((row.spec.key.to_owned(), message)),
            }
        }
        Ok(theme)
    }

    /// Handle a key press, returning the action the app should apply.
    pub fn handle_key(&mut self, key: KeyEvent) -> ScreenAction {
        if self.load_pending {
            return if key.code == KeyCode::Esc {
                ScreenAction::Pop
            } else {
                ScreenAction::None
            };
        }
        match key.code {
            KeyCode::Esc => {
                if self.save_pending {
                    return ScreenAction::status("Save in progress");
                }
                return ScreenAction::Pop;
            }
            KeyCode::Tab | KeyCode::Down => {
                self.focus = (self.focus + 1).min(self.rows.len() - 1);
                self.scroll_to_focus();
                return ScreenAction::None;
            }
            KeyCode::BackTab | KeyCode::Up => {
                self.focus = self.focus.saturating_sub(1);
                self.scroll_to_focus();
                return ScreenAction::None;
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Enter
                if self.rows[self.focus].is_selector() =>
            {
                let forward = key.code != KeyCode::Left;
                self.cycle(forward);
                self.validate_focus();
                return ScreenAction::None;
            }
            _ => {}
        }
        if self.rows[self.focus].field.handle_key(key) {
            self.validate_focus();
        }
        ScreenAction::None
    }

    /// Move the focused selector to the next choice, or to unset.
    fn cycle(&mut self, forward: bool) {
        let row = &mut self.rows[self.focus];
        let choices = row.choices();
        let next = match (row.selection, forward) {
            (Some(index), true) if index + 1 < choices.len() => Some(index + 1),
            (Some(_), true) => None,
            (Some(index), false) => index.checked_sub(1),
            (None, true) => (!choices.is_empty()).then_some(0),
            (None, false) => choices.len().checked_sub(1),
        };
        row.selection = next;
    }

    /// Recompute the focused row's error state.
    fn validate_focus(&mut self) {
        let row = &mut self.rows[self.focus];
        let current = row.current();
        row.invalid = !current.is_empty() && validate_value(row.spec, &current).is_err();
    }

    /// Reset every row from [`AppThemeEditor::theme`].
    fn load_rows(&mut self) {
        for row in &mut self.rows {
            let current = self.theme.get(row.spec.key).to_owned();
            row.set_value(&current);
        }
    }

    /// Move [`AppThemeEditor::scroll`] the least amount that keeps the focused
    /// row inside the visible rows.
    fn scroll_to_focus(&mut self) {
        self.scroll = self.scroll_for(self.visible_rows);
    }

    /// The first form row needed to keep the focused row in `visible_rows`,
    /// derived from the current frame so drawing stays read-only.
    fn scroll_for(&self, visible_rows: usize) -> usize {
        if visible_rows == 0 {
            return self.scroll;
        }
        let row = row_of(self.focus);
        if row < self.scroll {
            row
        } else if row >= self.scroll + visible_rows {
            row + 1 - visible_rows
        } else {
            self.scroll
        }
    }

    /// Draw the form.
    pub fn render(&self, frame: &mut Frame, area: Rect, ui: &Ui) {
        frame.render_widget(
            Block::default().style(
                Style::default()
                    .bg(ui.palette.background)
                    .fg(ui.palette.foreground),
            ),
            area,
        );
        self.render_form(frame, area, ui);
    }

    /// Re-derive the visible row count after a resize.
    pub fn on_resize(&mut self, area: Rect) {
        self.visible_rows = area.height.saturating_sub(2) as usize;
        self.scroll_to_focus();
    }

    /// Draw the scrolling form of section rules and labelled rows.
    fn render_form(&self, frame: &mut Frame, area: Rect, ui: &Ui) {
        let title = if self.load_pending {
            " app theme · loading"
        } else if self.load_error.is_some() {
            " app theme (error)"
        } else {
            " app theme"
        };
        let block = pane(ui, title);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        let slots = slots();
        let visible = self.visible_rows.min(inner.height as usize);
        let scroll = self.scroll_for(visible);
        let end = (scroll + visible).min(slots.len());
        for (row, slot) in slots.iter().enumerate().take(end).skip(scroll) {
            let row_area = Rect {
                x: inner.x,
                y: inner.y + (row - scroll) as u16,
                width: inner.width,
                height: 1,
            };
            match *slot {
                Slot::Hint => frame.render_widget(
                    Paragraph::new(format!("Editing {}", self.path_hint))
                        .style(Style::default().fg(ui.palette.muted)),
                    row_area,
                ),
                Slot::Section(section) => {
                    form::section_rule(frame, row_area, section, ui);
                }
                Slot::Field(index) => {
                    render_row(frame, row_area, &self.rows[index], self.focus == index, ui)
                }
            }
        }
    }
}

/// The rendered form rows: the path hint, a rule per section and a row per
/// field, in schema order.
fn slots() -> Vec<Slot> {
    let mut slots = vec![Slot::Hint];
    let mut section = "";
    for (index, spec) in CURATED_FIELDS.iter().enumerate() {
        if spec.section != section {
            section = spec.section;
            slots.push(Slot::Section(section));
        }
        slots.push(Slot::Field(index));
    }
    slots
}

/// The form row of field `index`.
fn row_of(index: usize) -> usize {
    slots()
        .iter()
        .position(|slot| matches!(slot, Slot::Field(position) if *position == index))
        .unwrap_or(0)
}

/// Draw one row: label, a selector or text field, and the key name.
fn render_row(frame: &mut Frame, area: Rect, row: &Row, focused: bool, ui: &Ui) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let label_width = LABEL_WIDTH.min(area.width);
    let [label_area, rest] =
        Layout::horizontal([Constraint::Length(label_width), Constraint::Min(0)]).areas(area);
    let mut label = if row.spec.help.is_empty() {
        row.spec.label.to_owned()
    } else {
        format!("{}  ·  {}", row.spec.label, row.spec.help)
    };
    if row.invalid {
        label = format!("! {label}");
    }
    let label_style = if row.invalid {
        Style::default()
            .fg(ui.palette.error)
            .add_modifier(Modifier::BOLD)
    } else if focused {
        Style::default()
            .fg(ui.palette.primary)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(ui.palette.foreground)
    };
    frame.render_widget(Paragraph::new(label).style(label_style), label_area);
    if rest.width == 0 {
        return;
    }

    let key_width = if rest.width > 3 * KEY_WIDTH {
        KEY_WIDTH
    } else {
        0
    };
    let [control_area, key_area] =
        Layout::horizontal([Constraint::Min(1), Constraint::Length(key_width)]).areas(rest);

    let control_style = if row.invalid {
        Style::default()
            .fg(ui.palette.error)
            .bg(ui.palette.boost)
            .add_modifier(Modifier::BOLD)
    } else if focused {
        Style::default()
            .fg(ui.palette.accent_foreground)
            .bg(chrome::accent(ui.palette.dark))
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
            .fg(ui.palette.foreground)
            .bg(ui.palette.boost)
    };
    if row.is_selector() {
        let current = row.current();
        let display = if current.is_empty() {
            "unset".to_owned()
        } else {
            current
        };
        frame.render_widget(
            Paragraph::new(format!(
                "{} {display} {}",
                ui.glyphs.chip().0,
                ui.glyphs.chip().1
            ))
            .style(control_style),
            control_area,
        );
    } else {
        frame.render_widget(
            Paragraph::new(row.field.value())
                .style(control_style)
                .scroll((
                    0,
                    row.field.display_offset(control_area.width as usize) as u16,
                )),
            control_area,
        );
    }
    if key_area.width > 0 {
        frame.render_widget(
            Paragraph::new(row.spec.key)
                .alignment(HorizontalAlignment::Right)
                .style(Style::default().fg(ui.palette.muted)),
            key_area,
        );
    }
}
