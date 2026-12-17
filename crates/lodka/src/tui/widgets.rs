// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! What a terminal UI needs that ratatui lacks, kept free of the app so it is copied between
//! vladkens' terminal UIs as it is: the colors of the terminal's own palette, the line above
//! and below with titles on them, the box of a window, key hints, a scrollbar, text cut to fit,
//! sizes, ages and times, keys in a Cyrillic layout. From vladkens/dudl (MIT License),
//! https://github.com/vladkens/dudl/blob/main/src/tui.rs, whose colors follow vladkens/macmon's
//! https://github.com/vladkens/macmon/blob/main/src/app/tui/theme.rs.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use ratatui::Frame;
use ratatui::layout::{Constraint, Flex, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols::border;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Scrollbar, ScrollbarOrientation, ScrollbarState};

pub const BORDER: Color = Color::DarkGray;
/// Secondary text: totals, separators, what is stopped.
pub const DIM: Color = Color::DarkGray;
pub const TEXT: Color = Color::Reset;
/// The key in a hint or a button; no value uses cyan.
pub const KEY: Color = Color::Cyan;
/// The selected row or button: one gray bar in the text color, faint and colored text included.
pub const SELECTED: Style =
  Style::new().fg(TEXT).bg(Color::DarkGray).remove_modifier(Modifier::DIM);
/// A size in a window's words, lit so it reads at once.
pub const SIZE: Style = Style::new().fg(Color::Green).add_modifier(Modifier::BOLD);
/// A folder or a file.
pub const FOLDER: Color = Color::Blue;
/// A value a row has none of, or doesn't have yet.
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

pub const HOUR: i64 = 3600;
pub const DAY: i64 = 24 * HOUR;
/// The average Gregorian year, in seconds.
pub const YEAR: i64 = 31_556_952;
pub const MONTH: i64 = YEAR / 12;

/// A rounded box with titles in the default text color.
pub fn frame() -> Block<'static> {
  Block::bordered()
    .border_type(BorderType::Rounded)
    .border_style(BORDER)
    .title_style(Style::new().fg(TEXT))
}

/// The screen: a line above and one below with the titles on them, blank sides, so the rows get
/// the width; titles sit as on a box.
pub fn rule() -> Block<'static> {
  let (line, side) = ("─", " ");
  frame().border_set(border::Set {
    top_left: line,
    top_right: line,
    bottom_left: line,
    bottom_right: line,
    vertical_left: side,
    vertical_right: side,
    ..border::ROUNDED
  })
}

