//! The landing screen: hero, status and a four-item menu.

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::Frame;
use ratatui::layout::{Constraint, HorizontalAlignment, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, List, ListItem, ListState, Paragraph};

use crate::chrome;
use crate::model::colors::TerminalColors;
use crate::paths::Paths;
use crate::runtime::{JobResult, Task};
use crate::screens::{ScreenAction, ScreenKind};
use crate::ui::dialog::DialogResult;
use crate::ui::focus::{Move, list_move};
use crate::ui::text;
use crate::ui::{Ui, pane};

/// The menu entries, in display order.
const ITEMS: [(&str, ScreenKind); 5] = [
    ("Preset Themes", ScreenKind::Presets),
    ("Terminal Colors", ScreenKind::Terminal),
    ("App Theme", ScreenKind::AppTheme),
    ("Fonts", ScreenKind::FontsTab),
    ("Quit", ScreenKind::Main),
];

/// Rows the bordered menu box needs: items plus its two borders.
const MENU_HEIGHT: u16 = 7;

/// The landing menu.
pub struct MainMenu {
    /// Which menu entry is highlighted.
    pub list: ListState,
    /// The active theme's colours, captured once and refreshed on return.
    colors: TerminalColors,
    /// The active theme's library-relative name.
    active_label: String,
}

impl MainMenu {
    /// Build the menu with defaults; the active theme loads on open.
    pub fn new(_paths: &Paths) -> Self {
        Self {
            list: ListState::default().with_selected(Some(0)),
            colors: TerminalColors::default(),
            active_label: "loading…".to_owned(),
        }
    }

    /// Ask a worker to read the active theme and its label.
    pub fn opened(&mut self, paths: &Paths) -> ScreenAction {
        ScreenAction::Job(Task::LoadMainMenu {
            paths: paths.clone(),
        })
    }

    /// Re-read the active theme after a change made on another screen.
    pub fn reload(&mut self, paths: &Paths) -> ScreenAction {
        ScreenAction::Job(Task::LoadMainMenu {
            paths: paths.clone(),
        })
    }

    /// Apply the loaded active-theme colours and label.
    pub fn on_job_result(&mut self, result: JobResult, _paths: &Paths) -> ScreenAction {
        match result {
            JobResult::MainMenuLoaded(data) => {
                self.colors = data.colors;
                self.active_label = data.active_label;
                ScreenAction::applied(self.colors.clone(), "")
            }
            _ => ScreenAction::None,
        }
    }

    /// Handle a key press, returning the action the app should apply.
    pub fn handle_key(&mut self, key: KeyEvent, _paths: &Paths) -> ScreenAction {
        let len = ITEMS.len();
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => ScreenAction::Quit,
            KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => {
                list_move(&mut self.list, len, Move::Up, len);
                ScreenAction::None
            }
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
                list_move(&mut self.list, len, Move::Down, len);
                ScreenAction::None
            }
            KeyCode::Home => {
                list_move(&mut self.list, len, Move::Home, len);
                ScreenAction::None
            }
            KeyCode::End => {
                list_move(&mut self.list, len, Move::End, len);
                ScreenAction::None
            }
            KeyCode::PageUp => {
                list_move(&mut self.list, len, Move::PageUp, len);
                ScreenAction::None
            }
            KeyCode::PageDown => {
                list_move(&mut self.list, len, Move::PageDown, len);
                ScreenAction::None
            }
            KeyCode::Enter => match self.list.selected().unwrap_or(0) {
                4 => ScreenAction::Quit,
                index => ScreenAction::Push(ITEMS[index].1),
            },
            _ => ScreenAction::None,
        }
    }

    /// Handle the result of a dialog. The menu opens none.
    pub fn on_dialog(&mut self, _result: DialogResult, _paths: &Paths) -> ScreenAction {
        ScreenAction::None
    }

    /// The key bindings the help bar shows for this screen.
    pub fn help(&self) -> Vec<(&'static str, &'static str)> {
        vec![
            ("↑/↓", "move"),
            ("Enter", "open"),
            ("Esc", "quit"),
            ("q", "quit"),
        ]
    }

    /// Draw the hero, status line and menu box.
    pub fn render(&self, frame: &mut Frame, area: Rect, ui: &Ui) {
        frame.render_widget(
            Block::default().style(
                Style::default()
                    .bg(ui.palette.background)
                    .fg(ui.palette.foreground),
            ),
            area,
        );

        let header = vec![
            Line::from("change terminal & app colours, live")
                .style(Style::default().fg(ui.palette.muted))
                .alignment(HorizontalAlignment::Center),
            Line::from(""),
            text::palette_strip(&self.colors).alignment(HorizontalAlignment::Center),
            Line::from(""),
            Line::from(vec![
                Span::styled("active theme  ", Style::default().fg(ui.palette.muted)),
                Span::styled(
                    self.active_label.clone(),
                    Style::default()
                        .fg(ui.palette.primary)
                        .add_modifier(Modifier::BOLD),
                ),
            ])
            .alignment(HorizontalAlignment::Center),
        ];

        let header_height = (header.len() as u16).min(area.height.saturating_sub(MENU_HEIGHT));
        let [header_area, menu_area] = Layout::vertical([
            Constraint::Length(header_height),
            Constraint::Min(MENU_HEIGHT),
        ])
        .areas(area);
        frame.render_widget(
            Paragraph::new(header).style(Style::default().bg(ui.palette.background)),
            header_area,
        );

        let menu_width = 62.min(area.width);
        let menu_rect = Rect {
            x: area.x + area.width.saturating_sub(menu_width) / 2,
            y: menu_area.y,
            width: menu_width,
            height: menu_area.height.min(MENU_HEIGHT),
        };
        let items: Vec<ListItem> = ITEMS
            .iter()
            .map(|(label, _)| ListItem::new(Line::from(format!("  {label}"))))
            .collect();
        let list = List::new(items)
            .block(pane(ui, " menu"))
            .highlight_symbol(ui.glyphs.marker())
            .highlight_style(
                Style::default()
                    .bg(chrome::accent(ui.palette.dark))
                    .fg(ui.palette.accent_foreground)
                    .add_modifier(Modifier::BOLD),
            );
        let mut list_state = self.list;
        frame.render_stateful_widget(list, menu_rect, &mut list_state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_documents_the_q_quit_key() {
        let dir = tempfile::tempdir().unwrap();
        let menu = MainMenu::new(&Paths::new(dir.path()));
        let keys: Vec<&str> = menu.help().into_iter().map(|(key, _)| key).collect();
        assert!(keys.contains(&"q"));
        assert!(keys.contains(&"Esc"));
    }
}
