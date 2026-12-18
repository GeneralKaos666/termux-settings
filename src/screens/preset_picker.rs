//! Browse the theme library and activate a theme.

use std::collections::HashMap;
use std::path::PathBuf;

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, List, ListItem, ListState, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState,
};

use crate::chrome;
use crate::library::{ThemeLibraryData, ThemeRef};
use crate::model::colors::TerminalColors;
use crate::paths::Paths;
use crate::runtime::{JobResult, Task};
use crate::screens::ScreenAction;
use crate::ui::dialog::{Dialog, DialogResult};
use crate::ui::focus::{ListFocus, Move, list_move, list_window};
use crate::ui::input::Field;
use crate::ui::text;
use crate::ui::{Ui, pane, stacked};

/// Rows a page key jumps in the theme list.
const PAGE: usize = 10;

/// How many mock-session lines the preview shows.
const PREVIEW_LINES: usize = 5;

/// Rows the preview's content occupies: the theme name, the mock session, the
/// swatch grid, the palette strip and the path, with a blank row between them.
const PREVIEW_CONTENT_ROWS: u16 = 17;

/// Rows the list keeps before the preview starts shrinking: both borders, the
/// filter line and a few themes.
const MIN_LIST_PANE_ROWS: u16 = 8;

/// Rows the preview needs to show its name and a few mock-session lines; a
/// shorter preview is dropped so the list keeps the rows.
const MIN_PREVIEW_ROWS: u16 = 7;

/// A library change waiting for the user to confirm it in a dialog.
#[derive(Clone, Debug)]
enum Pending {
    DeleteTheme(PathBuf),
    RenameTheme(PathBuf),
}

/// The theme picker's state.
pub struct PresetPicker {
    /// Every theme found in the library.
    pub all: Vec<ThemeRef>,
    /// Indices into [`PresetPicker::all`] that match the filter, in list order.
    pub visible: Vec<usize>,
    /// The filter text.
    pub filter: Field,
    /// The highlighted row.
    pub list: ListState,
    /// Parsed colours per theme path.
    pub cache: HashMap<PathBuf, TerminalColors>,
    /// Canonical path per theme path, memoized for active detection.
    canon: HashMap<PathBuf, PathBuf>,
    /// The theme file `colors.properties` currently resolves to.
    pub active: Option<PathBuf>,
    /// The theme library root, for computing the active theme's label.
    colors_root: PathBuf,
    focus: ListFocus,
    /// The delete or rename the open dialog is confirming.
    pending: Option<Pending>,
    /// Whether the library worker is still loading or reloading.
    loading: bool,
    /// The theme path to keep highlighted when the next library scan lands.
    pending_select: Option<PathBuf>,
}

/// Scan the library, seeding the built-in themes when it is empty.
pub fn load_themes(paths: &Paths) -> Vec<ThemeRef> {
    crate::library::load_themes(paths)
}

impl PresetPicker {
    /// Build the picker with an empty library; themes load on open.
    pub fn new(paths: &Paths) -> Self {
        Self {
            all: Vec::new(),
            visible: Vec::new(),
            filter: Field::new(""),
            list: ListState::default(),
            cache: HashMap::new(),
            canon: HashMap::new(),
            active: None,
            colors_root: paths.colors_root(),
            focus: ListFocus::List,
            pending: None,
            loading: true,
            pending_select: None,
        }
    }

    /// The theme under the highlighted row.
    pub fn selected(&self) -> Option<&ThemeRef> {
        let row = self.list.selected()?;
        self.all.get(*self.visible.get(row)?)
    }

    /// The highlighted row, if the list has one.
    fn selected_row(&self) -> Option<usize> {
        self.list.selected().filter(|row| *row < self.visible.len())
    }

