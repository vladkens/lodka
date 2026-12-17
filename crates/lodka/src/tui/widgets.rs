// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! What a terminal UI needs that ratatui lacks, kept free of the app so it is copied between
//! vladkens' terminal UIs as it is: the colors of the terminal's own palette, the line above
//! and below with titles on them, numbered tabs, a list with its selection drawn as a table, the
//! box of a window, key hints, a scrollbar, text cut to fit, sizes, ages and times, keys in a
//! Cyrillic layout. From vladkens/dudl (MIT License),
//! https://github.com/vladkens/dudl/blob/main/src/tui.rs, whose colors follow vladkens/macmon's
//! https://github.com/vladkens/macmon/blob/main/src/app/tui/theme.rs.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use ratatui::Frame;
use ratatui::crossterm::event::KeyCode;
use ratatui::layout::{Constraint, Flex, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols::border;
use ratatui::text::{Line, Span};
use ratatui::widgets::{
  Block, BorderType, Cell, Row, Scrollbar, ScrollbarOrientation, ScrollbarState, Table,
};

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
/// Blank cells between two columns of a table.
pub const GAP: u16 = 2;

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

/// A list's rows: the selected one by its key, so it stays as the list changes under it. A row
/// with an empty key parts the others, and is never selected.
pub struct List {
  pub sel: String,
  /// The selection stays on the first row, whichever it becomes, until a move.
  top: bool,
  /// Where the selection is: the row that takes its place is selected when it goes.
  pub pos: usize,
  pub offset: usize,
}

impl Default for List {
  fn default() -> Self {
    Self::new()
  }
}

impl List {
  pub fn new() -> Self {
    Self { sel: String::new(), top: true, pos: 0, offset: 0 }
  }

  /// Keeps the selection in `keys`, the rows now.
  pub fn refresh(&mut self, keys: &[String]) {
    match keys.iter().position(|x| *x == self.sel) {
      Some(i) if !self.top && !self.sel.is_empty() => self.pos = i,
      _ => {
        self.pos = landing(keys, if self.top { 0 } else { self.pos }, false);
        self.sel = keys.get(self.pos).cloned().unwrap_or_default();
      }
    }
  }

  pub fn select(&mut self, keys: &[String], pos: usize) {
    self.top = false;
    self.pos = pos.min(keys.len().saturating_sub(1));
    self.sel = keys.get(self.pos).cloned().unwrap_or_default();
  }

  /// Moves the selection as `code` says: a row, from the last round to the first and back; a
  /// page of `page` rows; the first or the last row. Whether it was a key that moves.
  pub fn step(&mut self, keys: &[String], code: KeyCode, page: usize) -> bool {
    self.refresh(keys);
    let pos = self.pos;
    let taken = |i: &usize| !keys[*i].is_empty();
    let to = match code {
      KeyCode::Up | KeyCode::Char('k') => (0..pos).rev().find(taken).unwrap_or(usize::MAX),
      KeyCode::Down | KeyCode::Char('j') => (pos + 1..keys.len()).find(taken).unwrap_or(0),
      KeyCode::PageUp => pos.saturating_sub(page),
      KeyCode::PageDown => pos + page,
      KeyCode::Char('g') => 0,
      KeyCode::Char('G') => usize::MAX,
      _ => return false,
    };

    let back = matches!(code, KeyCode::Up | KeyCode::Char('k' | 'G') | KeyCode::PageUp);
    self.select(keys, landing(keys, to, back));
    true
  }

  /// The wheel moves the selection; a click selects a row, and says whether it was the
  /// selected one already. `rows` is where the rows were drawn.
  pub fn point(&mut self, keys: &[String], rows: Rect, at: Position, wheel: isize) -> bool {
    self.refresh(keys);
    if wheel != 0 {
      let pos = self.pos.saturating_add_signed(wheel);
      self.select(keys, landing(keys, pos, wheel < 0));
      return false;
    }

    let i = self.offset + usize::from(at.y.saturating_sub(rows.y));
    match keys.get(i) {
      _ if !rows.contains(at) => false,
      Some(x) if x.is_empty() => false,
      Some(x) if *x == self.sel => true,
      Some(_) => {
        self.select(keys, i);
        false
      }
      None => false,
    }
  }
}

/// The row a move to `to` selects: past the rows that part the others, on the way it goes,
/// `back` or not, else the nearest the other way.
fn landing(keys: &[String], to: usize, back: bool) -> usize {
  let Some(last) = keys.len().checked_sub(1) else { return 0 };
  let to = to.min(last);
  let taken = |i: &usize| !keys[*i].is_empty();
  let (mut down, mut up) = ((0..=to).rev(), to..=last);
  let found = match back {
    true => down.find(taken).or_else(|| up.find(taken)),
    false => up.find(taken).or_else(|| down.find(taken)),
  };

  found.unwrap_or(to)
}

/// Draws `rows` in `inner` under `header`, columns of `widths` and the last one taking the
/// rest, as every list of the UI is drawn: the selected row of `list` kept on screen and lit
/// from edge to edge, the scrollbar's thumb over the right side. The places of the columns,
/// where the rows are, and the rows a page moves.
pub fn table(
  f: &mut Frame,
  inner: Rect,
  widths: &[u16],
  header: Option<Vec<Cell<'static>>>,
  rows: Vec<Row<'static>>,
  list: &mut List,
) -> (Vec<Rect>, Rect, usize) {
  let area = f.area();
  let above = u16::from(header.is_some());
  let h = usize::from(inner.height.saturating_sub(above)).max(1);
  let len = rows.len();
  let pos = list.pos;
  if pos < list.offset {
    list.offset = pos;
  } else if pos >= list.offset + h {
    list.offset = pos + 1 - h;
  }

  list.offset = list.offset.min(len.saturating_sub(h));
  let offset = list.offset;

  // the columns between the blank sides, the rows from edge to edge
  let all = Rect { x: area.x, width: area.width, y: inner.y + above, height: h as u16 };
  let widths: Vec<_> =
    widths.iter().map(|&w| Constraint::Length(w)).chain([Constraint::Fill(1)]).collect();
  let rows = rows.into_iter().skip(offset).take(h);
  let mut table = Table::new(rows, &widths).column_spacing(GAP);
  if let Some(header) = header {
    table = table.header(Row::new(header));
  }

  f.render_widget(table, inner);
  if let Some(at) = pos.checked_sub(offset).filter(|&x| x < h && x < len) {
    let row = Rect { y: all.y + at as u16, height: 1, ..all };
    f.buffer_mut().set_style(row.intersection(area), SELECTED);
  }

  scrollbar(f, all.intersection(area), len, offset);
  let cols = Layout::horizontal(&widths).spacing(GAP).split(Rect { height: 1, ..inner }).to_vec();
  (cols, all.intersection(area), h.saturating_sub(1).max(1))
}

/// Tabs for a top line, each its number then its name: the current one's always, the others'
/// with `names`; and where each is from the line's start.
pub fn tabs<T: Copy + PartialEq>(
  all: &[(T, &str)],
  now: T,
  names: bool,
) -> (Vec<Span<'static>>, Vec<(T, u16, u16)>) {
  let (mut spans, mut at, mut places) = (vec![], 0, vec![]);
  for (i, &(tab, name)) in all.iter().enumerate() {
    let mut cell = vec![key((i + 1).to_string())];
    match tab == now {
      true => cell.push(heading(format!(" {name}"))),
      false if names => cell.push(faint(format!(" {name}"))),
      false => {}
    }

    if i > 0 {
      spans.push(text("  "));
      at += 2;
    }

    let w = cell.iter().map(Span::width).sum::<usize>() as u16;
    places.push((tab, at, w));
    at += w;
    spans.extend(cell);
  }

  (spans, places)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_list_passes_over_the_rows_that_part_the_others() {
    let keys: Vec<String> = ["", "a", "", "", "b", "c"].map(String::from).into();
    let mut x = List::new();
    let at = |x: &mut List, code: KeyCode| {
      x.step(&keys, code, 2);
      x.sel.clone()
    };

    // the first row it can take, then on past the empty ones either way, round at the ends
    x.refresh(&keys);
    assert_eq!(x.sel, "a");
    let moves = [KeyCode::Down, KeyCode::Down, KeyCode::Up, KeyCode::Up, KeyCode::Up];
    assert_eq!(moves.map(|k| at(&mut x, k)), ["b", "c", "b", "a", "c"]);
    assert_eq!([KeyCode::Char('g'), KeyCode::PageDown].map(|k| at(&mut x, k)), ["a", "b"]);

    // a click on one selects nothing; the wheel passes over them
    let rows = Rect::new(0, 0, 10, 6);
    assert!(!x.point(&keys, rows, Position::new(1, 2), 0) && x.sel == "b");
    x.point(&keys, rows, Position::new(1, 0), -1);
    assert_eq!(x.sel, "a");
  }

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
