use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, List, ListItem, ListState, Paragraph},
};

use crate::app::Command;
use crate::chrome;
use crate::fonts::{apply, scan};
use crate::model::font_slot::FontSlot;
use crate::paths::Paths;
use crate::runtime::{JobResult, Task};
use crate::screens::{ScreenAction, ScreenKind};
use crate::ui::dialog::{Dialog, DialogResult};
use crate::ui::focus::{ListFocus, list_window};
use crate::ui::input::Field;
use crate::ui::{Ui, pane};

/// Rows the prompt preview pane occupies: its border and one captured line.
const PREVIEW_ROWS: u16 = 3;

/// Rows the slot line occupies.
const SLOT_ROWS: u16 = 2;

/// Rows the font list keeps before the preview, then the slot line, are
/// dropped so the list keeps showing fonts on a short screen.
const MIN_LIST_ROWS: u16 = 10;

#[derive(Clone, Debug)]
pub struct FontsTab {
    entries: Vec<scan::FontEntry>,
    visible: Vec<usize>,
    state: ListState,
    filter: Field,
    focus: ListFocus,
    slot: usize,
    session: Option<Arc<Mutex<apply::SessionState>>>,
    session_error: Option<String>,
    prompt: Vec<String>,
    /// Source waiting for the clash confirmation dialog.
    import: Option<PathBuf>,
    /// Source waiting for the import-target check worker.
    pending_import_src: Option<PathBuf>,
    load_error: Option<String>,
    loading: bool,
    preview_pending: Option<String>,
    restore_pending: bool,
    restore_pop: bool,
    /// Whether an import worker is currently copying bytes.
    import_pending: bool,
    /// Status to show when the next library scan completes.
    post_scan_status: Option<String>,
}

impl FontsTab {
    pub fn new(_paths: &Paths) -> Self {
        Self {
            entries: Vec::new(),
            visible: Vec::new(),
            state: ListState::default(),
            filter: Field::new(""),
            focus: ListFocus::List,
            slot: 0,
            session: None,
            session_error: None,
            prompt: vec!["$ ".to_owned()],
            import: None,
            pending_import_src: None,
            load_error: None,
            loading: true,
            preview_pending: None,
            restore_pending: false,
            restore_pop: false,
            import_pending: false,
            post_scan_status: None,
        }
    }

    fn matches(entry: &scan::FontEntry, needle: &str) -> bool {
        entry.name.to_lowercase().contains(needle)
            || entry.family.to_lowercase().contains(needle)
            || entry.style.to_lowercase().contains(needle)
    }

    fn apply_entries(&mut self, entries: Vec<scan::FontEntry>) {
        let previous = self.selected_entry().map(|entry| entry.name.clone());
        self.entries = entries;
        let needle = self.filter.value().to_lowercase();
        self.visible = (0..self.entries.len())
            .filter(|&index| Self::matches(&self.entries[index], &needle))
            .collect();
        let keep = previous.and_then(|name| {
            self.visible
                .iter()
                .position(|&index| self.entries[index].name == name)
        });
        self.state = if self.visible.is_empty() {
            ListState::default()
        } else {
            ListState::default().with_selected(Some(keep.unwrap_or(0)))
        };
    }

    fn apply_filter(&mut self, needle: &str) {
        let needle = needle.to_lowercase();
        let previous = self.selected_entry().map(|entry| entry.name.clone());
        self.visible = (0..self.entries.len())
            .filter(|&index| Self::matches(&self.entries[index], &needle))
            .collect();
        let keep = previous.and_then(|name| {
            self.visible
                .iter()
                .position(|&index| self.entries[index].name == name)
        });
        self.state = if self.visible.is_empty() {
            ListState::default()
        } else {
            ListState::default().with_selected(Some(keep.unwrap_or(0)))
        };
    }

    /// Start loading the library, prompt sample and original slot snapshot.
    pub fn opened(&mut self, paths: &Paths) -> ScreenAction {
        self.loading = true;
        self.load_error = None;
        ScreenAction::Tasks(vec![
            Task::ScanFonts {
                paths: paths.clone(),
            },
            Task::CapturePrompt,
            Task::InitFontsSession {
                paths: paths.clone(),
            },
        ])
    }

