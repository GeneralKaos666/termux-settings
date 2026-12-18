//! Edit the individual colours of the active theme.

use std::path::PathBuf;

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};

use crate::app::Command;
use crate::model::colors::{ColorField, PALETTE_SIZE, Rgb, TerminalColors};
use crate::paths::Paths;
use crate::runtime::{JobResult, Task, TerminalLoadSource, TerminalSaveMode, TerminalSaveStep};
use crate::screens::ScreenAction;
use crate::ui::dialog::{Dialog, DialogResult};
use crate::ui::form;
use crate::ui::input::Field;
use crate::ui::text;
use crate::ui::{Ui, pane, stacked};

/// Number of editable fields: background, foreground, cursor and the palette.
pub const FIELD_COUNT: usize = 3 + PALETTE_SIZE;

/// Form rows the editor assumes are visible until the first render measures
/// the pane. Small on purpose: the focused row must scroll into view even
/// when nothing has been drawn yet.
const DEFAULT_VISIBLE_ROWS: usize = 12;

/// Row holding the `basics` section rule.
const BASICS_ROW: usize = 0;

/// Row holding the `ansi palette` section rule.
const ANSI_ROW: usize = BASICS_ROW + 1 + 3;

/// Total rows the form occupies: two rules plus one row per field.
const FORM_ROWS: usize = ANSI_ROW + 1 + PALETTE_SIZE;

/// How many mock-session lines the preview shows.
const PREVIEW_LINES: usize = 7;

/// Rows the preview's content occupies: its heading, the mock session, the
/// swatch grid and the palette strip, with a blank row between each block.
const PREVIEW_CONTENT_ROWS: u16 = 17;

/// Rows the form keeps before the preview starts shrinking: both borders, the
/// `basics` rule and its three fields.
const MIN_FORM_PANE_ROWS: u16 = 8;

/// Rows the preview needs to show its heading and a few mock-session lines; a
/// shorter preview is dropped so the form keeps the rows.
const MIN_PREVIEW_ROWS: u16 = 9;

/// The dialog currently open for a save flow.
#[derive(Clone, Debug)]
pub enum TerminalPending {
    /// The Save As name prompt.
    NameForSaveAs { colors: TerminalColors },
    /// The backup-before-saving confirmation.
    Backup,
    /// The overwrite-existing-theme confirmation.
    Overwrite,
}

/// State carried across the steps of one asynchronous save flow.
#[derive(Clone, Debug)]
struct SaveRequest {
    target: PathBuf,
    colors: TerminalColors,
    mode: TerminalSaveMode,
    backup: Option<bool>,
    overwrite: Option<bool>,
}

/// Turn a user-typed theme name into a safe file stem.
///
/// Every run of characters outside `[A-Za-z0-9._-]` becomes `-`, following
/// dashes are trimmed, and an empty result becomes `custom` — the Python
/// authority's rule.
pub fn sanitize_name(name: &str) -> String {
    let mut cleaned = String::new();
    let mut in_run = false;
    for character in name.trim().chars() {
        if character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-') {
            cleaned.push(character);
            in_run = false;
        } else if !in_run {
            cleaned.push('-');
            in_run = true;
        }
    }
    let cleaned = cleaned.trim_end_matches('-');
    if cleaned.is_empty() {
        "custom".to_owned()
    } else {
        cleaned.to_owned()
    }
}

/// Split `area` into the form on top and the preview below.
fn stacked_areas(area: Rect) -> (Rect, Rect) {
    stacked(
        area,
        PREVIEW_CONTENT_ROWS + 2,
        MIN_FORM_PANE_ROWS,
        MIN_PREVIEW_ROWS,
    )
}

