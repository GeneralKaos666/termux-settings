//! Modal dialogs: confirmation, messages and single-line prompts.

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::buffer::Buffer;
use ratatui::layout::{HorizontalAlignment, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Widget, Wrap};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::chrome;
use crate::ui::Ui;
use crate::ui::input::Field;

/// The outcome of a dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DialogResult {
    /// A confirmation was accepted (`true`) or cancelled (`false`).
    Confirmed(bool),
    /// A message was dismissed.
    Acknowledged,
    /// A prompt's trimmed answer, or `None` when it was blank or cancelled.
    Text(Option<String>),
}

/// A modal box drawn over the current screen.
#[derive(Clone, Debug)]
pub enum Dialog {
    /// A yes/no question.
    Confirm {
        title: String,
        message: String,
        confirm_label: String,
        cancel_label: String,
        hint: String,
        focus_confirm: bool,
    },
    /// An informational message with a single dismiss button.
    Message { title: String, message: String },
    /// A question with one line of text input.
    Prompt {
        title: String,
        message: String,
        field: Field,
        placeholder: String,
    },
}

/// The most columns a dialog ever occupies.
const MAX_WIDTH: u16 = 64;

/// The number of lines `text` wraps to at `width` display cells, packing words
/// greedily and breaking words that are wider than a whole line.
fn wrapped_lines(text: &str, width: usize) -> usize {
    if width == 0 {
        return 1;
    }
    let mut lines = 1;
    let mut line_width = 0;
    for word in text.split_whitespace() {
        let word_width = word.width();
        let fits = word_width <= width;
        if line_width == 0 {
            if fits {
                line_width = word_width;
            } else {
                let full = word_width / width;
                let rem = word_width % width;
                lines += if rem == 0 { full - 1 } else { full };
                line_width = if rem == 0 { width } else { rem };
            }
        } else if line_width + 1 + word_width <= width {
            line_width += 1 + word_width;
        } else {
            lines += 1;
            if fits {
                line_width = word_width;
            } else {
                let full = word_width / width;
                let rem = word_width % width;
                lines += if rem == 0 { full - 1 } else { full };
                line_width = if rem == 0 { width } else { rem };
            }
        }
    }
    lines
}

impl Dialog {
    /// A yes/no question with `confirm_label` and `cancel_label` buttons.
    pub fn confirm(message: &str, confirm_label: &str, cancel_label: &str) -> Self {
        Self::Confirm {
            title: "Confirm".to_owned(),
            message: message.to_owned(),
            confirm_label: confirm_label.to_owned(),
            cancel_label: cancel_label.to_owned(),
            hint: "esc cancels".to_owned(),
            focus_confirm: true,
        }
    }

    /// An informational message titled `title`.
    pub fn message(message: &str, title: &str) -> Self {
        Self::Message {
            title: title.to_owned(),
            message: message.to_owned(),
        }
    }

    /// A prompt whose field starts at `initial`.
    pub fn prompt(message: &str, initial: &str) -> Self {
        Self::Prompt {
            title: "Input".to_owned(),
            message: message.to_owned(),
            field: Field::new(initial),
            placeholder: String::new(),
        }
    }

    /// Show `placeholder` in the prompt while its field is empty.
    pub fn with_placeholder(mut self, placeholder: &str) -> Self {
        if let Self::Prompt {
            placeholder: slot, ..
        } = &mut self
        {
            *slot = placeholder.to_owned();
        }
        self
    }

    /// A [`Widget`] wrapper that carries the [`Ui`] context.
    pub fn widget<'a>(&'a self, ui: &'a Ui) -> DialogWidget<'a> {
        DialogWidget { dialog: self, ui }
    }