    /// Re-read the font library when the tab is revealed again.
    pub fn reload(&mut self, paths: &Paths) -> ScreenAction {
        self.loading = true;
        ScreenAction::Job(Task::ScanFonts {
            paths: paths.clone(),
        })
    }

    fn busy(&self) -> bool {
        self.preview_pending.is_some()
            || self.restore_pending
            || self.pending_import_src.is_some()
            || self.import_pending
    }

    /// Whether quitting must wait for an in-flight font write to finish.
    pub fn defers_quit(&self) -> bool {
        self.busy()
    }

    /// The restore task needed before quitting, if a preview is still dirty.
    pub fn quit_task(&mut self, paths: &Paths) -> Option<Task> {
        let session = self.session.clone()?;
        let dirty = {
            let state = session.lock().ok()?;
            apply::is_dirty(&state)
        };
        if dirty {
            Some(Task::RestoreFont {
                paths: paths.clone(),
                session,
            })
        } else {
            None
        }
    }

    /// Apply one worker result to this screen.
    pub fn on_job_result(&mut self, result: JobResult, paths: &Paths) -> ScreenAction {
        match result {
            JobResult::PromptCaptured(lines) => {
                self.prompt = lines;
                ScreenAction::None
            }
            JobResult::FontsScanned(Ok(entries)) => {
                self.loading = false;
                self.load_error = None;
                self.apply_entries(entries);
                match self.post_scan_status.take() {
                    Some(message) => ScreenAction::status(&message),
                    None => ScreenAction::None,
                }
            }
            JobResult::FontsScanned(Err(error)) => {
                self.loading = false;
                self.entries.clear();
                self.visible.clear();
                self.state = ListState::default();
                self.load_error = Some(error.to_string());
                self.post_scan_status = None;
                ScreenAction::status(&format!("Font library unreadable: {error}"))
            }
            JobResult::FontsSessionCreated(Ok(session)) => {
                self.session = Some(Arc::new(Mutex::new(session)));
                self.session_error = None;
                ScreenAction::None
            }
            JobResult::FontsSessionCreated(Err(error)) => {
                self.session_error = Some(error);
                ScreenAction::None
            }
            JobResult::FontPreviewed { name, result } => {
                self.preview_pending = None;
                match result {
                    Ok(()) => ScreenAction::status_and_reload(&format!("Previewing {name}")),
                    Err(error) => ScreenAction::status(&format!("Preview failed: {error}")),
                }
            }
            JobResult::FontRestored(result) => {
                self.restore_pending = false;
                match result {
                    Ok(_) if self.restore_pop => {
                        self.restore_pop = false;
                        ScreenAction::Pop
                    }
                    Ok(_) => ScreenAction::None,
                    Err(error) => {
                        self.restore_pop = false;
                        ScreenAction::status(&format!("Font restore failed: {error}"))
                    }
                }
            }
            JobResult::ImportTargetChecked { exists } => {
                let Some(src) = self.pending_import_src.take() else {
                    return ScreenAction::None;
                };
                if exists {
                    self.import = Some(src);
                    let dest = paths.fonts_dir().join(
                        self.import
                            .as_ref()
                            .and_then(|path| path.file_name())
                            .unwrap_or_default(),
                    );
                    ScreenAction::OpenDialog(Dialog::confirm(
                        &format!(
                            "Font already in library: {}. Keep both?",
                            dest.file_name().unwrap_or_default().to_string_lossy()
                        ),
                        "Keep both",
                        "Replace",
                    ))
                } else {
                    self.import_pending = true;
                    ScreenAction::Job(Task::ImportFont {
                        paths: paths.clone(),
                        src,
                        mode: "keep-both".to_owned(),
                    })
                }
            }
            JobResult::FontImported(Ok(dest)) => {
                self.import_pending = false;
                self.post_scan_status = Some(format!(
                    "Imported {}",
                    dest.file_name().unwrap_or_default().to_string_lossy()
                ));
                ScreenAction::Job(Task::ScanFonts {
                    paths: paths.clone(),
                })
            }
            JobResult::FontImported(Err(error)) => {
                self.import_pending = false;
                ScreenAction::status(&format!("Import failed: {error}"))
            }
            _ => ScreenAction::None,
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent, paths: &Paths) -> ScreenAction {
        if self.focus == ListFocus::Filter {
            match key.code {
                KeyCode::Esc => {
                    self.focus = ListFocus::List;
                    self.filter.set_value("");
                    self.apply_filter("");
                    return ScreenAction::None;
                }
                KeyCode::Enter => {
                    self.focus = ListFocus::List;
                    return ScreenAction::None;
                }
                _ => {
                    if self.filter.handle_key(key) {
                        let needle = self.filter.value().to_owned();
                        self.apply_filter(&needle);
                    }
                    return ScreenAction::None;
                }
            }
        }
        match key.code {
            KeyCode::Char('q') => ScreenAction::Quit,
            KeyCode::Down | KeyCode::Char('j') => {
                if let Some(i) = self.state.selected()
                    && i + 1 < self.visible.len()
                {
                    self.state.select(Some(i + 1));
                }
                ScreenAction::None
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if let Some(i) = self.state.selected() {
                    self.state.select(Some(i.saturating_sub(1)));
                }
                ScreenAction::None
            }
            KeyCode::Char('s') => {
                self.slot = (self.slot + 1) % FontSlot::ALL.len();
                ScreenAction::status(&format!("Slot: {}", FontSlot::ALL[self.slot].as_str()))
            }
            KeyCode::Char('p') | KeyCode::Char(' ') => {
                if self.busy() {
                    return ScreenAction::status("Font operation in progress");
                }
                let Some(session) = self.session.clone() else {
                    let message = if let Some(error) = &self.session_error {
                        format!("Font library unavailable: {error}")
                    } else {
                        "Font library still loading".to_owned()
                    };
                    return ScreenAction::status(&message);
                };
                let Some((path, name)) = self
                    .selected_entry()
                    .map(|entry| (entry.path.clone(), entry.name.clone()))
                else {
                    return ScreenAction::None;
                };
                let slot = FontSlot::ALL[self.slot];
                self.preview_pending = Some(name.clone());
                ScreenAction::Job(Task::PreviewFont {
                    paths: paths.clone(),
                    src: path,
                    slot,
                    name,
                    session,
                })
            }
            KeyCode::Enter => {
                if self.busy() {
                    return ScreenAction::status("Font operation in progress");
                }
                let Some(session) = self.session.clone() else {
                    return ScreenAction::None;
                };
                match session.lock() {
                    Ok(mut state) => {
                        if apply::commit_preview(paths, &mut state) {
                            ScreenAction::status("Font applied")
                        } else {
                            ScreenAction::None
                        }
                    }
                    Err(_) => ScreenAction::status("Font restore session unavailable"),
                }
            }
            KeyCode::Esc => {
                if self.restore_pending {
                    return ScreenAction::None;
                }
                if self.preview_pending.is_some() {
                    return ScreenAction::status("Preview in progress");
                }
                if self.pending_import_src.is_some() || self.import_pending {
                    return ScreenAction::status("Import in progress");
                }
                let Some(session) = self.session.clone() else {
                    return ScreenAction::Pop;
                };
                let dirty = {
                    let state = match session.lock() {
                        Ok(state) => state,
                        Err(_) => {
                            return ScreenAction::status("Font restore session unavailable");
                        }
                    };
                    apply::is_dirty(&state)
                };
                if dirty {
                    self.restore_pending = true;
                    self.restore_pop = true;
                    ScreenAction::Job(Task::RestoreFont {
                        paths: paths.clone(),
                        session,
                    })
                } else {
                    ScreenAction::Pop
                }
            }
            KeyCode::Char('i') => {
                if self.busy() {
                    return ScreenAction::status("Font operation in progress");
                }
                ScreenAction::OpenDialog(
                    Dialog::prompt("Font path to import:", "").with_placeholder("~/font.ttf"),
                )
            }
            KeyCode::Char('d') => {
                if self.busy() {
                    return ScreenAction::status("Font operation in progress");
                }
                ScreenAction::Push(ScreenKind::FontCatalog)
            }
            KeyCode::Char('/') => {
                self.focus = ListFocus::Filter;
                ScreenAction::None
            }
            _ => ScreenAction::None,
        }
    }

    fn selected_entry(&self) -> Option<&scan::FontEntry> {
        let row = self.state.selected()?;
        let index = *self.visible.get(row)?;
        self.entries.get(index)
    }

    pub fn command(&mut self, _command: Command, _paths: &Paths) -> ScreenAction {
        ScreenAction::None
    }

    pub fn on_dialog(&mut self, result: DialogResult, paths: &Paths) -> ScreenAction {
        if let Some(src) = self.import.take() {
            if let DialogResult::Confirmed(keep_both) = result {
                let mode = if keep_both { "keep-both" } else { "replace" };
                self.import_pending = true;
                return ScreenAction::Job(Task::ImportFont {
                    paths: paths.clone(),
                    src,
                    mode: mode.to_owned(),
                });
            }
            return ScreenAction::None;
        }
        if let DialogResult::Text(Some(path)) = result {
            let src = PathBuf::from(path);
            let dest = paths.fonts_dir().join(src.file_name().unwrap_or_default());
            self.pending_import_src = Some(src);
            return ScreenAction::Job(Task::CheckImportTarget { dest });
        }
        ScreenAction::None
    }

    /// The key bindings the help bar shows for this screen.
    pub fn help(&self) -> Vec<(&'static str, &'static str)> {
        if self.focus == ListFocus::Filter {
            vec![("type", "filter"), ("Enter", "done"), ("Esc", "clear")]
        } else {
            vec![
                ("↑/↓", "move"),
                ("p", "preview"),
                ("Enter", "apply"),
                ("s", "slot"),
                ("i", "import"),
                ("d", "download"),
                ("/", "filter"),
                ("Esc", "back"),
            ]
        }
    }

    pub fn render(&self, frame: &mut Frame, area: Rect, ui: &Ui) {
        frame.render_widget(
            Block::default().style(
                Style::default()
                    .bg(ui.palette.background)
                    .fg(ui.palette.foreground),
            ),
            area,
        );
        let preview_rows = if area.height >= MIN_LIST_ROWS + SLOT_ROWS + PREVIEW_ROWS {
            PREVIEW_ROWS
        } else {
            0
        };
        let slot_rows = if area.height >= MIN_LIST_ROWS + SLOT_ROWS {
            SLOT_ROWS
        } else {
            0
        };
        let [preview_area, slot_area, list_area] = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(preview_rows),
                Constraint::Length(slot_rows),
                Constraint::Min(0),
            ])
            .areas(area);
        // preview area
        let preview: Vec<Line> = self.prompt.iter().map(|l| Line::from(l.as_str())).collect();
        frame.render_widget(
            Paragraph::new(preview).block(pane(ui, " Preview")),
            preview_area,
        );
        // slot info
        let (open, close) = ui.glyphs.chip();
        let slot = FontSlot::ALL[self.slot].as_str();
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("slot  ", Style::default().fg(ui.palette.muted)),
                Span::styled(
                    format!("{open} {slot} {close}"),
                    Style::default()
                        .fg(chrome::accent(ui.palette.dark))
                        .add_modifier(Modifier::BOLD),
                ),
            ])),
            slot_area,
        );
        // font list
        let title = if slot_rows == 0 {
            format!(" Fonts ({}) · slot {slot}", self.visible.len())
        } else {
            format!(" Fonts ({})", self.visible.len())
        };
        let block = pane(ui, &title);
        let inner = block.inner(list_area);
        frame.render_widget(block, list_area);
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
        let filter_text = if self.filter.value().is_empty() {
            format!("{}filter fonts", ui.glyphs.filter())
        } else {
            self.filter.value().to_owned()
        };
        let filter_text = if self.focus == ListFocus::Filter {
            format!("{} {filter_text}", ui.glyphs.marker())
        } else {
            filter_text
        };
        frame.render_widget(Paragraph::new(filter_text).style(filter_style), filter_area);

        let list_rows = list_area.height as usize;
        let (start, end) = list_window(&self.state, self.visible.len(), list_rows);
        let items: Vec<ListItem> = if self.visible.is_empty() {
            let (message, style) = if let Some(error) = &self.load_error {
                (
                    format!("Font library unreadable: {error}"),
                    Style::default().fg(ui.palette.error),
                )
            } else if self.loading {
                (
                    "Loading fonts…".to_owned(),
                    Style::default().fg(ui.palette.muted),
                )
            } else {
                (
                    "No fonts.".to_owned(),
                    Style::default().fg(ui.palette.muted),
                )
            };
            vec![ListItem::new(Line::from(message).style(style))]
        } else {
            self.visible[start..end]
                .iter()
                .filter_map(|&index| self.entries.get(index))
                .map(|e| ListItem::new(format!("{} - {} {}", e.name, e.family, e.style)))
                .collect()
        };
        let list = List::new(items)
            .highlight_symbol(ui.glyphs.marker())
            .highlight_style(
                Style::default()
                    .bg(chrome::accent(ui.palette.dark))
                    .fg(ui.palette.accent_foreground)
                    .add_modifier(Modifier::BOLD),
            );
        let selected = self
            .state
            .selected()
            .map(|row| row.saturating_sub(start))
            .filter(|row| *row < end.saturating_sub(start));
        let mut list_state = ListState::default().with_selected(selected);
        frame.render_stateful_widget(list, list_area, &mut list_state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    fn entry(name: &str) -> scan::FontEntry {
        scan::FontEntry {
            name: name.to_owned(),
            path: PathBuf::from(name),
            size: 0,
            mtime: SystemTime::UNIX_EPOCH,
            family: name.to_owned(),
            style: "Regular".to_owned(),
        }
    }

    #[test]
    fn rescan_keeps_filter_and_selected_font() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let mut tab = FontsTab::new(&paths);
        let _ = tab.on_job_result(
            JobResult::FontsScanned(Ok(vec![entry("A.ttf"), entry("B.ttf")])),
            &paths,
        );
        tab.filter.set_value("B");
        tab.apply_filter("B");
        assert_eq!(tab.visible.len(), 1);
        assert_eq!(tab.selected_entry().unwrap().name, "B.ttf");

        let _ = tab.on_job_result(
            JobResult::FontsScanned(Ok(vec![entry("0.ttf"), entry("A.ttf"), entry("B.ttf")])),
            &paths,
        );
        assert_eq!(tab.visible.len(), 1, "filter must survive a rescan");
        assert_eq!(tab.selected_entry().unwrap().name, "B.ttf");

        tab.filter.set_value("");
        tab.apply_filter("");
        let b_row = tab
            .visible
            .iter()
            .position(|&index| tab.entries[index].name == "B.ttf")
            .unwrap();
        tab.state.select(Some(b_row));
        let _ = tab.on_job_result(
            JobResult::FontsScanned(Ok(vec![
                entry("0.ttf"),
                entry("A.ttf"),
                entry("B.ttf"),
                entry("C.ttf"),
            ])),
            &paths,
        );
        assert_eq!(tab.selected_entry().unwrap().name, "B.ttf");
    }

    #[test]
    fn scan_error_clears_selection_and_keeps_error() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let mut tab = FontsTab::new(&paths);
        let _ = tab.on_job_result(JobResult::FontsScanned(Ok(vec![entry("A.ttf")])), &paths);
        let _ = tab.on_job_result(
            JobResult::FontsScanned(Err(std::io::Error::other("unreadable"))),
            &paths,
        );
        assert!(tab.visible.is_empty());
        assert_eq!(tab.state.selected(), None);
        assert!(tab.load_error.is_some());
    }
}