/// The terminal colour editor's state.
pub struct TerminalEditor {
    /// One hex field per [`ColorField`], in editor order.
    pub fields: [Field; FIELD_COUNT],
    /// Whether each field currently holds a parseable colour.
    pub valid: [bool; FIELD_COUNT],
    /// Index into [`TerminalEditor::fields`] with the keyboard.
    pub focus: usize,
    /// First form row drawn, so the focused field stays visible.
    pub scroll: usize,
    /// The theme file saves write to, when a theme is active.
    pub target: Option<PathBuf>,
    /// The colours the fields were loaded from.
    pub base: TerminalColors,
    /// The step a dialog answer resumes.
    pending: Option<TerminalPending>,
    /// The request being advanced through the asynchronous save flow.
    save_request: Option<SaveRequest>,
    visible_rows: usize,
    load_pending: bool,
    save_pending: bool,
    load_revert: bool,
    load_error: Option<String>,
}

impl TerminalEditor {
    /// Build an empty editor; the active theme loads on open.
    pub fn new(_paths: &Paths) -> Self {
        let base = TerminalColors::default();
        let fields =
            std::array::from_fn(|index| Field::new(&base.field(ColorField::ALL[index]).to_hex()));
        Self {
            valid: [true; FIELD_COUNT],
            fields,
            focus: 0,
            scroll: 0,
            target: None,
            base,
            pending: None,
            save_request: None,
            visible_rows: DEFAULT_VISIBLE_ROWS,
            load_pending: true,
            save_pending: false,
            load_revert: false,
            load_error: None,
        }
    }

    /// Ask a worker to read the active theme, then preview what it loaded.
    pub fn opened(&mut self, paths: &Paths) -> ScreenAction {
        self.load_pending = true;
        self.load_revert = false;
        self.load_error = None;
        ScreenAction::Job(Task::LoadTerminalEditor {
            paths: paths.clone(),
            source: TerminalLoadSource::Initial,
        })
    }

    /// Whether quitting must wait for the save worker to finish.
    pub fn defers_quit(&self) -> bool {
        self.save_pending
    }

    /// Apply one worker result to this editor.
    pub fn on_job_result(&mut self, result: JobResult, _paths: &Paths) -> ScreenAction {
        match result {
            JobResult::TerminalLoaded(data) => {
                self.load_pending = false;
                let revert = std::mem::take(&mut self.load_revert);
                if let Some(error) = data.error {
                    self.load_error = Some(error.clone());
                    if revert {
                        return ScreenAction::status(&format!("Revert failed: {error}"));
                    }
                    self.target = data.target;
                    self.base = data.base;
                    self.load_fields();
                    self.revalidate();
                    return ScreenAction::status(&format!("Could not read theme: {error}"));
                }
                self.load_error = None;
                self.target = data.target;
                self.base = data.base;
                self.load_fields();
                self.revalidate();
                if revert {
                    ScreenAction::status("Reverted to the saved values.")
                } else {
                    ScreenAction::applied(self.current_colors(), "")
                }
            }
            JobResult::TerminalSaved(Ok(step)) => match step {
                TerminalSaveStep::NeedsOverwrite { target, colors } => {
                    self.save_pending = false;
                    let file = target
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned();
                    let request = self.save_request.get_or_insert(SaveRequest {
                        target: target.clone(),
                        colors: colors.clone(),
                        mode: TerminalSaveMode::New,
                        backup: None,
                        overwrite: None,
                    });
                    request.target = target;
                    request.colors = colors;
                    request.mode = TerminalSaveMode::New;
                    request.overwrite = None;
                    self.pending = Some(TerminalPending::Overwrite);
                    ScreenAction::OpenDialog(Dialog::confirm(
                        &format!("{file} already exists. Overwrite?"),
                        "Overwrite",
                        "Cancel",
                    ))
                }
                TerminalSaveStep::NeedsBackup { target, colors } => {
                    self.save_pending = false;
                    let request = self.save_request.get_or_insert(SaveRequest {
                        target: target.clone(),
                        colors: colors.clone(),
                        mode: TerminalSaveMode::Existing,
                        backup: None,
                        overwrite: None,
                    });
                    request.target = target;
                    request.colors = colors;
                    request.backup = None;
                    self.pending = Some(TerminalPending::Backup);
                    backup_question()
                }
                TerminalSaveStep::Saved {
                    target,
                    colors,
                    name,
                } => {
                    self.save_pending = false;
                    self.save_request = None;
                    self.pending = None;
                    self.target = Some(target);
                    self.base = colors;
                    ScreenAction::status_and_reload(&format!("Saved {name}."))
                }
            },
            JobResult::TerminalSaved(Err(error)) => {
                self.save_pending = false;
                self.save_request = None;
                self.pending = None;
                if error.starts_with("could not back up") {
                    ScreenAction::OpenDialog(Dialog::message(&error, "Backup failed"))
                } else {
                    ScreenAction::status(&error)
                }
            }
            _ => ScreenAction::None,
        }
    }

