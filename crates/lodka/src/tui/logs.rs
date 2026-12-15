// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! A container's logs over the screen: the last lines, new ones following while the view is at
//! the end, the colors a program wrote kept in the terminal's own palette. The view, its keys and
//! its wrapping are those of the file viewer of vladkens/dudl (MIT License),
//! https://github.com/vladkens/dudl/blob/main/src/view.rs.

use std::collections::VecDeque;
use std::io::Read;
use std::iter::Peekable;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::str::Chars;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;

use ratatui::Frame;
use ratatui::crossterm::event::KeyCode;
use ratatui::layout::{Constraint, Flex, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, StyledGrapheme};
use ratatui::widgets::{Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState};

use super::docker::{self, Docker, Frames};
use super::theme::{BORDER, TEXT, dim, faint, text, warn};
use super::widgets::{fit, hints, left, right, rule, shorten_end};

/// Lines asked of Docker when the logs open, and the most kept as new ones come.
const TAIL: usize = 1000;
const KEEP: usize = 10_000;
/// Bytes of a line with no end before it is shown as one.
const LONG: usize = 64 << 10;
/// Chunks of the stream waiting for a frame before Docker waits for the UI.
const AHEAD: usize = 64;
const TAB: usize = 8;
/// The 16 colors of the terminal's palette, by their ANSI number.
const ANSI: [Color; 16] = [
  Color::Black,
  Color::Red,
  Color::Green,
  Color::Yellow,
  Color::Blue,
  Color::Magenta,
  Color::Cyan,
  Color::Gray,
  Color::DarkGray,
  Color::LightRed,
  Color::LightGreen,
  Color::LightYellow,
  Color::LightBlue,
  Color::LightMagenta,
  Color::LightCyan,
  Color::White,
];

pub struct Logs {
  pub id: String,
  pub name: String,
  /// The stream's text from its thread, or why Docker gave none.
  rx: Receiver<Result<Vec<u8>, String>>,
  /// The connection, shut when the stream ends or the view closes: an open one keeps the VM
  /// awake.
  stream: UnixStream,
  /// Docker closed the stream: the container stopped, or was stopped all along.
  ended: bool,
  failed: Option<String>,
  lines: VecDeque<Line<'static>>,
  /// Rows each line takes at `wide` columns; 0 when not measured yet.
  heights: VecDeque<usize>,
  wide: usize,
  /// The bytes of the last line while its end hasn't come: it shows as far as it is.
  part: Vec<u8>,
  /// The colors a program set carry on to its next lines: at the start of `part`, and now.
  style: Style,
  /// The first line on screen, from its row `sub` when it wraps.
  top: usize,
  sub: usize,
  /// Rows on screen and columns for a line, in the last frame.
  page: usize,
  room: usize,
  /// The view stays at the end as lines come.
  follow: bool,
}

impl Logs {
  /// Opens the stream of container `id`; a thread asks Docker and reads, so a VM that wakes
  /// for it keeps the keys live.
  pub fn open(d: &Docker, id: &str, name: &str) -> std::io::Result<Logs> {
    let s = d.dial()?;
    let stream = s.try_clone()?;
    let (tx, rx) = mpsc::sync_channel(AHEAD);
    let container = id.to_string();
    thread::spawn(move || {
      let (mut body, framed) = match docker::logs(s, &container, TAIL) {
        Ok(x) => x,
        Err(e) => {
          let _ = tx.send(Err(e.to_string()));
          return;
        }
      };

      let (mut frames, mut buf) = (Frames::default(), vec![0; 16 << 10]);
      while let Ok(n @ 1..) = body.read(&mut buf) {
        let data = if framed { frames.push(&buf[..n]) } else { buf[..n].to_vec() };
        if tx.send(Ok(data)).is_err() {
          return;
        }
      }
    });

    Ok(Logs::new(id, name, rx, stream))
  }

  fn new(id: &str, name: &str, rx: Receiver<Result<Vec<u8>, String>>, stream: UnixStream) -> Logs {
    Logs {
      id: id.into(),
      name: name.into(),
      rx,
      stream,
      ended: false,
      failed: None,
      lines: VecDeque::new(),
      heights: VecDeque::new(),
      wide: 0,
      part: vec![],
      style: Style::new(),
      top: 0,
      sub: 0,
      page: 1,
      room: 80,
      follow: true,
    }
  }

  /// Whether the view is at the end of a stream Docker closed, to read on from when its
  /// container runs again. Not above the end, where one reads and keeps the place; not after a
  /// stream Docker refused, which it would refuse again.
  pub fn waits(&self) -> bool {
    self.ended && self.follow && self.failed.is_none()
  }