    /// Handle a key press, returning a result once the dialog is finished.
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<DialogResult> {
        match self {
            Self::Confirm { focus_confirm, .. } => match key.code {
                KeyCode::Esc => Some(DialogResult::Confirmed(false)),
                KeyCode::Tab | KeyCode::BackTab | KeyCode::Left | KeyCode::Right => {
                    *focus_confirm = !*focus_confirm;
                    None
                }
                KeyCode::Enter => Some(DialogResult::Confirmed(*focus_confirm)),
                _ => None,
            },
            Self::Message { .. } => match key.code {
                KeyCode::Esc | KeyCode::Enter => Some(DialogResult::Acknowledged),
                _ => None,
            },
            Self::Prompt { field, .. } => match key.code {
                KeyCode::Esc => Some(DialogResult::Text(None)),
                KeyCode::Enter => {
                    let answer = field.value().trim();
                    Some(DialogResult::Text(
                        (!answer.is_empty()).then(|| answer.to_owned()),
                    ))
                }
                _ => {
                    field.handle_key(key);
                    None
                }
            },
        }
    }

    /// Draw the dialog centred in `area` on top of whatever is already there.
    pub fn render(&self, area: Rect, buf: &mut Buffer, ui: &Ui) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let width = (area.width * 9 / 10).min(MAX_WIDTH).clamp(1, area.width);
        let height = (self.height(width) + 2).min(area.height);
        let rect = Rect {
            x: area.x + area.width.saturating_sub(width) / 2,
            y: area.y + area.height.saturating_sub(height) / 2,
            width,
            height,
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_set(ui.glyphs.border_set())
            .title(format!(" {}", self.title()))
            .title_alignment(HorizontalAlignment::Left)
            .border_style(Style::default().fg(chrome::accent(ui.palette.dark)))
            .style(
                Style::default()
                    .bg(ui.palette.panel)
                    .fg(ui.palette.foreground),
            );
        let inner = block.inner(rect);
        Clear.render(rect, buf);
        block.render(rect, buf);
        if inner.width == 0 || inner.height == 0 {
            return;
        }

        let body = self.body_height(inner.width);
        let message_rect = Rect {
            x: inner.x,
            y: inner.y,
            width: inner.width,
            height: body,
        };
        let message_style = Style::default().fg(ui.palette.foreground);
        match self {
            Self::Confirm { message, hint, .. } => {
                Paragraph::new(message.as_str())
                    .style(message_style)
                    .wrap(Wrap { trim: true })
                    .render(message_rect, buf);
                if !hint.is_empty() {
                    let row = Rect {
                        y: inner.y + body,
                        height: 1,
                        ..inner
                    };
                    Paragraph::new(hint.as_str())
                        .style(Style::default().fg(ui.palette.muted))
                        .render(row, buf);
                }
            }
            Self::Message { message, .. } => {
                Paragraph::new(message.as_str())
                    .style(message_style)
                    .wrap(Wrap { trim: true })
                    .render(message_rect, buf);
            }
            Self::Prompt {
                message,
                field,
                placeholder,
                ..
            } => {
                Paragraph::new(message.as_str())
                    .style(message_style)
                    .wrap(Wrap { trim: true })
                    .render(message_rect, buf);
                if inner.height > body {
                    let row = Rect {
                        x: inner.x + 1,
                        y: inner.y + body,
                        width: inner.width.saturating_sub(2),
                        height: 1,
                    };
                    render_field(field, placeholder, row, buf, ui);
                }
            }
        }

        self.render_buttons(inner, buf, ui);
    }

    /// Rows the wrapped message occupies in `content_width` cells.
    fn body_height(&self, content_width: u16) -> u16 {
        wrapped_lines(self.message_text(), content_width as usize).max(1) as u16
    }

    /// Rows the dialog body needs, excluding its borders.
    fn height(&self, outer_width: u16) -> u16 {
        let body = self.body_height(outer_width.saturating_sub(2));
        match self {
            Self::Confirm { .. } => body + 2, // hint + buttons
            Self::Message { .. } => body + 1, // buttons
            Self::Prompt { .. } => body + 2,  // field + buttons
        }
    }

    /// The dialog's message text.
    fn message_text(&self) -> &str {
        match self {
            Self::Confirm { message, .. }
            | Self::Message { message, .. }
            | Self::Prompt { message, .. } => message,
        }
    }

