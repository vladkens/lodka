// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! The UI's colors: the terminal's own palette (the default foreground and the 16 ANSI colors),
//! so lodka follows the terminal theme. From vladkens/dudl (MIT License),
//! https://github.com/vladkens/dudl/blob/main/src/tui.rs, which follows vladkens/macmon's
//! https://github.com/vladkens/macmon/blob/main/src/app/tui/theme.rs.

use std::borrow::Cow;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;

pub const BORDER: Color = Color::DarkGray;
/// Secondary text: totals, separators, what is stopped.
pub const DIM: Color = Color::DarkGray;
pub const TEXT: Color = Color::Reset;
/// The key in a hint or a button; no value uses cyan.
pub const KEY: Color = Color::Cyan;
/// The selected row or button: one gray bar in the text color, faint and colored text included.
pub const SELECTED: Style =
  Style::new().fg(TEXT).bg(Color::DarkGray).remove_modifier(Modifier::DIM);
/// A size in a window's words: what goes, what a clean frees.
pub const SIZE: Style = Style::new().fg(Color::Green).add_modifier(Modifier::BOLD);
/// A folder or a file on the Mac.
pub const FOLDER: Color = Color::Blue;
/// A value a row has none of: the memory of a stopped container, the size not read yet.
pub const DASH: &str = "–";

pub fn text(x: impl Into<Cow<'static, str>>) -> Span<'static> {
  Span::styled(x, TEXT)
}

pub fn dim(x: impl Into<Cow<'static, str>>) -> Span<'static> {
  Span::styled(x, DIM)
}

/// The text color made faint, which reads the same in light and dark themes: labels, status.
pub fn faint(x: impl Into<Cow<'static, str>>) -> Span<'static> {
  Span::styled(x, Style::new().fg(TEXT).add_modifier(Modifier::DIM))
}

pub fn heading(x: impl Into<Cow<'static, str>>) -> Span<'static> {
  Span::styled(x, Style::new().fg(TEXT).add_modifier(Modifier::BOLD))
}

pub fn key(x: impl Into<Cow<'static, str>>) -> Span<'static> {
  Span::styled(x, KEY)
}

pub fn warn(x: impl Into<Cow<'static, str>>) -> Span<'static> {
  Span::styled(x, Color::Red)
}

/// Green up to a third of the whole, yellow up to two thirds, red above: macmon's load colors.
pub fn gradient(share: f64) -> Color {
  match share {
    x if x <= 1.0 / 3.0 => Color::Green,
    x if x <= 2.0 / 3.0 => Color::Yellow,
    _ => Color::Red,
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn load_colors_in_thirds() {
    let steps = [
      (0.0, Color::Green),
      (1.0 / 3.0, Color::Green),
      (0.34, Color::Yellow),
      (2.0 / 3.0, Color::Yellow),
      (0.67, Color::Red),
      (2.0, Color::Red),
    ];
    for (share, color) in steps {
      assert_eq!(gradient(share), color, "{share}");
    }
  }
}