  /// Takes what the stream brought since the last frame, `AHEAD` chunks at most: a container
  /// that writes faster than the UI reads waits for it, the keys don't.
  pub fn pump(&mut self) {
    for _ in 0..AHEAD {
      match self.rx.try_recv() {
        Ok(Ok(data)) => self.feed(&data),
        Ok(Err(e)) => self.failed = Some(e),
        Err(TryRecvError::Empty) => break,
        Err(TryRecvError::Disconnected) => {
          // Docker keeps a connection after its answer ended, and the view may stay for long
          let _ = self.stream.shutdown(Shutdown::Both);
          self.ended = true;
          break;
        }
      }
    }
  }

  /// Adds `data` to the lines: each ends at its `\n`, the last one shows before its end comes.
  fn feed(&mut self, data: &[u8]) {
    for piece in data.split_inclusive(|x| *x == b'\n') {
      let open = !self.part.is_empty();
      self.part.extend_from_slice(piece);
      let whole = piece.ends_with(b"\n") || self.part.len() >= LONG;
      let (line, style) = paint(&self.part, self.style);

      // the line takes the place of its start; a new one that of the oldest past the most kept
      match open {
        true => {
          self.lines.pop_back();
          self.heights.pop_back();
        }
        false if self.lines.len() == KEEP => {
          self.lines.pop_front();
          self.heights.pop_front();
          (self.top, self.sub) = if self.top == 0 { (0, 0) } else { (self.top - 1, self.sub) };
        }
        false => {}
      }

      self.lines.push_back(line);
      self.heights.push_back(0);
      if whole {
        self.part.clear();
        self.style = style;
      }
    }
  }

  /// Moves through the logs on a key; `true` when the key goes back to the list.
  pub fn handle_key(&mut self, code: KeyCode) -> bool {
    let page = self.page.max(1) as isize;
    match code {
      KeyCode::Esc | KeyCode::Left | KeyCode::Char('h') => return true,
      KeyCode::Up | KeyCode::Char('k') => self.scroll(-1),
      KeyCode::Down | KeyCode::Char('j') => self.scroll(1),
      KeyCode::PageUp => self.scroll(-page),
      KeyCode::PageDown => self.scroll(page),
      KeyCode::Char('g') => (self.top, self.sub, self.follow) = (0, 0, self.last() == (0, 0)),
      KeyCode::Char('G') => self.follow = true,
      _ => {}
    }

    false
  }

  /// Moves by `by` rows on screen: into a wrapped line, then on to the next. A move up stops
  /// following, one to the end follows again.
  pub fn scroll(&mut self, by: isize) {
    self.settle();
    let mut n = if self.lines.is_empty() { 0 } else { by.unsigned_abs() };
    while n > 0 {
      if by > 0 {
        let step = n.min(self.height(self.top) - 1 - self.sub);
        (self.sub, n) = (self.sub + step, n - step);
        if n == 0 || self.top + 1 >= self.lines.len() {
          break;
        }

        (self.top, self.sub, n) = (self.top + 1, 0, n - 1);
      } else {
        let step = n.min(self.sub);
        (self.sub, n) = (self.sub - step, n - step);
        if n == 0 || self.top == 0 {
          break;
        }

        self.top -= 1;
        (self.sub, n) = (self.height(self.top) - 1, n - 1);
      }
    }

    self.clamp();
    self.follow = (self.top, self.sub) == self.last();
  }

  /// Rows line `i` takes on screen.
  fn height(&mut self, i: usize) -> usize {
    if self.wide != self.room {
      self.heights.iter_mut().for_each(|x| *x = 0);
      self.wide = self.room;
    }

    if self.heights[i] == 0 {
      self.heights[i] = wrap(&self.lines[i], self.room, usize::MAX).len();
    }

    self.heights[i]
  }

  /// Where the screen starts with the end of the logs at its bottom.
  fn last(&mut self) -> (usize, usize) {
    let mut rows = 0;
    for i in (0..self.lines.len()).rev() {
      let n = self.height(i);
      if rows + n >= self.page {
        return (i, rows + n - self.page);
      }

      rows += n;
    }

    (0, 0)
  }

  fn clamp(&mut self) {
    if self.lines.is_empty() {
      (self.top, self.sub) = (0, 0);
      return;
    }

    self.top = self.top.min(self.lines.len() - 1);
    self.sub = self.sub.min(self.height(self.top) - 1);
    (self.top, self.sub) = (self.top, self.sub).min(self.last());
  }