    /// Replace the library with a fresh worker snapshot, preserving the
    /// current filter and, when possible, the highlighted theme.
    fn apply_library(&mut self, data: ThemeLibraryData) {
        let previous = self
            .pending_select
            .take()
            .or_else(|| self.selected().map(|theme| theme.path.clone()));
        self.all = data.themes;
        self.cache = data.cache;
        self.canon = data.canon;
        self.active = data.active;
        let needle = self.filter.value().to_lowercase();
        self.visible = (0..self.all.len())
            .filter(|&index| {
                self.all
                    .get(index)
                    .is_some_and(|theme| theme.label().to_lowercase().contains(&needle))
            })
            .collect();
        let keep = previous.and_then(|path| {
            self.visible
                .iter()
                .position(|&index| self.all.get(index).is_some_and(|theme| theme.path == path))
        });
        self.list
            .select(keep.or_else(|| (!self.visible.is_empty()).then_some(0)));
    }

    /// The colours of the theme at `row`, read once and cached.
    ///
    /// Unreadable or malformed themes fall back to the default colours so the
    /// preview keeps working.
    pub fn colors_for(&self, row: usize) -> TerminalColors {
        let Some(theme) = self.visible.get(row).and_then(|&index| self.all.get(index)) else {
            return TerminalColors::default();
        };
        self.cache.get(&theme.path).cloned().unwrap_or_default()
    }

    /// The active theme's library-relative name, or `default`.
    fn active_label(&self) -> String {
        let Some(active) = &self.active else {
            return "default".to_owned();
        };
        active
            .strip_prefix(&self.colors_root)
            .map(|rel| rel.with_extension("").to_string_lossy().into_owned())
            .unwrap_or_else(|_| "default".to_owned())
    }

    /// Keep only the themes whose label contains `needle`, ignoring case.
    ///
    /// The selection follows the theme it was on when that theme survives the
    /// filter; otherwise it moves to the first row.
    pub fn apply_filter(&mut self, needle: &str) {
        let previous = self.selected().map(|theme| theme.path.clone());
        let needle = needle.to_lowercase();
        self.visible = (0..self.all.len())
            .filter(|&index| {
                self.all
                    .get(index)
                    .is_some_and(|theme| theme.label().to_lowercase().contains(&needle))
            })
            .collect();
        let keep = previous.and_then(|path| {
            self.visible
                .iter()
                .position(|&index| self.all.get(index).is_some_and(|theme| theme.path == path))
        });
        self.list
            .select(keep.or_else(|| (!self.visible.is_empty()).then_some(0)));
    }

    /// Start loading the library; the first theme is previewed when it lands.
    pub fn opened(&mut self, paths: &Paths) -> ScreenAction {
        self.loading = true;
        ScreenAction::Job(Task::LoadThemes {
            paths: paths.clone(),
            seed: true,
        })
    }