    /// The border title.
    fn title(&self) -> &str {
        match self {
            Self::Confirm { title, .. }
            | Self::Message { title, .. }
            | Self::Prompt { title, .. } => title,
        }
    }

    /// The button labels and which one is focused, if any.
    fn buttons(&self) -> (Vec<&str>, Option<usize>) {
        match self {
            Self::Confirm {
                confirm_label,
                cancel_label,
                focus_confirm,
                ..
            } => (
                vec![confirm_label.as_str(), cancel_label.as_str()],
                Some(usize::from(!*focus_confirm)),
            ),
            Self::Message { .. } => (vec!["OK"], Some(0)),
            Self::Prompt { .. } => (vec!["OK", "Cancel"], None),
        }
    }

    /// Draw the right-aligned button row on the last inner row.
    fn render_buttons(&self, inner: Rect, buf: &mut Buffer, ui: &Ui) {
        if inner.height == 0 {
            return;
        }
        let (labels, focus) = self.buttons();
        let mut spans = Vec::new();
        for (index, label) in labels.iter().enumerate() {
            if index > 0 {
                spans.push(Span::raw(" "));
            }
            let style = if focus == Some(index) {
                Style::default()
                    .bg(chrome::accent(ui.palette.dark))
                    .fg(ui.palette.accent_foreground)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
                    .bg(ui.palette.boost)
                    .fg(ui.palette.foreground)
            };
            spans.push(Span::styled(format!(" {label} "), style));
        }
        let row = Rect {
            y: inner.y + inner.height - 1,
            height: 1,
            ..inner
        };
        Paragraph::new(Line::from(spans))
            .alignment(HorizontalAlignment::Right)
            .render(row, buf);
    }
}

/// A [`Widget`] adapter that draws a [`Dialog`] with its [`Ui`] context.
pub struct DialogWidget<'a> {
    dialog: &'a Dialog,
    ui: &'a Ui,
}

impl Widget for DialogWidget<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        self.dialog.render(area, buf, self.ui);
    }
}

/// Draw the prompt's text, its placeholder and a cursor block.
fn render_field(field: &Field, placeholder: &str, row: Rect, buf: &mut Buffer, ui: &Ui) {
    let width = row.width as usize;
    if width == 0 {
        return;
    }
    let offset = field.input.visual_scroll(width);
    let value = field.value();
    if value.is_empty() {
        buf.set_string(
            row.x,
            row.y,
            placeholder,
            Style::default().fg(ui.palette.muted),
        );
    }
    let mut visible = String::new();
    let mut consumed = 0usize;
    let mut used = 0usize;
    for character in value.chars() {
        let char_width = character.width().unwrap_or(0);
        if consumed < offset {
            consumed += char_width;
            continue;
        }
        if used + char_width > width {
            break;
        }
        visible.push(character);
        used += char_width;
    }
    let style = Style::default().fg(ui.palette.foreground);
    buf.set_string(row.x, row.y, &visible, style);

    let cursor = field.input.visual_cursor().saturating_sub(offset);
    if cursor < width {
        let cell = &mut buf[(row.x + cursor as u16, row.y)];
        cell.set_style(Style::default().add_modifier(Modifier::REVERSED));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn message_acknowledges_on_enter() {
        let mut dialog = Dialog::message("done", "Notice");
        assert_eq!(
            dialog.handle_key(press(KeyCode::Enter)),
            Some(DialogResult::Acknowledged)
        );
    }

    #[test]
    fn prompt_keeps_typed_text() {
        let mut dialog = Dialog::prompt("Name", "custom");
        dialog.handle_key(press(KeyCode::Char('x')));
        assert_eq!(
            dialog.handle_key(press(KeyCode::Enter)),
            Some(DialogResult::Text(Some("customx".to_owned())))
        );
    }

    #[test]
    fn long_wide_words_wrap_by_display_width() {
        assert_eq!(wrapped_lines("界界界", 4), 2);
        assert_eq!(wrapped_lines("界界界", 6), 1);
        assert_eq!(wrapped_lines("界界界界界", 4), 3);
    }
}