  /// Puts the view where it is to be: at the end while it follows.
  fn settle(&mut self) {
    match self.follow {
      true => (self.top, self.sub) = self.last(),
      false => self.clamp(),
    }
  }

  /// The rows from row `sub` of line `top` on, a page at most, and the line after the last.
  fn screen(&self) -> (Vec<Line<'static>>, usize) {
    let (mut out, mut i) = (vec![], self.top);
    while out.len() < self.page && i < self.lines.len() {
      let skip = if i == self.top { self.sub } else { 0 };
      let rows = wrap(&self.lines[i], self.room, skip + self.page - out.len());
      out.extend(rows.into_iter().skip(skip).map(Line::from));
      i += 1;
    }

    (out, i)
  }

  /// Draws the logs with the container's `state` after its name.
  pub fn draw(&mut self, f: &mut Frame, state: Vec<Span<'static>>) {
    let area = f.area();
    let width = usize::from(area.width);
    let block = rule();
    let inner = block.inner(area);
    self.page = usize::from(inner.height).max(1);
    self.room = usize::from(inner.width);
    self.settle();
    let (lines, end) = self.screen();

    // as the tabs: the name left with its state, `lodka vX` right; the version gives way first
    let version = format!("{} v{}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
    let taken = 11 + state.iter().map(Span::width).sum::<usize>();
    let need = taken + self.name.chars().count() + version.len();
    let version = if need <= width { version } else { String::new() };
    let name = shorten_end(&self.name, width.saturating_sub(taken + version.len()));
    let mut title = vec![text(name), dim(" · ")];
    title.extend(state);

    let at = match (&self.failed, self.lines.len()) {
      (Some(e), _) => warn(format!("Cannot read the logs: {e}")),
      (None, 0) => faint("no lines"),
      (None, n) => faint(format!("lines {}–{end} of {n}", self.top + 1)),
    };

    // narrow, where the view is gives way to the hint
    let hint = hints(&[("esc", "close")]);
    let low = width.saturating_sub(9 + hint.iter().map(Span::width).sum::<usize>());
    let mut block = block.title(left(title)).title_bottom(right(hint));
    if low >= 8 {
      block = block.title_bottom(left(fit(vec![at], low)));
    }

    if !version.is_empty() {
      block = block.title(right(vec![text(version)]));
    }

    f.render_widget(block, area);
    f.render_widget(Paragraph::new(lines), inner);
    if self.lines.is_empty() && self.failed.is_none() {
      let why = if self.ended { "no logs" } else { "no logs yet" };
      let [mid] = Layout::vertical([Constraint::Length(1)]).flex(Flex::Center).areas(inner);
      f.render_widget(Line::from(dim(why)).centered(), mid);
    }

    // over the right border: the thumb alone
    let (last, _) = self.last();
    if last > 0 && self.page >= 3 {
      let mut state = ScrollbarState::new(last + 1).position(self.top);
      let bar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
        .begin_symbol(None)
        .end_symbol(None)
        .track_symbol(None)
        .thumb_symbol("┃")
        .style(BORDER)
        .thumb_style(TEXT);
      let rows = Rect { y: inner.y, height: inner.height, ..area };
      f.render_stateful_widget(bar, rows, &mut state);
    }
  }
}

impl Drop for Logs {
  fn drop(&mut self) {
    let _ = self.stream.shutdown(Shutdown::Both);
  }
}

/// A line of the stream for the screen in the colors it sets, from `style` on, and the style
/// after it. No byte of a program reaches the terminal as a sequence: a tab goes to spaces, any
/// other control character to `·`; what follows a `\r` writes over the line.
fn paint(line: &[u8], mut style: Style) -> (Line<'static>, Style) {
  let line = String::from_utf8_lossy(line);
  let mut chars = line.trim_end_matches(['\n', '\r']).chars().peekable();
  let (mut spans, mut now): (Vec<Span>, String) = (vec![], String::new());

  while let Some(c) = chars.next() {
    match c {
      '\x1b' => {
        let Some(args) = sequence(&mut chars) else { continue };
        spans.extend((!now.is_empty()).then(|| Span::styled(std::mem::take(&mut now), style)));
        style = sgr(&args, style);
      }
      '\r' => (spans, now) = (vec![], String::new()),
      '\t' => {
        let col = spans.iter().map(Span::width).sum::<usize>() + now.chars().count();
        now.extend(std::iter::repeat_n(' ', TAB - col % TAB));
      }
      x => now.push(if x.is_control() { '·' } else { x }),
    }
  }

  spans.extend((!now.is_empty()).then(|| Span::styled(now, style)));
  (Line::from(spans), style)
}

/// Takes the rest of a terminal's sequence after its ESC (ECMA-48): the arguments of one that
/// sets colors (SGR), nothing for any other, which is dropped.
fn sequence(chars: &mut Peekable<Chars>) -> Option<String> {
  match chars.next()? {
    // CSI: parameter bytes, then a final byte, `m` for colors
    '[' => {
      let mut args = String::new();
      loop {
        match chars.next()? {
          'm' => return Some(args),
          x @ '\x20'..='\x3f' => args.push(x),
          _ => return None,
        }
      }
    }
    // OSC: up to a BEL, or an ESC and its `\`
    ']' => {
      while let Some(x) = chars.next() {
        if x == '\x07' || x == '\x1b' && chars.next_if_eq(&'\\').is_some() {
          break;
        }
      }

      None
    }
    _ => None,
  }
}

/// `style` after an SGR sequence with `args`: the 16 colors of the text, bold and dim; the
/// background and the rest stay the terminal's.
fn sgr(args: &str, mut style: Style) -> Style {
  let mut args = args.split(';').map(|x| x.parse::<u8>().unwrap_or(0));
  while let Some(x) = args.next() {
    match x {
      0 => style = Style::new(),
      1 => style = style.add_modifier(Modifier::BOLD),
      2 => style = style.add_modifier(Modifier::DIM),
      22 => style = style.remove_modifier(Modifier::BOLD | Modifier::DIM),
      30..=37 => style = style.fg(ANSI[usize::from(x - 30)]),
      90..=97 => style = style.fg(ANSI[usize::from(x - 82)]),
      39 => style.fg = None,
      // a color of the 256 or of 24 bits: one of the first 16 is kept, its arguments are skipped
      38 | 48 => match args.next() {
        Some(5) => match args.next() {
          Some(n @ 0..16) if x == 38 => style = style.fg(ANSI[usize::from(n)]),
          _ => {}
        },
        Some(2) => _ = args.nth(2),
        _ => {}
      },
      _ => {}
    }
  }

  style
}

/// Columns a grapheme takes on screen, as ratatui measures them when it draws.
fn width(x: &str) -> usize {
  Span::raw(x).width()
}

/// `line` in rows of `room` columns, `most` of them at most: a word that doesn't fit goes to the
/// next row, a word longer than a row is cut where the row ends; an empty line is one empty row.
fn wrap(line: &Line<'static>, room: usize, most: usize) -> Vec<Vec<Span<'static>>> {
  // a wide character takes 2
  let room = room.max(2);
  let (mut rows, mut used) = (vec![vec![]], 0);
  'graphemes: for g in line.spans.iter().flat_map(|x| x.styled_graphemes(x.style)) {
    let n = width(g.symbol);
    // the word after the last space moves on, then the row is cut if it still doesn't fit; one
    // wider than a whole row stays on its own, cut by the screen
    while used + n > room && used > 0 {
      let row: &mut Vec<StyledGrapheme> = rows.last_mut().expect("a row");
      let at = row.iter().rposition(|x| x.symbol == " ").map_or(row.len(), |i| i + 1);
      let tail = row.split_off(at);
      if rows.len() == most {
        break 'graphemes;
      }

      used = tail.iter().map(|x| width(x.symbol)).sum();
      rows.push(tail);
    }

    used += n;
    rows.last_mut().expect("a row").push(g);
  }

  let spans = |row: Vec<StyledGrapheme>| {
    let mut out: Vec<Span<'static>> = vec![];
    for g in row {
      match out.last_mut() {
        Some(x) if x.style == g.style => x.content.to_mut().push_str(g.symbol),
        _ => out.push(Span::styled(g.symbol.to_string(), g.style)),
      }
    }

    out
  };

  rows.into_iter().map(spans).collect()
}

#[cfg(test)]
mod tests {
  use std::sync::atomic::Ordering;
  use std::time::{Duration, Instant};