    /// The key bindings the help bar shows for this screen.
    pub fn help(&self) -> Vec<(&'static str, &'static str)> {
        vec![
            ("↑/↓", "field"),
            ("Tab", "next"),
            ("ctrl+s", "save"),
            ("ctrl+shift+s", "save as"),
            ("ctrl+r", "revert"),
            ("Esc", "back"),
        ]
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
                self.focus = (self.focus + 1).min(FIELD_COUNT - 1);
                self.revalidate();
                return ScreenAction::None;
            }
            KeyCode::BackTab | KeyCode::Up => {
                self.focus = self.focus.saturating_sub(1);
                self.revalidate();
                return ScreenAction::None;
            }
            _ => {}
        }
        if self.fields[self.focus].handle_key(key) {
            self.revalidate();
            return ScreenAction::applied(self.current_colors(), "");
        }
        ScreenAction::None
    }

    /// Recompute [`TerminalEditor::valid`] and scroll the focused row into view.
    pub fn revalidate(&mut self) {
        for (field, valid) in self.fields.iter().zip(self.valid.iter_mut()) {
            *valid = Rgb::parse(field.value()).is_some();
        }
        self.scroll_to_focus();
    }

    /// The colours the fields describe, ignoring invalid values.
    pub fn current_colors(&self) -> TerminalColors {
        let mut colors = self.base.clone();
        for (index, field) in self.fields.iter().enumerate() {
            if let Some(color) = Rgb::parse(field.value()) {
                colors.set_field(ColorField::ALL[index], color);
            }
        }
        colors
    }

    /// The colours to save, or the keys that hold invalid values.
    pub fn collect(&self) -> Result<TerminalColors, Vec<String>> {
        let invalid: Vec<String> = self
            .fields
            .iter()
            .enumerate()
            .filter(|(_, field)| Rgb::parse(field.value()).is_none())
            .map(|(index, _)| ColorField::ALL[index].key())
            .collect();
        if invalid.is_empty() {
            Ok(self.current_colors())
        } else {
            Err(invalid)
        }
    }

    /// Run the save or revert flow `command` asks for.
    pub fn command(&mut self, command: Command, paths: &Paths) -> ScreenAction {
        if self.load_pending {
            return ScreenAction::status("Loading terminal colors…");
        }
        if self.load_error.is_some() && matches!(command, Command::Save | Command::SaveAs) {
            return ScreenAction::status("Not saved: theme unreadable");
        }
        match command {
            Command::Save => {
                if self.save_pending {
                    return ScreenAction::status("Save in progress");
                }
                self.start_save(paths)
            }
            Command::SaveAs => {
                if self.save_pending {
                    return ScreenAction::status("Save in progress");
                }
                self.start_save_as()
            }
            Command::Revert => {
                if self.save_pending {
                    return ScreenAction::status("Save in progress");
                }
                self.start_revert(paths)
            }
        }
    }

    /// Save to the active theme, asking for a name or a backup when needed.
    pub fn start_save(&mut self, paths: &Paths) -> ScreenAction {
        let colors = match self.collect() {
            Ok(colors) => colors,
            Err(keys) => return invalid_keys(&keys),
        };
        let Some(target) = self.target.clone() else {
            return self.start_save_as_with(colors);
        };
        self.save_request = Some(SaveRequest {
            target,
            colors,
            mode: TerminalSaveMode::Existing,
            backup: None,
            overwrite: None,
        });
        self.spawn_save(paths)
    }

    /// Ask for a name and save the collected colours under it.
    pub fn start_save_as(&mut self) -> ScreenAction {
        match self.collect() {
            Ok(colors) => self.start_save_as_with(colors),
            Err(keys) => invalid_keys(&keys),
        }
    }

    /// Reload the fields from the active file, or from the defaults.
    pub fn start_revert(&mut self, paths: &Paths) -> ScreenAction {
        self.load_pending = true;
        self.load_revert = true;
        self.load_error = None;
        ScreenAction::Job(Task::LoadTerminalEditor {
            paths: paths.clone(),
            source: TerminalLoadSource::Explicit(self.target.clone()),
        })
    }

    /// Advance the save flow once a dialog has answered.
    pub fn on_dialog(&mut self, result: DialogResult, paths: &Paths) -> ScreenAction {
        let Some(pending) = self.pending.take() else {
            return ScreenAction::None;
        };
        match (pending, result) {
            (TerminalPending::NameForSaveAs { colors }, DialogResult::Text(Some(name))) => {
                let file = format!("{}.properties", sanitize_name(&name));
                let target = paths.colors_root().join("custom").join(file);
                self.save_request = Some(SaveRequest {
                    target,
                    colors,
                    mode: TerminalSaveMode::New,
                    backup: None,
                    overwrite: None,
                });
                self.spawn_save(paths)
            }
            (TerminalPending::NameForSaveAs { .. }, _) => {
                self.save_request = None;
                ScreenAction::status("Save As cancelled.")
            }
            (TerminalPending::Backup, DialogResult::Confirmed(confirmed)) => {
                if let Some(request) = self.save_request.as_mut() {
                    request.backup = Some(confirmed);
                }
                self.spawn_save(paths)
            }
            (TerminalPending::Backup, _) => {
                self.save_request = None;
                ScreenAction::status("Save cancelled.")
            }
            (TerminalPending::Overwrite, DialogResult::Confirmed(true)) => {
                if let Some(request) = self.save_request.as_mut() {
                    request.overwrite = Some(true);
                }
                self.spawn_save(paths)
            }
            (TerminalPending::Overwrite, _) => {
                self.save_request = None;
                ScreenAction::status("Save As cancelled.")
            }
        }
    }

    /// Ask for a name, then save `colors` under it.
    fn start_save_as_with(&mut self, colors: TerminalColors) -> ScreenAction {
        self.pending = Some(TerminalPending::NameForSaveAs { colors });
        ScreenAction::OpenDialog(
            Dialog::prompt("Name for the new theme:", "custom").with_placeholder("my-theme"),
        )
    }

    fn spawn_save(&mut self, paths: &Paths) -> ScreenAction {
        let Some(request) = self.save_request.clone() else {
            return ScreenAction::status("Save cancelled.");
        };
        self.save_pending = true;
        ScreenAction::Job(Task::SaveTerminalTheme {
            paths: paths.clone(),
            target: request.target,
            colors: request.colors,
            mode: request.mode,
            backup: request.backup,
            overwrite: request.overwrite,
        })
    }

    fn load_fields(&mut self) {
        for (index, field) in self.fields.iter_mut().enumerate() {
            field.set_value(&self.base.field(ColorField::ALL[index]).to_hex());
        }
    }

    /// The form row holding field `index`.
    fn row_of(index: usize) -> usize {
        if index < 3 {
            BASICS_ROW + 1 + index
        } else {
            ANSI_ROW + 1 + (index - 3)
        }
    }

    /// The field index drawn at form row `row`, when the row is a field.
    fn index_at(row: usize) -> usize {
        if row < ANSI_ROW {
            row - BASICS_ROW - 1
        } else {
            row - ANSI_ROW - 1 + 3
        }
    }

    /// Move [`TerminalEditor::scroll`] the least amount that keeps the focused
    /// field inside the visible rows.
    fn scroll_to_focus(&mut self) {
        self.scroll = self.scroll_for(self.visible_rows);
    }

    /// The first form row needed to keep the focused field in `visible_rows`,
    /// derived from the current frame so drawing stays read-only.
    fn scroll_for(&self, visible_rows: usize) -> usize {
        if visible_rows == 0 {
            return self.scroll;
        }
        let row = Self::row_of(self.focus);
        if row < self.scroll {
            row
        } else if row >= self.scroll + visible_rows {
            row + 1 - visible_rows
        } else {
            self.scroll
        }
    }

    /// Draw the form above the preview.
    pub fn render(&self, frame: &mut Frame, area: Rect, ui: &Ui) {
        frame.render_widget(
            Block::default().style(
                Style::default()
                    .bg(ui.palette.background)
                    .fg(ui.palette.foreground),
            ),
            area,
        );
        let (form_area, preview_area) = stacked_areas(area);
        self.render_form(frame, form_area, ui);
        self.render_preview(frame, preview_area, ui);
    }

    /// Re-derive the visible row count after a resize.
    pub fn on_resize(&mut self, area: Rect) {
        let (form_area, _) = stacked_areas(area);
        self.visible_rows = form_area.height.saturating_sub(2) as usize;
        self.scroll_to_focus();
    }

    /// Draw the scrolling form of labelled fields.
    fn render_form(&self, frame: &mut Frame, area: Rect, ui: &Ui) {
        let title = if self.load_pending {
            " terminal colors · loading"
        } else if self.load_error.is_some() {
            " terminal colors (error)"
        } else {
            " terminal colors"
        };
        let block = pane(ui, title);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        // Never draw past the pane: `visible_rows` is only updated by
        // `on_resize`, so it can still hold the pre-measure default.
        let visible = self.visible_rows.min(inner.height as usize);
        let scroll = self.scroll_for(visible);
        let end = (scroll + visible).min(FORM_ROWS);
        for row in scroll..end {
            let row_area = Rect {
                x: inner.x,
                y: inner.y + (row - scroll) as u16,
                width: inner.width,
                height: 1,
            };
            if row == BASICS_ROW {
                form::section_rule(frame, row_area, "basics", ui);
            } else if row == ANSI_ROW {
                form::section_rule(frame, row_area, "ansi palette", ui);
            } else {
                let index = Self::index_at(row);
                let label = ColorField::ALL[index].label();
                form::field_row(
                    frame,
                    row_area,
                    &label,
                    &self.fields[index],
                    self.focus == index,
                    ui,
                );
            }
        }
    }

    /// Draw the live preview of the colours the fields currently describe.
    fn render_preview(&self, frame: &mut Frame, area: Rect, ui: &Ui) {
        let block = pane(ui, " preview");
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        let colors = self.current_colors();
        let mut lines = vec![
            Line::from(Span::styled(
                "live preview",
                Style::default()
                    .fg(ui.palette.primary)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from(""),
        ];
        lines.extend(
            text::mock_session(&colors, ui.glyphs)
                .into_iter()
                .take(PREVIEW_LINES),
        );
        lines.push(Line::from(""));
        lines.extend(text::swatch_grid(&colors));
        lines.push(Line::from(""));
        lines.push(text::palette_strip(&colors));
        frame.render_widget(Paragraph::new(lines), inner);
    }
}

/// The message dialog naming every field that fails validation.
fn invalid_keys(keys: &[String]) -> ScreenAction {
    ScreenAction::OpenDialog(Dialog::message(
        &format!("Invalid hex colour for: {}", keys.join(", ")),
        "Invalid colour",
    ))
}

/// The backup confirmation shared by both save flows.
fn backup_question() -> ScreenAction {
    ScreenAction::OpenDialog(Dialog::confirm(
        "Back up the current config before saving?",
        "Back up",
        "Skip",
    ))
}