    /// Apply a worker result for this picker.
    pub fn on_job_result(&mut self, result: JobResult, _paths: &Paths) -> ScreenAction {
        match result {
            JobResult::ThemesLoaded(data) => {
                self.loading = false;
                self.apply_library(data);
                self.refresh()
            }
            JobResult::ThemeApplied {
                path,
                label,
                active,
            } => match active {
                Ok(active) => {
                    self.active = active;
                    ScreenAction::status_and_reload(&format!("Saved {label}."))
                }
                Err(_) => ScreenAction::status(&format!("theme not found: {}", path.display())),
            },
            JobResult::ThemeDeleted(result) => match result {
                Ok((name, library)) => {
                    self.apply_library(library);
                    self.refresh_with(format!("Deleted {name}."))
                }
                Err(error) => ScreenAction::status(&format!("Delete failed: {error}")),
            },
            JobResult::ThemeRenamed(result) => match result {
                Ok(outcome) => {
                    let renamed = outcome.renamed.clone();
                    let link_error = outcome.link_error.clone();
                    self.pending_select = Some(renamed.clone());
                    self.apply_library(outcome.library);
                    if let Some(error) = link_error {
                        ScreenAction::status(&format!(
                            "Renamed, but the active link failed: {error}"
                        ))
                    } else {
                        let stem = renamed
                            .file_stem()
                            .map(|stem| stem.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        self.refresh_with(format!("Renamed to {stem}."))
                    }
                }
                Err(error) => ScreenAction::status(&format!("Rename failed: {error}")),
            },
            _ => ScreenAction::None,
        }
    }

    /// The key bindings the help bar shows for this screen, by focus.
    pub fn help(&self) -> Vec<(&'static str, &'static str)> {
        match self.focus {
            ListFocus::List => vec![
                ("↑/↓", "move"),
                ("Enter", "apply"),
                ("r", "reload"),
                ("d", "delete"),
                ("R", "rename"),
                ("Tab", "filter"),
            ],
            ListFocus::Filter => vec![("type", "filter"), ("Enter", "done"), ("Esc", "clear")],
        }
    }

    /// Handle a key press, returning the action the app should apply.
    pub fn handle_key(&mut self, key: KeyEvent, paths: &Paths) -> ScreenAction {
        if self.focus == ListFocus::List && key.code == KeyCode::Char('q') {
            return ScreenAction::Quit;
        }
        match key.code {
            KeyCode::Esc => return ScreenAction::Pop,
            KeyCode::Tab | KeyCode::BackTab => {
                self.focus = if self.focus == ListFocus::List {
                    ListFocus::Filter
                } else {
                    ListFocus::List
                };
                return ScreenAction::None;
            }
            _ => {}
        }
        match self.focus {
            ListFocus::List => self.handle_list_key(key, paths),
            ListFocus::Filter => self.handle_filter_key(key),
        }
    }

    /// Handle a key press while the theme list has focus.
    fn handle_list_key(&mut self, key: KeyEvent, paths: &Paths) -> ScreenAction {
        match key.code {
            KeyCode::Enter => {
                if self.loading {
                    return ScreenAction::None;
                }
                return self.apply(paths);
            }
            KeyCode::Char('r') => {
                if self.loading {
                    return ScreenAction::None;
                }
                return self.reload(paths);
            }
            KeyCode::Char('d') => {
                if self.loading {
                    return ScreenAction::None;
                }
                return self.confirm_delete();
            }
            KeyCode::Char('R') => {
                if self.loading {
                    return ScreenAction::None;
                }
                return self.prompt_rename();
            }
            _ => {}
        }
        let movement = match key.code {
            KeyCode::Up | KeyCode::Char('k') => Some(Move::Up),
            KeyCode::Down | KeyCode::Char('j') => Some(Move::Down),
            KeyCode::Home => Some(Move::Home),
            KeyCode::End => Some(Move::End),
            KeyCode::PageUp => Some(Move::PageUp),
            KeyCode::PageDown => Some(Move::PageDown),
            _ => None,
        };
        if let Some(movement) = movement {
            list_move(&mut self.list, self.visible.len(), movement, PAGE);
            return self.refresh();
        }
        ScreenAction::None
    }

    /// Handle a key press while the filter has focus.
    fn handle_filter_key(&mut self, key: KeyEvent) -> ScreenAction {
        if key.code == KeyCode::Enter {
            self.focus = ListFocus::List;
            return ScreenAction::None;
        }
        if self.filter.handle_key(key) {
            let needle = self.filter.value().to_owned();
            self.apply_filter(&needle);
            return self.refresh();
        }
        ScreenAction::None
    }

    /// Refresh the whole UI from the highlighted theme, if any.
    fn refresh(&mut self) -> ScreenAction {
        match self.selected_row() {
            Some(row) => ScreenAction::applied(self.colors_for(row), ""),
            None => ScreenAction::None,
        }
    }

    /// Refresh the palette from the highlighted theme and show `message`.
    fn refresh_with(&mut self, message: String) -> ScreenAction {
        match self.refresh() {
            ScreenAction::Applied { colors, reload, .. } => ScreenAction::Applied {
                colors,
                message: Some(message),
                reload,
            },
            _ => ScreenAction::status(&message),
        }
    }

    /// Re-scan the library off the UI thread, keeping the filter and, when
    /// possible, the highlighted theme.
    pub fn reload(&mut self, paths: &Paths) -> ScreenAction {
        self.pending_select = self.selected().map(|theme| theme.path.clone());
        self.loading = true;
        ScreenAction::Job(Task::LoadThemes {
            paths: paths.clone(),
            seed: false,
        })
    }

    /// Link `colors.properties` to the highlighted theme on a worker.
    pub fn apply(&mut self, _paths: &Paths) -> ScreenAction {
        let Some(theme) = self.selected().cloned() else {
            return ScreenAction::None;
        };
        ScreenAction::Job(Task::ApplyTheme {
            colors_properties: _paths.colors_properties(),
            theme: theme.path.clone(),
            label: theme.label(),
        })
    }

    /// Whether `theme` is the one currently linked from `colors.properties`.
    fn is_active(&self, theme: &ThemeRef) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| self.canon.get(&theme.path) == Some(active))
    }

    /// Ask before deleting the highlighted theme.
    fn confirm_delete(&mut self) -> ScreenAction {
        let Some(theme) = self.selected().cloned() else {
            return ScreenAction::None;
        };
        if self.is_active(&theme) {
            return ScreenAction::status("Cannot delete the active theme.");
        }
        self.pending = Some(Pending::DeleteTheme(theme.path.clone()));
        ScreenAction::OpenDialog(Dialog::confirm(
            &format!("Delete {}? This cannot be undone.", theme.label()),
            "Delete",
            "Cancel",
        ))
    }

    /// Ask for the new name of the highlighted theme.
    fn prompt_rename(&mut self) -> ScreenAction {
        let Some(theme) = self.selected().cloned() else {
            return ScreenAction::None;
        };
        self.pending = Some(Pending::RenameTheme(theme.path.clone()));
        ScreenAction::OpenDialog(Dialog::prompt(
            "Rename theme (without .properties)",
            &theme.name,
        ))
    }

    /// Apply a confirmed delete or rename from the dialog.
    pub fn on_dialog(&mut self, result: DialogResult, paths: &Paths) -> ScreenAction {
        let Some(pending) = self.pending.take() else {
            return ScreenAction::None;
        };
        match (pending, result) {
            (Pending::DeleteTheme(path), DialogResult::Confirmed(true)) => {
                if self
                    .active
                    .as_ref()
                    .is_some_and(|active| self.canon.get(&path) == Some(active))
                {
                    return ScreenAction::status("Cannot delete the active theme.");
                }
                self.pending_select = None;
                let name = path
                    .file_stem()
                    .map(|stem| stem.to_string_lossy().into_owned())
                    .unwrap_or_default();
                ScreenAction::Job(Task::DeleteTheme {
                    paths: paths.clone(),
                    path,
                    name,
                })
            }
            (Pending::RenameTheme(path), DialogResult::Text(Some(name))) => {
                let was_active = self
                    .active
                    .as_ref()
                    .is_some_and(|active| self.canon.get(&path) == Some(active));
                ScreenAction::Job(Task::RenameTheme {
                    paths: paths.clone(),
                    path,
                    new_name: name,
                    retarget: was_active.then(|| paths.colors_properties()),
                })
            }
            _ => ScreenAction::None,
        }
    }

    /// Draw the filter, the theme list and the preview.
    pub fn render(&self, frame: &mut Frame, area: Rect, ui: &Ui) {
        frame.render_widget(
            Block::default().style(
                Style::default()
                    .bg(ui.palette.background)
                    .fg(ui.palette.foreground),
            ),
            area,
        );
        let (list_area, preview_area) = stacked(
            area,
            PREVIEW_CONTENT_ROWS + 2,
            MIN_LIST_PANE_ROWS,
            MIN_PREVIEW_ROWS,
        );
        self.render_list(frame, list_area, ui);
        self.render_preview(frame, preview_area, ui);
    }

    /// Draw the bordered filter-plus-list pane.
    fn render_list(&self, frame: &mut Frame, area: Rect, ui: &Ui) {
        let title = if self.loading && self.all.is_empty() {
            " themes · loading".to_owned()
        } else {
            format!(
                " themes ({}) · active: {}",
                self.visible.len(),
                self.active_label()
            )
        };
        let block = pane(ui, &title);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        let [filter_area, list_area] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(inner);

        let filter_style = if self.focus == ListFocus::Filter {
            Style::default()
                .bg(ui.palette.boost)
                .fg(ui.palette.foreground)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(ui.palette.muted)
        };
        let text = if self.filter.value().is_empty() {
            format!("{}filter themes", ui.glyphs.filter())
        } else {
            self.filter.value().to_owned()
        };
        let text = if self.focus == ListFocus::Filter {
            format!("{} {text}", ui.glyphs.marker())
        } else {
            text
        };
        frame.render_widget(Paragraph::new(text).style(filter_style), filter_area);

        let list_rows = list_area.height as usize;
        let (start, end) = list_window(&self.list, self.visible.len(), list_rows);
        let items: Vec<ListItem> = if self.visible.is_empty() {
            let message = if self.loading {
                "Loading themes…"
            } else {
                "No themes found."
            };
            vec![ListItem::new(
                Line::from(message).style(Style::default().fg(ui.palette.muted)),
            )]
        } else {
            self.visible[start..end]
                .iter()
                .filter_map(|&index| self.all.get(index))
                .map(|theme| {
                    let mut spans = vec![Span::raw(theme.label())];
                    if self.is_active(theme) {
                        spans.push(Span::styled(
                            format!("  {} active", ui.glyphs.dot()),
                            Style::default()
                                .fg(chrome::accent(ui.palette.dark))
                                .add_modifier(Modifier::BOLD),
                        ));
                    }
                    ListItem::new(Line::from(spans))
                })
                .collect()
        };
        let list = List::new(items)
            .highlight_symbol(ui.glyphs.marker())
            .highlight_style(
                Style::default()
                    .bg(chrome::accent(ui.palette.dark))
                    .fg(ui.palette.accent_foreground)
                    .add_modifier(Modifier::BOLD),
            )
            .style(Style::default().bg(ui.palette.surface));

        if self.visible.len() > list_rows {
            let mut scroll = ScrollbarState::new(self.visible.len())
                .position(self.list.selected().unwrap_or(0).min(self.visible.len()));
            frame.render_stateful_widget(
                Scrollbar::default().orientation(ScrollbarOrientation::VerticalRight),
                list_area,
                &mut scroll,
            );
        }

        let selected = self
            .list
            .selected()
            .map(|row| row.saturating_sub(start))
            .filter(|row| *row < end.saturating_sub(start));
        let mut list_state = ListState::default().with_selected(selected);
        frame.render_stateful_widget(list, list_area, &mut list_state);
    }

    /// Draw the preview pane for the highlighted theme.
    fn render_preview(&self, frame: &mut Frame, area: Rect, ui: &Ui) {
        let block = pane(ui, " preview");
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        let Some(row) = self.selected_row() else {
            let message = if self.loading {
                "Loading themes…"
            } else {
                "No themes found."
            };
            frame.render_widget(
                Paragraph::new(message).style(Style::default().fg(ui.palette.muted)),
                inner,
            );
            return;
        };
        let Some(theme) = self.selected().cloned() else {
            return;
        };
        let colors = self.colors_for(row);

        let mut name = vec![Span::styled(
            theme.label(),
            Style::default()
                .fg(ui.palette.primary)
                .add_modifier(Modifier::BOLD),
        )];
        if self.is_active(&theme) {
            name.push(Span::styled(
                format!("  {} active", ui.glyphs.dot()),
                Style::default()
                    .fg(chrome::accent(ui.palette.dark))
                    .add_modifier(Modifier::BOLD),
            ));
        }
        let mut lines = vec![Line::from(name), Line::from("")];
        lines.extend(
            text::mock_session(&colors, ui.glyphs)
                .into_iter()
                .take(PREVIEW_LINES),
        );
        lines.push(Line::from(""));
        lines.extend(text::swatch_grid(&colors));
        lines.push(Line::from(""));
        lines.push(text::palette_strip(&colors));
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!("{} · {}", theme.group, theme.path.display()),
            Style::default().fg(ui.palette.muted),
        )));
        frame.render_widget(Paragraph::new(lines), inner);
    }
}