  use ratatui::Terminal;
  use ratatui::backend::TestBackend;

  use super::super::docker::tests::{fake, json, recorded};
  use super::super::tests::{color_of, linked, press, screen, settle};
  use super::super::{Action, App, Msg};
  use super::*;

  /// A view of what a stream brought so far, with no Docker behind.
  fn logs(text: &[u8]) -> Logs {
    let (_tx, rx) = mpsc::sync_channel(1);
    let mut x = Logs::new("0a1b", "web", rx, UnixStream::pair().unwrap().0);
    x.feed(text);
    x
  }

  fn shown(x: &mut Logs, width: u16, height: u16) -> Vec<String> {
    let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
    term.draw(|f| x.draw(f, vec![dim("○ exited 3d")])).unwrap();
    let cells = &term.backend().buffer().content;
    let row = |x: &[ratatui::buffer::Cell]| x.iter().map(|x| x.symbol()).collect::<String>();
    cells.chunks(usize::from(width)).map(row).collect()
  }

  /// A line as its spans: the text and its color.
  fn painted(line: &[u8], style: Style) -> (Vec<(String, Style)>, Style) {
    let (line, after) = paint(line, style);
    (line.spans.iter().map(|x| (x.content.to_string(), x.style)).collect(), after)
  }

  /// Waits for the stream's thread: until Docker closed it, or `n` lines came.
  fn pump(x: &mut Logs, n: usize) {
    for _ in 0..500 {
      x.pump();
      if x.ended || x.failed.is_some() || n > 0 && x.lines.len() >= n {
        return;
      }

      thread::sleep(Duration::from_millis(10));
    }

    panic!("the logs did not come");
  }