/// A title on the left of a border: `╭─ text ──`.
pub fn left(spans: Vec<Span<'static>>) -> Line<'static> {
  let mut line = vec![Span::styled("─ ", BORDER)];
  line.extend(spans);
  line.push(" ".into());
  Line::from(line)
}

/// A title on the right of a border: `── text ─╮`.
pub fn right(spans: Vec<Span<'static>>) -> Line<'static> {
  let mut line = vec![Span::raw(" ")];
  line.extend(spans);
  line.push(Span::styled(" ─", BORDER));
  Line::from(line).right_aligned()
}

/// An area `w` by `h` in the middle of `area`.
pub fn centered(area: Rect, w: u16, h: u16) -> Rect {
  let [area] = Layout::horizontal([Constraint::Length(w)]).flex(Flex::Center).areas(area);
  let [area] = Layout::vertical([Constraint::Length(h)]).flex(Flex::Center).areas(area);
  area
}

/// Key hints joined by a dim `|`: a letter key is lit inside its label (`quit`), other keys go
/// before it, a key without a label stands alone (`?`).
pub fn hints(items: &[(&'static str, &'static str)]) -> Vec<Span<'static>> {
  let mut spans = vec![];
  for (i, &(k, label)) in items.iter().enumerate() {
    if i > 0 {
      spans.push(dim(" | "));
    }

    match label.find(k) {
      _ if label.is_empty() => spans.push(key(k)),
      Some(at) if k.len() == 1 => {
        spans.extend([faint(&label[..at]), key(k), faint(&label[at + 1..])])
      }
      _ => spans.extend([key(k), faint(format!(" {label}"))]),
    }
  }

  spans
}

/// The thumb of a list of `len` rows scrolled to `offset`, over the right border beside `rows`.
pub fn scrollbar(f: &mut Frame, rows: Rect, len: usize, offset: usize) {
  let h = usize::from(rows.height);
  if len <= h || h < 3 {
    return;
  }

  let mut state = ScrollbarState::new(len - h + 1).position(offset);
  let bar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
    .begin_symbol(None)
    .end_symbol(None)
    .track_symbol(None)
    .thumb_symbol("┃")
    .style(BORDER)
    .thumb_style(TEXT);
  f.render_stateful_widget(bar, rows, &mut state);
}

/// The Latin letter on the same key of a Russian or Ukrainian layout, so keys work in either.
pub fn latin(c: char) -> char {
  const NATIVE: &str = "йцукенгшщзхъфывапролджэячсмитьбюіїє";
  const LATIN: &str = "qwertyuiop[]asdfghjkl;'zxcvbnm,.s]'";
  let lower = c.to_lowercase().next().unwrap_or(c);
  match NATIVE.chars().zip(LATIN.chars()).find(|&(x, _)| x == lower) {
    Some((_, x)) if c.is_uppercase() => x.to_ascii_uppercase(),
    Some((_, x)) => x,
    None => c,
  }
}

/// `spans` in at most `room` cells: the one that doesn't fit ends in `…`, the rest is left out.
pub fn fit(spans: Vec<Span<'static>>, room: usize) -> Vec<Span<'static>> {
  let mut left = room;
  let mut out = vec![];
  for x in spans {
    let n = x.content.chars().count();
    if n > left {
      out.push(Span::styled(shorten_end(&x.content, left), x.style));
      break;
    }

    left -= n;
    out.push(x);
  }

  out
}

/// The end of `text` in at most `room` chars: the end of a path matters more than its start.
pub fn shorten(text: &str, room: usize) -> String {
  let n = text.chars().count();
  if n <= room {
    return text.into();
  }

  format!("…{}", text.chars().skip(n + 1 - room.max(1)).collect::<String>())
}

/// The start of `text` in at most `room` chars.
pub fn shorten_end(text: &str, room: usize) -> String {
  if text.chars().count() <= room {
    return text.into();
  }

  let head: String = text.chars().take(room.saturating_sub(1)).collect();
  format!("{}…", head.trim_end())
}

/// `text` in rows of at most `room` chars, broken at its spaces, `most` rows at most: the last
/// one ends in `…` when there is more.
pub fn wrapped(text: &str, room: usize, most: usize) -> Vec<String> {
  let mut rows = vec![String::new()];
  for word in text.split_whitespace() {
    let row = rows.last_mut().expect("a row");
    match row.chars().count() {
      0 => row.push_str(word),
      n if n + 1 + word.chars().count() > room => rows.push(word.into()),
      _ => {
        row.push(' ');
        row.push_str(word);
      }
    }
  }

  if rows.len() > most {
    rows.truncate(most.max(1));
    rows.last_mut().expect("a row").push_str(" …");
  }

  rows.iter().map(|x| shorten_end(x, room)).collect()
}

/// `items` joined by `sep` in at most `room` cells: as many as fit, then how many more there
/// are (`8080→80 +2`).
pub fn several(items: &[String], sep: &str, room: usize) -> String {
  let fits = |x: &String| x.chars().count() <= room;
  let cut = |n: usize| format!("{} +{}", items[..n].join(sep), items.len() - n);
  let all = items.join(sep);
  match (1..items.len()).rev().map(cut).find(fits) {
    _ if fits(&all) => all,
    Some(x) => x,
    None => shorten_end(&all, room),
  }
}

pub fn tilde(path: &Path) -> String {
  let home = std::env::var_os("HOME").map(PathBuf::from);
  match home.as_deref().and_then(|x| path.strip_prefix(x).ok()) {
    Some(rest) if rest.as_os_str().is_empty() => "~".into(),
    Some(rest) => format!("~/{}", rest.display()),
    None => path.display().to_string(),
  }
}

pub fn plural(n: usize, word: &str) -> String {
  if n == 1 { word.into() } else { format!("{word}s") }
}

/// Bytes in the most readable unit, as macmon: `512B`, `64K`, `286M`, `1.5G`, `128G`, `2.0T`. The
/// unit follows the rounded value, so 1023.9 MiB reads `1.0G`.
pub fn fmt_size(bytes: u64) -> String {
  const UNITS: [&str; 5] = ["K", "M", "G", "T", "P"];
  if bytes < 1024 {
    return format!("{bytes}B");
  }

  let mut v = bytes as f64 / 1024.0;
  let mut i = 0;
  while v >= 1023.5 && i < UNITS.len() - 1 {
    v /= 1024.0;
    i += 1;
  }

  // tenths from `G` on, up to `99.9`
  match (i, v) {
    (0 | 1, _) => format!("{v:.0}{}", UNITS[i]),
    (_, v) if v < 99.95 => format!("{v:.1}{}", UNITS[i]),
    _ => format!("{v:.0}{}", UNITS[i]),
  }
}

/// How long before `now` time `t` was, in at most 4 cells: `now` under an hour and for a time
/// ahead, then `5h`, `12d`, `11mo`, `3y`.
pub fn fmt_age(t: i64, now: i64) -> String {
  match now.saturating_sub(t) {
    x if x < HOUR => "now".into(),
    x if x < DAY => format!("{}h", x / HOUR),
    x if x < 2 * MONTH => format!("{}d", x / DAY),
    x if x < 2 * YEAR => format!("{}mo", x / MONTH),
    x => format!("{}y", x / YEAR),
  }
}

/// Time `t` in local time to the minute, `2026-12-07 19:24`, or to the second.
pub fn fmt_time(t: i64, seconds: bool) -> String {
  // SAFETY: tm is plain data, all zeros is a valid value
  let mut tm: libc::tm = unsafe { std::mem::zeroed() };
  // SAFETY: both pointers are valid for the call
  unsafe { libc::localtime_r(&t, &mut tm) };
  let (year, mon, day) = (tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday);
  let day = format!("{year}-{mon:02}-{day:02} {:02}:{:02}", tm.tm_hour, tm.tm_min);
  if seconds { format!("{day}:{:02}", tm.tm_sec) } else { day }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn formats_sizes_and_ages() {
    let sizes = [
      (0, "0B"),
      (1023, "1023B"),
      (4096, "4K"),
      (286 << 20, "286M"),
      ((1 << 30) - (1 << 16), "1.0G"),
      (5 << 30, "5.0G"),
      (165_500 << 20, "162G"),
      (3 << 40, "3.0T"),
    ];
    for (bytes, want) in sizes {
      assert_eq!(fmt_size(bytes), want, "{bytes}");
    }

    let now = 2_000_000_000;
    let ages = [
      (-60, "now"),
      (HOUR - 1, "now"),
      (HOUR, "1h"),
      (DAY, "1d"),
      (2 * MONTH - 1, "60d"),
      (2 * MONTH, "2mo"),
      (2 * YEAR, "2y"),
    ];
    for (age, want) in ages {
      assert_eq!(fmt_age(now - age, now), want, "{age}");
    }
  }

  #[test]
  fn cuts_text_to_fit() {
    assert_eq!(shorten("/Users/me/Code/shop", 10), "…Code/shop");
    assert_eq!(shorten_end("registry.example.com/shop/web", 12), "registry.ex…");
    assert_eq!(shorten_end("short", 12), "short");
    let cut = fit(vec![text("running"), dim(" · 2 CPUs")], 12);
    let cut: Vec<&str> = cut.iter().map(|x| x.content.as_ref()).collect();
    assert_eq!(cut, ["running", " · 2…"]);
  }

  #[test]
  fn hints_light_the_key_in_its_word() {
    let spans = hints(&[("?", ""), ("q", "quit"), ("space", "stop"), ("x", "shell")]);
    let shown: String = spans.iter().map(|x| x.content.as_ref()).collect();
    assert_eq!(shown, "? | quit | space stop | x shell");
    let keys: Vec<&str> =
      spans.iter().filter(|x| x.style.fg == Some(KEY)).map(|x| x.content.as_ref()).collect();
    assert_eq!(keys, ["?", "q", "space", "x"]);
  }

  #[test]
  fn letters_of_a_cyrillic_layout() {
    for (native, want) in [('ы', 's'), ('і', 's'), ('к', 'r'), ('в', 'd'), ('П', 'G'), ('x', 'x')]
    {
      assert_eq!(latin(native), want);
    }
  }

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