  #[test]
  fn paints_the_colors_a_program_wrote() {
    let plain = Style::new();
    let fg = |x: Color| plain.fg(x);
    let one = |text: &str, style: Style| vec![(text.to_string(), style)];

    // a TTY's line as Docker recorded it: a color, its end, the line's `\r\r\n`
    let (spans, after) = painted(b"\x1b[32mnote\x1b[0m 7\r\r\n", plain);
    assert_eq!(spans, [("note".to_string(), fg(Color::Green)), (" 7".to_string(), plain)]);
    assert_eq!(after, plain);

    // a color carries on to the next lines until it ends
    let (spans, after) = painted(b"\x1b[1;33mwarn: disk\n", plain);
    assert_eq!(spans, one("warn: disk", fg(Color::Yellow).add_modifier(Modifier::BOLD)));
    let (spans, last) = painted(b"is full\x1b[m\n", after);
    assert_eq!((spans, last), (one("is full", after), plain));

    for (line, want) in [
      (&b"\x1b[91mbright"[..], fg(Color::LightRed)),
      (b"\x1b[2mfaint", plain.add_modifier(Modifier::DIM)),
      (b"\x1b[1m\x1b[22mnormal", plain.remove_modifier(Modifier::BOLD | Modifier::DIM)),
      (b"\x1b[34m\x1b[39mdefault", plain),
      (b"\x1b[38;5;2mof 256", fg(Color::Green)),
      (b"\x1b[38;5;14mof 256", fg(Color::LightCyan)),
      // colors the terminal's palette has no name for, and backgrounds, stay the terminal's
      (b"\x1b[38;5;208morange", plain),
      (b"\x1b[38;2;255;120;0;1mrgb", plain.add_modifier(Modifier::BOLD)),
      (b"\x1b[41;48;5;1;48;2;1;2;3mback", plain),
      (b"\x1b[4;7;35munderlined", fg(Color::Magenta)),
    ] {
      let (spans, _) = painted(line, plain);
      assert_eq!(spans.last().unwrap().1, want, "{}", String::from_utf8_lossy(line));
    }

    // no other sequence reaches the terminal: moves, titles, links, bells
    for (line, want) in [
      (&b"\x1b[2K\x1b[1A\x1b[?25ldone"[..], "done"),
      (b"\x1b]0;a title\x07text", "text"),
      (b"\x1b]8;;http://x\x1b\\link\x1b]8;;\x1b\\ here", "link here"),
      (b"\x1bMup\x1b", "up"),
      (b"bell\x07 and \x00", "bell· and ·"),
      (b"a\tb\tc", "a       b       c"),
      (b"12345678\tb", "12345678        b"),
      // what follows a `\r` writes over the line, as a progress bar does
      (b"10%\r50%\r100%", "100%"),
      (b"pulled\r\n", "pulled"),
      (b"caf\xc3\xa9 \xff", "café \u{fffd}"),
      (b"\n", ""),
    ] {
      let (spans, _) = painted(line, plain);
      let text: String = spans.iter().map(|x| x.0.as_str()).collect();
      assert_eq!(text.as_bytes(), want.as_bytes(), "{}", String::from_utf8_lossy(line));
    }
  }

  #[test]
  fn takes_lines_as_they_come() {
    let text = |x: &Logs| x.lines.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let mut x = logs(b"one\ntw");
    assert_eq!(text(&x), ["one", "tw"]);

    // the last line shows before its end comes, cut anywhere, a color too
    x.feed(b"o \x1b[3");
    x.feed(b"1mred");
    assert_eq!(text(&x), ["one", "two red"]);
    assert_eq!(x.lines[1].spans[1].style.fg, Some(Color::Red));
    x.feed(b"\nthree\n");
    assert_eq!(text(&x), ["one", "two red", "three"]);
    assert_eq!((x.lines[2].spans[0].style.fg, x.heights.len()), (Some(Color::Red), 3));

    // the oldest lines go past the most kept; the view stays on its line
    let mut x = logs(b"");
    let many: String = (0..KEEP + 50).map(|i| format!("line {i}\n")).collect();
    x.feed(many.as_bytes());
    (x.top, x.follow) = (500, false);
    x.feed(b"more\nand more\n");
    assert_eq!((x.lines.len(), x.lines[0].to_string().as_str(), x.top), (KEEP, "line 52", 498));
    assert_eq!(x.lines[498].to_string(), "line 550");

    // a frame takes what a channel holds and no more, so a fast stream leaves the keys their turn
    let (tx, rx) = mpsc::channel();
    let mut x = Logs::new("0a1b", "web", rx, UnixStream::pair().unwrap().0);
    (0..AHEAD + 5).for_each(|i| tx.send(Ok(format!("{i}\n").into_bytes())).unwrap());
    x.pump();
    assert_eq!(x.lines.len(), AHEAD);
    x.pump();
    assert_eq!(x.lines.len(), AHEAD + 5);

    // a line with no end is shown in pieces
    let mut x = logs(&vec![b'x'; LONG - 1]);
    x.feed(b"xx");
    x.feed(b"y\n");
    assert_eq!((x.lines.len(), x.lines[0].width(), x.lines[1].width()), (2, LONG + 1, 1));
  }

  #[test]
  fn follows_the_end_until_a_move() {
    let many: String = (1..=100).map(|i| format!("line {i}\n")).collect();
    let mut x = logs(many.as_bytes());
    let rows = shown(&mut x, 60, 12);
    assert!(
      rows[0].starts_with("── web · ○ exited 3d ──")
        && rows[0].ends_with(&format!("v{} ──", env!("CARGO_PKG_VERSION")))
    );
    assert!(rows[1].starts_with(" line 91 ") && rows[10].starts_with(" line 100 "), "{rows:#?}");
    assert!(
      rows[11].starts_with("── lines 91–100 of 100 ──") && rows[11].ends_with("── esc close ──")
    );
    assert!(rows.concat().contains('┃'));

    // new lines move the view while it is at the end
    x.feed(b"line 101\n");
    assert!(shown(&mut x, 60, 12)[10].starts_with(" line 101 "));

    // a move up stops it; the lines that come wait below
    assert!(!x.handle_key(KeyCode::Up) && !x.follow);
    x.feed(b"line 102\nline 103\n");
    let rows = shown(&mut x, 60, 12);
    assert!(rows[1].starts_with(" line 91 ") && rows[11].starts_with("── lines 91–100 of 103 ──"));
    for (key, top) in [
      (KeyCode::Char('k'), 90),
      (KeyCode::PageUp, 80),
      (KeyCode::PageDown, 90),
      (KeyCode::Char('j'), 91),
      (KeyCode::Char('g'), 1),
      (KeyCode::Up, 1),
      (KeyCode::Down, 2),
    ] {
      assert!(!x.handle_key(key));
      assert!(
        shown(&mut x, 60, 12)[1].starts_with(&format!(" line {top} ")) && !x.follow,
        "{key:?}"
      );
    }

    // `G`, or a move down to the end, follows again
    x.handle_key(KeyCode::Char('G'));
    x.feed(b"line 104\n");
    assert!(shown(&mut x, 60, 12)[10].starts_with(" line 104 ") && x.follow);
    x.scroll(-3);
    assert!(shown(&mut x, 60, 12)[10].starts_with(" line 101 ") && !x.follow);
    x.scroll(3);
    x.feed(b"line 105\n");
    assert!(shown(&mut x, 60, 12)[10].starts_with(" line 105 ") && x.follow);
    x.handle_key(KeyCode::PageDown);
    assert!(x.follow);

    // back to the list
    for key in [KeyCode::Esc, KeyCode::Left, KeyCode::Char('h')] {
      assert!(x.handle_key(key), "{key:?}");
    }

    for key in
      [KeyCode::Right, KeyCode::Enter, KeyCode::Char('d'), KeyCode::Char(' '), KeyCode::Char('?')]
    {
      assert!(!x.handle_key(key), "{key:?}");
    }
  }

  #[test]
  fn wraps_a_line_wider_than_the_screen() {
    let mut x =
      logs(b"short\n\x1b[31mGET /orders/1 200 took a long while to answer\x1b[0m\nlast\n");
    let rows = shown(&mut x, 24, 8);
    let want = [" short", " GET /orders/1 200", " took a long while to", " answer", " last"];
    for (i, line) in want.iter().enumerate() {
      assert_eq!(rows[1 + i].trim_end(), *line);
    }

    assert_eq!(rows[7], "─────────── esc close ──");
    assert!(shown(&mut x, 34, 8)[7].starts_with("── lines 1–3 of 3 ──"));
    assert_eq!(x.lines[1].spans[0].style.fg, Some(Color::Red));

    // rows scroll one by one into a wrapped line; the end stays at the bottom
    let rows = shown(&mut x, 24, 4);
    assert!(rows[1].starts_with(" answer ") && rows[2].starts_with(" last "), "{rows:#?}");
    x.handle_key(KeyCode::Up);
    let rows = shown(&mut x, 24, 4);
    assert!(
      rows[1].starts_with(" took a long while to") && rows[2].starts_with(" answer "),
      "{rows:#?}"
    );
    x.handle_key(KeyCode::Char('g'));
    assert!(shown(&mut x, 24, 4)[1].starts_with(" short "));

    // tiny and empty, nothing breaks
    for (w, h) in [(1, 1), (3, 2), (8, 3)] {
      shown(&mut x, w, h);
      x.scroll(-1);
    }

    let mut none = logs(b"");
    let rows = shown(&mut none, 40, 7);
    assert!(rows[3].trim() == "no logs yet" && rows[6].starts_with("── no lines ──"), "{rows:#?}");
    none.ended = true;
    none.scroll(5);
    assert_eq!(shown(&mut none, 40, 7)[3].trim(), "no logs");
  }

  #[test]
  fn reads_both_of_dockers_streams() {
    let f = fake(recorded());

    // a TTY's raw stream, with the colors it wrote
    let mut tty = Logs::open(&f.docker, "tty", "notes").unwrap();
    pump(&mut tty, 0);
    let rows = shown(&mut tty, 60, 14);
    assert_eq!((rows[1].trim_end(), rows[11].trim_end()), (" note 1", " note 11"));
    assert!(rows[13].starts_with("── lines 1–11 of 11 ──") && tty.ended);
    assert_eq!(tty.lines[0].spans[0].style.fg, Some(Color::Green));

    // stdout and stderr in frames, in the order they came
    let mut api = Logs::open(&f.docker, "0a1b", "shop-api-1").unwrap();
    pump(&mut api, 0);
    let text: Vec<String> = api.lines.iter().map(|x| x.to_string()).collect();
    assert!(
      text.len() >= 10
        && text[0].starts_with("GET /orders/")
        && text[1].starts_with("warn slow query "),
      "{text:?}"
    );
    assert!(text.iter().all(|x| x.is_ascii() && !x.contains('\0')));
    assert_eq!(f.asked()[1], "GET /containers/0a1b/logs?stdout=1&stderr=1&follow=1&tail=1000");

    // Docker's refusal, in its words
    let f =
      fake(vec![("GET /", json("404 Not Found", r#"{"message":"No such container: gone"}"#))]);
    let mut gone = Logs::open(&f.docker, "gone", "gone").unwrap();
    pump(&mut gone, 0);
    let low = shown(&mut gone, 80, 6).remove(5);
    assert!(low.starts_with("── Cannot read the logs: No such container: gone ──"), "{low}");

    // and not asked for again at every key and every change, as logs that ended are
    for _ in 0..500 {
      gone.pump();
      if gone.ended {
        break;
      }

      thread::sleep(Duration::from_millis(10));
    }

    assert!(gone.ended && gone.follow && !gone.waits());
  }

  #[test]
  fn shuts_its_connection_when_the_stream_ends() {
    let (ours, mut theirs) = UnixStream::pair().unwrap();
    let (tx, rx) = mpsc::sync_channel(1);
    let mut x = Logs::new("0a1b", "web", rx, ours);
    theirs.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
    x.pump();
    assert!(!x.ended && theirs.read(&mut [0; 1]).is_err());

    // the container stopped and the view stays open: nothing of it holds Docker, or the VM
    // would never sleep under it
    drop(tx);
    x.pump();
    assert!(x.ended);
    assert_eq!(theirs.read(&mut [0; 1]).unwrap(), 0);
  }

  #[test]
  fn opens_over_the_tabs_and_closes_its_stream() {
    let t = Instant::now();
    let (mut a, f) = linked(recorded(), t);
    f.wait_open(1);

    // `→` on a container: its logs over the screen, on a connection of their own
    press(&mut a, &[KeyCode::Down, KeyCode::Right]);
    assert!(a.logs.is_some());
    f.wait_open(2);
    settle(&mut a, t, |a| a.logs.as_ref().is_some_and(|x| x.lines.len() >= 10));
    let rows = screen(&mut a, 100);
    assert!(rows[0].starts_with("── shop-api-1 · ● up now ──"), "{}", rows[0]);
    assert!(rows[1].starts_with(" GET /orders/") && rows[23].ends_with("── esc close ──"));
    assert_eq!(color_of(&mut a, "shop-api-1", "●"), Color::Green);

    // its keys move in it; the tabs' keys wait, `q` quits
    assert_eq!(
      press(
        &mut a,
        &[KeyCode::Char('2'), KeyCode::Char('d'), KeyCode::Char(' '), KeyCode::Char('?')]
      ),
      Action::None
    );
    assert!(a.logs.is_some() && a.confirm.is_none() && !a.help);
    assert_eq!(press(&mut a, &[KeyCode::Char('q')]), Action::Quit);

    // closed, its connection is: only the events hold Docker
    for close in [KeyCode::Esc, KeyCode::Left, KeyCode::Char('h'), KeyCode::Char('р')] {
      press(&mut a, &[close]);
      assert!(a.logs.is_none(), "{close:?}");
      f.wait_open(1);
      press(&mut a, &[KeyCode::Char('l')]);
      f.wait_open(2);
    }

    // its container removed meanwhile: the title says so
    let api = a.logs.as_ref().unwrap().id.clone();
    a.containers.retain(|x| x.id != api);
    assert!(screen(&mut a, 100)[0].starts_with("── shop-api-1 · removed ──"));
    press(&mut a, &[KeyCode::Esc]);

    // a project has none, nor the other tabs
    press(
      &mut a,
      &[KeyCode::Char('g'), KeyCode::Right, KeyCode::Enter, KeyCode::Char('2'), KeyCode::Right],
    );
    assert!(a.logs.is_none());
  }

  #[test]
  fn reads_on_when_the_container_runs_again() {
    let t = Instant::now();
    let (mut a, f) = linked(recorded(), t);
    f.hold.store(false, Ordering::SeqCst);
    press(&mut a, &[KeyCode::Down, KeyCode::Right]);
    settle(&mut a, t, |a| a.logs.as_ref().is_some_and(|x| x.ended));
    let asked = |f: &super::super::docker::tests::Fake| {
      f.asked().iter().filter(|x| x.contains("/logs?")).count()
    };
    assert_eq!(asked(&f), 1);

    // the stream ended with the container; the lists say it runs: the logs open again
    let lists = || (a.containers.clone(), a.images.clone(), a.volumes.clone());
    let (mut containers, images, volumes) = lists();
    containers.iter_mut().for_each(|x| x.state = "exited".into());
    a.take(Msg::Lists(Ok((containers, images, volumes))), t);
    assert_eq!(asked(&f), 1);
    let (mut containers, images, volumes) =
      (a.containers.clone(), a.images.clone(), a.volumes.clone());
    containers.iter_mut().for_each(|x| x.state = "running".into());
    a.take(Msg::Lists(Ok((containers, images, volumes))), t);
    settle(&mut a, t, |a| a.logs.as_ref().is_some_and(|x| x.ended && !x.lines.is_empty()));
    assert_eq!(asked(&f), 2);

    // one who reads above the end keeps the place, whatever the container does meanwhile
    press(&mut a, &[KeyCode::Up, KeyCode::Up]);
    let place = |a: &App| a.logs.as_ref().map(|x| (x.follow, x.top, x.lines.len()));
    let before = place(&a);
    let same = (a.containers.clone(), a.images.clone(), a.volumes.clone());
    a.take(Msg::Lists(Ok(same)), t);
    assert_eq!((asked(&f), place(&a)), (2, before));
    assert_eq!(before.map(|x| x.0), Some(false));

    // and reads on with `G`
    press(&mut a, &[KeyCode::Char('G')]);
    settle(&mut a, t, |a| a.logs.as_ref().is_some_and(|x| x.ended && !x.lines.is_empty()));
    assert_eq!(asked(&f), 3);
  }
}
