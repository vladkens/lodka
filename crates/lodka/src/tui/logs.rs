// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! A container's logs over the screen: the last lines at once, new ones following while the view
//! is at the end, older ones read as the view nears the first one it has; text picked with the
//! pointer is copied; the colors a program wrote are kept in the terminal's own palette. The
//! view, its keys and its wrapping are those of the file viewer of vladkens/dudl (MIT License),
//! https://github.com/vladkens/dudl/blob/main/src/view.rs.

use std::collections::VecDeque;
use std::io::{self, Read};
use std::iter::Peekable;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::str::Chars;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;

use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, MouseEventKind};
use ratatui::layout::{Constraint, Flex, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, StyledGrapheme};
use ratatui::widgets::{Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState};

use super::docker::{self, Docker, Entries, Entry, Stamp};
use super::theme::{BORDER, SELECTED, TEXT, dim, faint, text, warn};
use super::widgets::{fit, hints, left, right, rule, shorten_end};

/// Lines asked of Docker when the logs open.
const TAIL: usize = 1000;
/// The most lines kept while the view follows the end, and while one reads above it.
const KEEP: usize = 10_000;
const MOST: usize = 100_000;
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

/// A place in the text: the line, and the character in it.
type Pos = (usize, usize);

/// What the stream's thread sends.
enum Got {
  /// The last lines Docker had when the logs opened, at once, and whether they are all it has.
  Tail(Vec<Entry>, bool),
  /// The lines that came since.
  New(Vec<Entry>),
  /// The stream is not after what the view has: it starts anew from what comes next.
  Anew,
  /// Why Docker gave none.
  Failed(String),
}

/// The lines before the first one held.
enum Older {
  /// Docker may have some: they are asked for when the view nears the first line.
  Maybe,
  /// Asked for: the lines, and whether Docker has none before them; or why it gave none.
  Asked(Receiver<Result<(Vec<Entry>, bool), String>>),
  /// The read failed: it is tried again when the view moves.
  Failed,
  /// Docker has none.
  None,
}

/// The time of the last entry taken, and how many entries came with it: Docker gives the
/// pieces of a line longer than its buffer the time of the first.
type Seen = (Stamp, usize);

/// What was seen, after the entries of `new`.
fn after(was: Option<Seen>, new: &[Entry]) -> Option<Seen> {
  new.iter().filter_map(|x| x.0).fold(was, |was, at| match was {
    Some((t, n)) if t == at => Some((t, n + 1)),
    _ => Some((at, 1)),
  })
}

/// Where a stream goes on from what the view has. Docker starts one with the last lines again,
/// `TAIL` at most: the view has those up to the entries taken at its last time.
enum Join {
  /// What the view saw last, the entries so far, and how many of them have a time.
  Looking(Seen, Vec<Entry>, usize),
  /// The first of its entries came: so many more with that time the view has, and what comes
  /// of them without a time.
  Found(Stamp, usize),
  /// Every entry is new.
  Live,
}

impl Join {
  fn new(seen: Option<Seen>) -> Join {
    seen.map_or(Join::Live, |x| Join::Looking(x, vec![], 0))
  }

  /// The entries of `new` for the view, and whether it is to start anew from them: the stream
  /// went past the view's last time without its entry, so lines came in between that the view
  /// doesn't have, or the log is not in the order of its times (a clock set back).
  fn take(&mut self, new: Vec<Entry>) -> (bool, Vec<Entry>) {
    let (mut anew, mut out) = (false, vec![]);
    for x in new {
      let Join::Looking((seen, had), kept, n) = &mut *self else {
        let rest = match self {
          Join::Found(..) if x.0.is_none() => true,
          Join::Found(seen, left) if *left > 0 && x.0 == Some(*seen) => {
            *left -= 1;
            true
          }
          _ => false,
        };

        if !rest {
          *self = Join::Live;
          out.push(x);
        }

        continue;
      };

      if x.0 == Some(*seen) {
        *self = Join::Found(*seen, *had - 1);
        continue;
      }

      *n += usize::from(x.0.is_some());
      let past = x.0.is_some_and(|at| at > *seen) || *n >= TAIL;
      kept.push(x);
      if past {
        (anew, out) = (true, std::mem::take(kept));
        *self = Join::Live;
      }
    }

    (anew, out)
  }
}

/// A line of the logs.
struct Held {
  line: Line<'static>,
  /// When Docker took its start.
  at: Stamp,
  /// Rows it takes at the view's width; 0 when not measured yet.
  height: usize,
}

/// Lines put together from the entries Docker sent.
#[derive(Default)]
struct Text {
  rows: VecDeque<Held>,
  /// The bytes of the last line while its end hasn't come: it shows as far as it is.
  part: Vec<u8>,
  /// The colors a program set carry on to its next lines: those at the start of `part`.
  style: Style,
}

impl Text {
  /// Adds an entry: each line ends at its `\n`, the last one shows before its end comes.
  fn feed(&mut self, (at, data): &Entry) {
    for piece in data.split_inclusive(|x| *x == b'\n') {
      let open = !self.part.is_empty();
      self.part.extend_from_slice(piece);
      let whole = piece.ends_with(b"\n") || self.part.len() >= LONG;
      let (line, style) = paint(&self.part, self.style);

      // the line takes the place of its start, and keeps its time
      let last = self.rows.back().map(|x| x.at);
      if open {
        self.rows.pop_back();
      }

      let at = if open { last } else { at.or(last) }.unwrap_or_default();
      self.rows.push_back(Held { line, at, height: 0 });
      if whole {
        self.part.clear();
        self.style = style;
      }
    }
  }
}

pub struct Logs {
  pub id: String,
  pub name: String,
  docker: Docker,
  /// What the stream's thread read.
  rx: Receiver<Got>,
  /// The stream's connection, shut when it ends or the view closes: an open one keeps the VM
  /// awake.
  stream: UnixStream,
  /// Docker closed the stream: the container stopped, or was stopped all along.
  ended: bool,
  failed: Option<String>,
  /// The last lines came: before them there is nothing to show yet.
  read: bool,
  text: Text,
  /// What a stream goes on after.
  seen: Option<Seen>,
  older: Older,
  /// The width the lines' rows are counted at.
  wide: usize,
  /// The first line on screen, from its row `sub` when it wraps.
  top: usize,
  sub: usize,
  /// Rows on screen and columns for a line, in the last frame, and where they are.
  page: usize,
  room: usize,
  area: Rect,
  /// The view stays at the end as lines come.
  follow: bool,
  /// `g` was the last move: the view goes on to the first line as the older ones come.
  home: bool,
  /// Where the pointer's button went down, while it is held, and where the pointer is.
  held: Option<Pos>,
  pointer: Position,
  /// The text picked with the pointer: from one place to another, both in it.
  picked: Option<(Pos, Pos)>,
}

/// The last `tail` entries Docker has of the logs of container `id`.
fn last(d: &Docker, id: &str, tail: usize) -> io::Result<Vec<Entry>> {
  let (mut body, framed) = docker::logs(d.dial()?, id, tail, false)?;
  let mut data = vec![];
  body.read_to_end(&mut data)?;
  Ok(Entries::new(framed).push(&data))
}

/// Whether `got` are all the entries Docker has, asked for `tail`: clearly fewer came. A raw
/// stream's count may be a few short of Docker's, where a line had no end when its program quit.
fn all(got: &[Entry], tail: usize) -> bool {
  let n = got.iter().filter(|x| x.0.is_some()).count();
  n + n / 8 < tail
}

/// Reads the logs of container `id` on a thread, so a VM that wakes for them keeps the keys
/// live: the last lines Docker has, at once, unless the view has the lines up to `seen`; then
/// the new ones on `s` as they come.
fn read(d: Docker, s: UnixStream, id: String, mut seen: Option<Seen>) -> Receiver<Got> {
  let (tx, rx) = mpsc::sync_channel(AHEAD);
  thread::spawn(move || {
    if seen.is_none() {
      let tail = match last(&d, &id, TAIL) {
        Ok(x) => x,
        Err(e) => return drop(tx.send(Got::Failed(e.to_string()))),
      };

      seen = after(None, &tail);
      let whole = all(&tail, TAIL);
      if tx.send(Got::Tail(tail, whole)).is_err() {
        return;
      }
    }

    let (mut body, framed) = match docker::logs(s, &id, TAIL, true) {
      Ok(x) => x,
      Err(e) => return drop(tx.send(Got::Failed(e.to_string()))),
    };

    let (mut entries, mut buf) = (Entries::new(framed), vec![0; 16 << 10]);
    let mut join = Join::new(seen);
    while let Ok(n @ 1..) = body.read(&mut buf) {
      let (anew, new) = join.take(entries.push(&buf[..n]));
      if anew && tx.send(Got::Anew).is_err() {
        return;
      }

      if !new.is_empty() && tx.send(Got::New(new)).is_err() {
        return;
      }
    }
  });

  rx
}

/// Reads the entries before the one taken at `first`, on a thread. Docker counts `tail` from
/// the end of the log, which grows meanwhile: an answer with nothing older is asked for again,
/// twice as long.
fn before(d: Docker, id: String, first: Stamp, mut tail: usize) -> Older {
  let (tx, rx) = mpsc::sync_channel(1);
  thread::spawn(move || {
    let got = loop {
      let mut got = match last(&d, &id, tail) {
        Ok(x) => x,
        Err(e) => break Err(e.to_string()),
      };

      let whole = all(&got, tail);
      match got.iter().position(|x| x.0.is_some_and(|at| at >= first)) {
        Some(0) if !whole && tail < 8 * MOST => tail *= 2,
        // with nothing older in so long an answer, there is no use in asking again
        Some(n) => {
          got.truncate(n);
          break Ok((got, whole || n == 0));
        }
        // the first line is not in the log any more: nothing there is before it
        None => break Ok((vec![], true)),
      }
    };

    let _ = tx.send(got);
  });

  Older::Asked(rx)
}

impl Logs {
  /// Opens the logs of container `id`.
  pub fn open(d: &Docker, id: &str, name: &str) -> io::Result<Logs> {
    let s = d.dial()?;
    let stream = s.try_clone()?;
    let rx = read(d.clone(), s, id.to_string(), None);
    Ok(Logs::new(d, id, name, rx, stream))
  }

  fn new(d: &Docker, id: &str, name: &str, rx: Receiver<Got>, stream: UnixStream) -> Logs {
    Logs {
      id: id.into(),
      name: name.into(),
      docker: d.clone(),
      rx,
      stream,
      ended: false,
      failed: None,
      read: false,
      text: Text::default(),
      seen: None,
      older: Older::Maybe,
      wide: 0,
      top: 0,
      sub: 0,
      page: 1,
      room: 80,
      area: Rect::default(),
      follow: true,
      home: false,
      held: None,
      pointer: Position::default(),
      picked: None,
    }
  }

  /// Whether the view is at the end of a stream Docker closed, to read on from when its
  /// container runs again. Not above the end, where one reads and keeps the place; not after a
  /// stream Docker refused, which it would refuse again.
  pub fn waits(&self) -> bool {
    self.ended && self.follow && self.failed.is_none()
  }

  /// Reads on after the last line held, on a stream of its own again.
  pub fn resume(&mut self) -> io::Result<()> {
    let s = self.docker.dial()?;
    self.stream = s.try_clone()?;
    let rx = read(self.docker.clone(), s, self.id.clone(), self.seen);
    (self.rx, self.ended) = (rx, false);
    Ok(())
  }

  /// Takes what the threads brought since the last frame, of the stream `AHEAD` chunks at most:
  /// a container that writes faster than the UI reads waits for it, the keys don't.
  pub fn pump(&mut self) {
    for _ in 0..AHEAD {
      match self.rx.try_recv() {
        Ok(Got::Tail(x, whole)) => {
          (self.read, self.older) = (true, if whole { Older::None } else { Older::Maybe });
          self.take(&x);
        }
        Ok(Got::New(x)) => self.take(&x),
        Ok(Got::Anew) => self.anew(),
        Ok(Got::Failed(e)) => self.failed = Some(e),
        Err(TryRecvError::Empty) => break,
        Err(TryRecvError::Disconnected) => {
          // Docker keeps a connection after its answer ended, and the view may stay for long
          let _ = self.stream.shutdown(Shutdown::Both);
          self.ended = true;
          break;
        }
      }
    }

    self.reach();
    // held past the top or the bottom, the pointer keeps the rows moving
    if self.pointer.y < self.area.y || self.pointer.y >= self.area.bottom() {
      self.pull();
    }
  }

  /// Starts anew from what the stream brings next: no line held, the view at the end.
  fn anew(&mut self) {
    (self.text, self.seen, self.older) = (Text::default(), None, Older::Maybe);
    (self.top, self.sub, self.follow) = (0, 0, true);
    (self.held, self.picked) = (None, None);
  }

  /// Adds what the stream brought. The oldest lines go past the most kept: fewer while the view
  /// follows the end, where nobody reads them.
  fn take(&mut self, new: &[Entry]) {
    new.iter().for_each(|x| self.text.feed(x));
    self.seen = after(self.seen, new);
    let most = if self.follow && self.held.is_none() { KEEP } else { MOST };
    let n = self.text.rows.len().saturating_sub(most);
    if n > 0 {
      self.text.rows.drain(..n);
      self.shift(-(n as isize));
      self.older = Older::Maybe;
    }
  }

  /// The lines before the first one held: takes those a thread read, and asks for more when
  /// the view is within two pages of the first line. Twice as many lines as are held are asked
  /// for, so a long way back takes few asks.
  fn reach(&mut self) {
    if let Older::Asked(rx) = &self.older {
      match rx.try_recv() {
        Ok(Ok((old, whole))) => {
          self.older = if whole { Older::None } else { Older::Maybe };
          let mut text = Text::default();
          old.iter().for_each(|x| text.feed(x));
          let n = text.rows.len();
          text.rows.into_iter().rev().for_each(|x| self.text.rows.push_front(x));
          self.shift(n as isize);
          if self.home {
            (self.top, self.sub) = (0, 0);
          }
        }
        Err(TryRecvError::Empty) => {}
        // not the stream's failure: the logs read on, and their place stays
        Ok(Err(_)) | Err(TryRecvError::Disconnected) => self.older = Older::Failed,
      }
    }

    self.settle();
    let held = self.text.rows.len();
    let Some(first) = self.text.rows.front().map(|x| x.at) else { return };
    let wanted = matches!(self.older, Older::Maybe) && self.failed.is_none() && held < MOST;
    if wanted && self.top < 2 * self.page {
      let tail = held + held.max(TAIL).min(MOST - held);
      self.older = before(self.docker.clone(), self.id.clone(), first, tail);
    }
  }

  /// The lines are `by` further in the list: older ones came before them, or the oldest went.
  /// The view and what is picked stay on their lines.
  fn shift(&mut self, by: isize) {
    let gone = |x: Pos| (x.0 as isize) < -by;
    let moved = |x: Pos| if gone(x) { (0, 0) } else { (x.0.saturating_add_signed(by), x.1) };
    (self.top, self.sub) = if gone((self.top, 0)) { (0, 0) } else { moved((self.top, self.sub)) };
    self.held = self.held.map(moved);
    self.picked = self.picked.filter(|x| !gone(x.0.max(x.1))).map(|x| (moved(x.0), moved(x.1)));
  }

  /// The view moves: it is not on its way to the first line any more, and a read of older
  /// lines that failed may be tried again.
  fn moved(&mut self) {
    self.home = false;
    if let Older::Failed = self.older {
      self.older = Older::Maybe;
    }
  }

  /// The pointer's button is up, or its release went elsewhere: to a window over the logs.
  pub fn let_go(&mut self) {
    self.held = None;
  }

  /// Moves through the logs on a key; `true` when the key goes back to the list.
  pub fn handle_key(&mut self, code: KeyCode) -> bool {
    let page = self.page.max(1) as isize;
    self.moved();
    self.let_go();
    match code {
      // what is picked goes first
      KeyCode::Esc if self.picked.take().is_some() => {}
      KeyCode::Esc | KeyCode::Left | KeyCode::Char('h') => return true,
      KeyCode::Up | KeyCode::Char('k') => self.scroll(-1),
      KeyCode::Down | KeyCode::Char('j') => self.scroll(1),
      KeyCode::PageUp => self.scroll(-page),
      KeyCode::PageDown => self.scroll(page),
      KeyCode::Char('g') => {
        (self.top, self.sub, self.follow) = (0, 0, self.last() == (0, 0));
        self.home = true;
      }
      KeyCode::Char('G') => self.follow = true,
      _ => {}
    }

    false
  }

  /// The pointer picks text: from where its button goes down to where it moves held. When the
  /// button is let go, the text picked, to copy.
  pub fn point(&mut self, kind: MouseEventKind, at: Position) -> Option<String> {
    self.pointer = at;
    match kind {
      MouseEventKind::Down(_) => (self.held, self.picked) = (Some(self.place(at)), None),
      MouseEventKind::Drag(_) => self.pull(),
      // only after a press here: a release may be the end of a click on a window
      MouseEventKind::Up(_) => {
        return self.held.take().map(|_| self.chosen()).filter(|x| !x.is_empty());
      }
      _ => {}
    }

    None
  }

  /// Takes what is picked up to the pointer; one past the top or the bottom scrolls a row.
  fn pull(&mut self) {
    let Some(from) = self.held else { return };
    if self.pointer.y < self.area.y {
      self.scroll(-1);
    } else if self.pointer.y >= self.area.bottom() {
      self.scroll(1);
    }

    self.picked = Some((from, self.place(self.pointer)));
  }

  /// The place in the text under the pointer at `at`: past the end of a row its end, above the
  /// rows the start of the first one, under them the end of the last.
  fn place(&self, at: Position) -> Pos {
    let rows = self.screen().0;
    let y = usize::from(at.y.saturating_sub(self.area.y));
    let Some(((line, from), row)) = rows.get(y).or(rows.last()) else { return (0, 0) };
    let x = match () {
      _ if at.y < self.area.y => 0,
      _ if y >= rows.len() => usize::MAX,
      _ => usize::from(at.x.saturating_sub(self.area.x)),
    };

    // the characters that end before the pointer's column
    let mut used = 0;
    let passed = |g: &StyledGrapheme| {
      used += width(g.symbol);
      used <= x
    };

    // past the end of a row its line goes on from, the row's last character: the place after
    // it is the first of the next row
    let n = graphemes(row).take_while(passed).count();
    let whole = graphemes(&self.text.rows[*line].line.spans).count();
    let over = n > 0 && n == graphemes(row).count() && from + n < whole;
    (*line, from + n - usize::from(over))
  }

  /// The text picked, in the lines the program wrote, not the rows they wrap to.
  fn chosen(&self) -> String {
    let Some((a, b)) = self.picked else { return String::new() };
    let (from, to) = (a.min(b), a.max(b));
    let lines = (from.0..=to.0).filter_map(|i| {
      let skip = if i == from.0 { from.1 } else { 0 };
      let most = if i == to.0 { (to.1 + 1).saturating_sub(skip) } else { usize::MAX };
      let line = &self.text.rows.get(i)?.line;
      Some(graphemes(&line.spans).skip(skip).take(most).map(|g| g.symbol).collect::<String>())
    });

    lines.collect::<Vec<_>>().join("\n")
  }

  /// Moves by `by` rows on screen: into a wrapped line, then on to the next. A move up stops
  /// following, one to the end follows again.
  pub fn scroll(&mut self, by: isize) {
    self.moved();
    self.settle();
    let mut n = if self.text.rows.is_empty() { 0 } else { by.unsigned_abs() };
    while n > 0 {
      if by > 0 {
        let step = n.min(self.height(self.top) - 1 - self.sub);
        (self.sub, n) = (self.sub + step, n - step);
        if n == 0 || self.top + 1 >= self.text.rows.len() {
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
      self.text.rows.iter_mut().for_each(|x| x.height = 0);
      self.wide = self.room;
    }

    if self.text.rows[i].height == 0 {
      self.text.rows[i].height = wrap(&self.text.rows[i].line, self.room, usize::MAX).len();
    }

    self.text.rows[i].height
  }

  /// Where the screen starts with the end of the logs at its bottom.
  fn last(&mut self) -> (usize, usize) {
    let mut rows = 0;
    for i in (0..self.text.rows.len()).rev() {
      let n = self.height(i);
      if rows + n >= self.page {
        return (i, rows + n - self.page);
      }

      rows += n;
    }

    (0, 0)
  }

  fn clamp(&mut self) {
    if self.text.rows.is_empty() {
      (self.top, self.sub) = (0, 0);
      return;
    }

    self.top = self.top.min(self.text.rows.len() - 1);
    self.sub = self.sub.min(self.height(self.top) - 1);
    (self.top, self.sub) = (self.top, self.sub).min(self.last());
  }

  /// Puts the view where it is to be: at the end while it follows, but not under a pointer
  /// that picks text.
  fn settle(&mut self) {
    match self.follow && self.held.is_none() {
      true => (self.top, self.sub) = self.last(),
      false => self.clamp(),
    }
  }

  /// The rows from row `sub` of line `top` on, a page at most, each with where it starts in
  /// the text; and the line after the last.
  fn screen(&self) -> (Vec<(Pos, Vec<Span<'static>>)>, usize) {
    let (mut out, mut i) = (vec![], self.top);
    while out.len() < self.page && i < self.text.rows.len() {
      let skip = if i == self.top { self.sub } else { 0 };
      let rows = wrap(&self.text.rows[i].line, self.room, skip + self.page - out.len());
      let mut from = 0;
      for (n, row) in rows.into_iter().enumerate() {
        let chars = graphemes(&row).count();
        if n >= skip {
          out.push(((i, from), row));
        }

        from += chars;
      }

      i += 1;
    }

    (out, i)
  }

  /// Draws the logs with the container's `state` after its name; `said` takes the place of
  /// where the view is.
  pub fn draw(&mut self, f: &mut Frame, state: Vec<Span<'static>>, said: &Span<'static>) {
    let area = f.area();
    let full = usize::from(area.width);
    let block = rule();
    let inner = block.inner(area);
    self.page = usize::from(inner.height).max(1);
    self.room = usize::from(inner.width);
    self.area = inner;
    self.settle();
    let (rows, end) = self.screen();

    // as the tabs: the name left with its state, `lodka vX` right; the version gives way first
    let version = format!("{} v{}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
    let taken = 11 + state.iter().map(Span::width).sum::<usize>();
    let need = taken + self.name.chars().count() + version.len();
    let version = if need <= full { version } else { String::new() };
    let name = shorten_end(&self.name, full.saturating_sub(taken + version.len()));
    let mut title = vec![text(name), dim(" · ")];
    title.extend(state);

    // the lines are counted from the first one held: Docker doesn't say how many it has
    let more = if matches!(self.older, Older::None) { "" } else { "+" };
    let at = match (&self.failed, self.text.rows.len()) {
      (Some(e), _) => warn(format!("Cannot read the logs: {e}")),
      _ if !said.content.is_empty() => said.clone(),
      (None, 0) if !self.read => Span::default(),
      (None, 0) => faint("no lines"),
      (None, n) => faint(format!("lines {}–{end} of {n}{more}", self.top + 1)),
    };

    // narrow, the keys but the last give way to where the view is, then that to the last key
    let mut keys = match (self.picked, self.follow) {
      (Some(_), _) => vec![("esc", "unselect")],
      (None, true) => vec![("drag", "select"), ("esc", "close")],
      (None, false) => vec![("drag", "select"), ("G", "end"), ("esc", "close")],
    };

    let room = |keys: &[(&'static str, &'static str)]| {
      full.saturating_sub(9 + hints(keys).iter().map(Span::width).sum::<usize>())
    };

    while keys.len() > 1 && room(&keys) < at.width().max(8) {
      keys.remove(0);
    }

    let low = room(&keys);
    let mut block = block.title(left(title)).title_bottom(right(hints(&keys)));
    if low >= 8 && !at.content.is_empty() {
      block = block.title_bottom(left(fit(vec![at], low)));
    }

    if !version.is_empty() {
      block = block.title(right(vec![text(version)]));
    }

    f.render_widget(block, area);
    let lines: Vec<Line> = rows.iter().map(|x| Line::from(x.1.clone())).collect();
    f.render_widget(Paragraph::new(lines), inner);
    if self.text.rows.is_empty() && self.failed.is_none() {
      let why = match (self.read, self.ended) {
        (false, _) => "reading…",
        (true, true) => "no logs",
        (true, false) => "no logs yet",
      };

      let [mid] = Layout::vertical([Constraint::Length(1)]).flex(Flex::Center).areas(inner);
      f.render_widget(Line::from(dim(why)).centered(), mid);
    }

    // what is picked: the columns of its characters in each row
    let picked = self.picked.map(|(a, b)| a.min(b)..=a.max(b));
    for (y, ((line, start), row)) in rows.iter().enumerate() {
      let Some(picked) = &picked else { break };
      let (mut x, mut cols) = (0, None::<(usize, usize)>);
      for (i, g) in graphemes(row).enumerate() {
        let w = width(g.symbol);
        if picked.contains(&(*line, start + i)) {
          cols = Some((cols.map_or(x, |c| c.0), x + w));
        }

        x += w;
      }

      if let Some((a, b)) = cols {
        let at = Rect::new(inner.x + a as u16, inner.y + y as u16, (b - a) as u16, 1);
        f.buffer_mut().set_style(at.intersection(inner), SELECTED);
      }
    }

    // over the right border: the thumb alone, in the lines held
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

/// The characters of `spans`, as ratatui draws them.
fn graphemes<'a>(spans: &'a [Span<'static>]) -> impl Iterator<Item = StyledGrapheme<'a>> {
  spans.iter().flat_map(|x| x.styled_graphemes(x.style))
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
  use std::path::PathBuf;
  use std::sync::atomic::Ordering;
  use std::time::{Duration, Instant};

  use ratatui::Terminal;
  use ratatui::backend::TestBackend;
  use ratatui::buffer::Buffer;
  use ratatui::crossterm::event::MouseButton;

  use super::super::docker::tests::{Fake, fake, json, logged, recorded};
  use super::super::tests::{cell_of, click, color_of, linked, press, screen, settle};
  use super::super::{Action, App, Msg};
  use super::*;

  const DOWN: MouseEventKind = MouseEventKind::Down(MouseButton::Left);
  const DRAG: MouseEventKind = MouseEventKind::Drag(MouseButton::Left);
  const UP: MouseEventKind = MouseEventKind::Up(MouseButton::Left);

  /// A view on `rx` with no Docker behind, its last lines read.
  fn view(rx: Receiver<Got>) -> Logs {
    let d = Docker::new(PathBuf::from("/nowhere"));
    let mut x = Logs::new(&d, "0a1b", "web", rx, UnixStream::pair().unwrap().0);
    (x.read, x.older) = (true, Older::None);
    x
  }

  /// A view of what a stream brought so far.
  fn logs(text: &[u8]) -> Logs {
    let mut x = view(mpsc::sync_channel(1).1);
    feed(&mut x, text);
    x
  }

  fn feed(x: &mut Logs, text: &[u8]) {
    x.take(&[(None, text.to_vec())]);
  }

  fn text(x: &Logs) -> Vec<String> {
    x.text.rows.iter().map(|x| x.line.to_string()).collect()
  }

  fn drawn(x: &mut Logs, width: u16, height: u16, said: &Span<'static>) -> Buffer {
    let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
    term.draw(|f| x.draw(f, vec![dim("○ exited 3d")], said)).unwrap();
    term.backend().buffer().clone()
  }

  fn shown(x: &mut Logs, width: u16, height: u16) -> Vec<String> {
    let buf = drawn(x, width, height, &Span::default());
    let row = |x: &[ratatui::buffer::Cell]| x.iter().map(|x| x.symbol()).collect::<String>();
    buf.content.chunks(usize::from(width)).map(row).collect()
  }

  /// A line as its spans: the text and its color.
  fn painted(line: &[u8], style: Style) -> (Vec<(String, Style)>, Style) {
    let (line, after) = paint(line, style);
    (line.spans.iter().map(|x| (x.content.to_string(), x.style)).collect(), after)
  }

  /// Waits for the threads: until Docker closed the stream, or `n` lines are held.
  fn pump(x: &mut Logs, n: usize) {
    for _ in 0..500 {
      x.pump();
      if x.failed.is_some() || if n > 0 { x.text.rows.len() >= n } else { x.ended } {
        return;
      }

      thread::sleep(Duration::from_millis(10));
    }

    panic!("the logs did not come");
  }

  fn asked(f: &Fake) -> Vec<String> {
    f.asked().iter().filter_map(|x| Some(x.split_once("/logs?")?.1.to_string())).collect()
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
    let mut x = logs(b"one\ntw");
    assert_eq!(text(&x), ["one", "tw"]);

    // the last line shows before its end comes, cut anywhere, a color too
    feed(&mut x, b"o \x1b[3");
    feed(&mut x, b"1mred");
    assert_eq!(text(&x), ["one", "two red"]);
    assert_eq!(x.text.rows[1].line.spans[1].style.fg, Some(Color::Red));
    feed(&mut x, b"\nthree\n");
    assert_eq!(text(&x), ["one", "two red", "three"]);
    assert_eq!(x.text.rows[2].line.spans[0].style.fg, Some(Color::Red));

    // a line keeps the time of its start, one with none that of the line before
    let mut x = logs(b"");
    x.take(&[(Some((7, 1)), b"a long ".to_vec()), (Some((8, 0)), b"line\n".to_vec())]);
    x.take(&[(None, b"next\n".to_vec()), (Some((9, 5)), b"last\n".to_vec())]);
    let times: Vec<Stamp> = x.text.rows.iter().map(|x| x.at).collect();
    assert_eq!(
      (text(&x), times),
      (vec!["a long line".into(), "next".into(), "last".into()], vec![(7, 1), (7, 1), (9, 5)])
    );

    // at the end the oldest lines go past the most kept, and Docker may be asked for them again
    let mut x = logs(b"");
    let many: String = (0..KEEP + 50).map(|i| format!("line {i}\n")).collect();
    feed(&mut x, many.as_bytes());
    assert_eq!((x.text.rows.len(), text(&x)[0].as_str()), (KEEP, "line 50"));
    assert!(matches!(x.older, Older::Maybe));

    // one who reads above keeps them, and the place; what is picked stays on its text
    (x.top, x.follow, x.picked) = (500, false, Some(((2, 1), (600, 3))));
    feed(&mut x, b"more\nand more\n");
    assert_eq!((x.text.rows.len(), x.top, text(&x)[500].as_str()), (KEEP + 2, 500, "line 550"));
    x.follow = true;
    feed(&mut x, b"the last\n");
    assert_eq!((x.text.rows.len(), x.top, text(&x)[497].as_str()), (KEEP, 497, "line 550"));
    assert_eq!(x.picked, Some(((0, 0), (597, 3))));
    x.shift(-600);
    assert_eq!((x.top, x.sub, x.picked), (0, 0, None));

    // a frame takes what a channel holds and no more, so a fast stream leaves the keys their turn
    let (tx, rx) = mpsc::channel();
    let mut x = view(rx);
    (0..AHEAD + 5).for_each(|i| tx.send(Got::New(vec![(None, format!("{i}\n").into())])).unwrap());
    x.pump();
    assert_eq!(x.text.rows.len(), AHEAD);
    x.pump();
    assert_eq!(x.text.rows.len(), AHEAD + 5);

    // a line with no end is shown in pieces
    let mut x = logs(&vec![b'x'; LONG - 1]);
    feed(&mut x, b"xx");
    feed(&mut x, b"y\n");
    let wide = |i: usize| x.text.rows[i].line.width();
    assert_eq!((x.text.rows.len(), wide(0), wide(1)), (2, LONG + 1, 1));
  }

  #[test]
  fn joins_a_stream_to_what_the_view_has() {
    let e = |at: i64, text: &str| (Some((at, 0)), text.as_bytes().to_vec());
    let piece = |text: &str| (None, text.as_bytes().to_vec());
    let texts = |x: &[Entry]| x.iter().map(|x| String::from_utf8_lossy(&x.1)).collect::<String>();

    // the last lines again, then the new ones: the view has those up to its last, all of it
    let mut join = Join::new(Some(((3, 0), 1)));
    assert_eq!(join.take(vec![e(1, "a"), e(2, "b")]), (false, vec![]));
    let (anew, new) = join.take(vec![e(3, "c"), piece("C"), e(4, "d"), piece("D")]);
    assert_eq!((anew, texts(&new).as_str()), (false, "dD"));

    // after it every entry is new, whatever its time
    assert_eq!(join.take(vec![e(2, "e")]), (false, vec![e(2, "e")]));

    // a view with nothing takes all
    assert_eq!(Join::new(None).take(vec![e(1, "a"), piece("A")]).1.len(), 2);

    // the pieces of a long line have one time: the view has two of them, the third is new,
    // though it comes much later, as the rest of a line that is still written
    let long = [e(1, "a"), e(3, "c"), piece("C"), e(3, "d")];
    let mut join = Join::new(after(None, &long));
    assert_eq!(join.take(long.to_vec()), (false, vec![]));
    assert_eq!(join.take(vec![piece("D")]), (false, vec![]));
    let (anew, new) = join.take(vec![e(3, "e"), piece("E"), e(3, "f\n"), e(4, "g")]);
    assert_eq!((anew, texts(&new).as_str()), (false, "eEf\ng"));

    // the stream starts after the view's last line: lines are missing in between
    let mut join = Join::new(Some(((3, 0), 1)));
    let (anew, new) = join.take(vec![e(7, "x"), e(8, "y")]);
    assert_eq!((anew, texts(&new).as_str()), (true, "xy"));
    assert!(!join.take(vec![e(9, "z")]).0);

    // a clock set back, the times out of order: the view starts anew with all, none twice
    let mut join = Join::new(Some(((5, 0), 1)));
    let (anew, new) = join.take(vec![e(3, "a"), e(9, "b"), e(4, "c"), e(5, "d"), e(6, "e")]);
    assert_eq!((anew, texts(&new).as_str()), (true, "abcde"));

    // the view's last time is nowhere in the lines a stream starts with, `TAIL` at most
    let mut join = Join::new(Some(((5_000, 0), 1)));
    assert_eq!(join.take((1..TAIL as i64).map(|i| e(i, "x")).collect()), (false, vec![]));
    let (anew, new) = join.take(vec![e(1_000, "y"), e(1_001, "z")]);
    assert_eq!((anew, new.len()), (true, TAIL + 1));

    // the view starts anew: at the end, with nothing picked, older lines to ask for again
    let (tx, rx) = mpsc::channel();
    let mut x = view(rx);
    feed(&mut x, b"old 1\nold 2\n");
    (x.top, x.follow, x.picked) = (1, false, Some(((0, 0), (1, 2))));
    tx.send(Got::Anew).unwrap();
    tx.send(Got::New(vec![e(9, "new\n")])).unwrap();
    x.pump();
    assert_eq!(
      (text(&x), x.seen, x.follow, x.picked),
      (vec!["new".into()], Some(((9, 0), 1)), true, None)
    );

    // older lines that can't be read are no failure of the logs: asked for again on a move
    assert!(matches!(x.older, Older::Asked(_)));
    let failed = |x: &mut Logs| {
      for _ in 0..500 {
        x.pump();
        if let Older::Failed = x.older {
          return;
        }

        thread::sleep(Duration::from_millis(10));
      }

      panic!("the read did not fail");
    };

    failed(&mut x);
    x.pump();
    assert!(x.failed.is_none() && matches!(x.older, Older::Failed));
    assert!(shown(&mut x, 40, 7)[6].starts_with("── lines 1–1 of 1+ ──"));
    x.scroll(-1);
    x.pump();
    assert!(matches!(x.older, Older::Asked(_)));
    failed(&mut x);
    x.handle_key(KeyCode::Char('g'));
    assert!(matches!(x.older, Older::Maybe));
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
    assert!(rows[11].starts_with("── lines 91–100 of 100 ──"), "{}", rows[11]);
    assert!(rows[11].ends_with("── drag select | esc close ──"), "{}", rows[11]);
    assert!(rows.concat().contains('┃'));

    // new lines move the view while it is at the end
    feed(&mut x, b"line 101\n");
    assert!(shown(&mut x, 60, 12)[10].starts_with(" line 101 "));

    // a move up stops it; the lines that come wait below, `G` is the way back to them
    assert!(!x.handle_key(KeyCode::Up) && !x.follow);
    feed(&mut x, b"line 102\nline 103\n");
    let rows = shown(&mut x, 60, 12);
    assert!(rows[1].starts_with(" line 91 ") && rows[11].starts_with("── lines 91–100 of 103 ──"));
    assert!(rows[11].ends_with("── drag select | G end | esc close ──"), "{}", rows[11]);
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
    feed(&mut x, b"line 104\n");
    assert!(shown(&mut x, 60, 12)[10].starts_with(" line 104 ") && x.follow);
    x.scroll(-3);
    assert!(shown(&mut x, 60, 12)[10].starts_with(" line 101 ") && !x.follow);
    x.scroll(3);
    feed(&mut x, b"line 105\n");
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

    // narrow, the keys but the last give way to where the view is, then that does
    assert_eq!(rows[7], "─────────── esc close ──");
    let low = shown(&mut x, 34, 8).remove(7);
    assert_eq!(low, "── lines 1–3 of 3 ─── esc close ──");
    let low = shown(&mut x, 48, 8).remove(7);
    assert!(
      low.starts_with("── lines 1–3 of 3 ──") && low.ends_with("─ drag select | esc close ──")
    );
    assert_eq!(x.text.rows[1].line.spans[0].style.fg, Some(Color::Red));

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
      x.point(DOWN, Position::new(w, h));
      x.point(DRAG, Position::new(0, 0));
      x.point(UP, Position::new(0, 0));
    }

    let mut none = logs(b"");
    let rows = shown(&mut none, 40, 7);
    assert!(rows[3].trim() == "no logs yet" && rows[6].starts_with("── no lines ─"), "{rows:#?}");
    none.ended = true;
    none.scroll(5);
    assert_eq!(shown(&mut none, 40, 7)[3].trim(), "no logs");
    assert_eq!(none.point(DOWN, Position::new(3, 3)).or(none.point(UP, Position::new(9, 4))), None);

    // before the last lines came
    none.read = false;
    let rows = shown(&mut none, 40, 7);
    assert!(rows[3].trim() == "reading…" && rows[6].starts_with("─────────"), "{rows:#?}");
  }

  #[test]
  fn picks_text_with_the_pointer() {
    let mut x =
      logs(b"one two\n\x1b[31mGET /orders/1 200 took a long while to answer\x1b[0m\n\nlast\n");
    let rows = shown(&mut x, 24, 9);
    assert!(rows[1].starts_with(" one two ") && rows[3].starts_with(" took a long while to"));
    let at = |x: u16, y: u16| Position::new(x, y);

    // from where the button goes down to where it is let go, both in it; the lines as the
    // program wrote them, not as the screen wraps them
    assert_eq!(x.point(DOWN, at(5, 1)).or(x.point(DRAG, at(9, 2))), None);
    assert_eq!(x.picked, Some(((0, 4), (1, 8))));
    x.point(DRAG, at(4, 3));
    let picked = |x: &mut Logs| {
      let buf = drawn(x, 24, 9, &Span::default());
      let cells = buf.content.iter().enumerate().filter(|x| x.1.bg == Color::DarkGray);
      cells.map(|(i, _)| (i % 24, i / 24)).collect::<Vec<_>>()
    };

    let cells = picked(&mut x);
    assert_eq!(
      (cells[0], cells[2], cells[3], cells[cells.len() - 1]),
      ((5, 1), (7, 1), (1, 2), (4, 3))
    );
    assert_eq!(cells.len(), 3 + 18 + 4);
    assert_eq!(x.point(UP, at(4, 3)).as_deref(), Some("two\nGET /orders/1 200 took"));

    // a release with no press here copies nothing: it ends a click on a window over the logs
    assert_eq!((x.point(UP, at(4, 3)), x.picked.is_some()), (None, true));

    // right of a wrapped row's end is the row's end, not the start of the next row
    x.point(DOWN, at(2, 2));
    assert_eq!(
      x.point(DRAG, at(22, 2)).or(x.point(UP, at(22, 2))).as_deref(),
      Some("ET /orders/1 200 ")
    );
    x.point(DOWN, at(5, 1));
    x.point(DRAG, at(4, 3));
    x.point(UP, at(4, 3));

    // it stays picked, and on its text as the view moves; the keys say how to let it go
    feed(&mut x, b"more\nmore\n");
    let rows = shown(&mut x, 24, 9);
    assert!(rows[1].starts_with(" GET /orders/1") && rows[8].ends_with("── esc unselect ──"));
    assert_eq!(picked(&mut x).last(), Some(&(4, 2)));
    assert!(!x.handle_key(KeyCode::Esc) && x.picked.is_none());
    assert!(picked(&mut x).is_empty() && x.handle_key(KeyCode::Esc));

    // backwards, over an empty line, past the end of a row and under the last one
    x.handle_key(KeyCode::Char('g'));
    shown(&mut x, 24, 9);
    x.point(DOWN, at(20, 7));
    x.point(DRAG, at(20, 4));
    x.point(DRAG, at(3, 4));
    assert_eq!(x.point(UP, at(3, 4)).as_deref(), Some("swer\n\nlast\nmore"));
    x.point(DOWN, at(2, 6));
    assert_eq!(x.point(DRAG, at(0, 6)).or(x.point(UP, at(0, 6))).as_deref(), Some("la"));

    // a click picks nothing, and lets go of what was picked
    assert_eq!(x.point(DOWN, at(3, 1)).or(x.point(UP, at(3, 1))), None);
    assert_eq!(x.picked, None);

    // wide characters take two columns
    let mut wide = logs("日本語 ok\n".as_bytes());
    shown(&mut wide, 24, 5);
    wide.point(DOWN, at(4, 1));
    assert_eq!(wide.point(DRAG, at(8, 1)).or(wide.point(UP, at(8, 1))).as_deref(), Some("本語 o"));

    // while the button is held the lines that come don't move the text under the pointer
    let many: String = (1..=50).map(|i| format!("line {i}\n")).collect();
    let mut x = logs(many.as_bytes());
    assert!(shown(&mut x, 24, 12)[10].starts_with(" line 50 "));
    x.point(DOWN, at(6, 10));
    feed(&mut x, b"line 51\nline 52\n");
    assert!(shown(&mut x, 24, 12)[10].starts_with(" line 50 ") && x.follow);

    // held past the top, the rows go on moving there, with what is picked
    x.point(DRAG, at(3, 0));
    assert!(shown(&mut x, 24, 12)[1].starts_with(" line 40 ") && !x.follow);
    x.pump();
    x.pump();
    assert!(shown(&mut x, 24, 12)[1].starts_with(" line 38 "));
    assert_eq!(x.picked, Some(((49, 5), (37, 0))));
    x.point(DRAG, at(3, 11));
    assert!(shown(&mut x, 24, 12)[1].starts_with(" line 39 "));
    x.point(DRAG, at(3, 5));
    let text = x.point(UP, at(3, 0)).unwrap();
    assert!(text.starts_with("ne 43\nline 44\n") && text.ends_with("\nline 49\nline 5"), "{text}");

    // let go, nothing moves by itself
    x.pump();
    assert!(shown(&mut x, 24, 12)[1].starts_with(" line 39 "));
  }

  #[test]
  fn reads_both_of_dockers_streams() {
    let f = fake(recorded());

    // a TTY's raw stream, with the colors it wrote and without the times Docker adds
    let mut tty = Logs::open(&f.docker, "tty", "notes").unwrap();
    pump(&mut tty, 0);
    let rows = shown(&mut tty, 60, 14);
    assert_eq!((rows[1].trim_end(), rows[11].trim_end()), (" note 1", " note 11"));
    assert!(rows[13].starts_with("── lines 1–11 of 11 ──") && tty.ended);
    assert_eq!(tty.text.rows[0].line.spans[0].style.fg, Some(Color::Green));
    assert_eq!(tty.text.rows[10].at, (1_797_312_543, 111_039_254));

    // stdout and stderr in frames, in the order they came: the last lines at once, then the
    // stream, whose first lines the view has
    let mut api = Logs::open(&f.docker, "0a1b", "shop-api-1").unwrap();
    pump(&mut api, 0);
    let lines = text(&api);
    assert!(
      lines.len() == 12
        && lines[0].starts_with("GET /orders/")
        && lines[1].starts_with("warn slow query "),
      "{lines:?}"
    );
    assert!(lines.iter().all(|x| x.is_ascii() && !x.contains('\0')));
    let both = "stdout=1&stderr=1&timestamps=1&tail=1000";
    assert_eq!(asked(&f)[2..], [both.to_string(), format!("{both}&follow=1")]);
    assert!(matches!(api.older, Older::None));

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
    assert_eq!(asked(&f).len(), 1);
  }

  #[test]
  fn reads_older_lines_as_the_view_nears_the_first() {
    // 2500 lines; Docker gives the last ones it is asked for
    let f = fake(vec![
      ("~tail=1000", logged(1501..=2500)),
      ("~tail=2000", logged(501..=2500)),
      ("~tail=4000", logged(1..=2500)),
    ]);
    f.hold.store(true, Ordering::SeqCst);
    let mut x = Logs::open(&f.docker, "0a1b", "api").unwrap();
    assert!(shown(&mut x, 60, 12).concat().contains("  reading…  "));
    pump(&mut x, 1000);

    // the last lines at once, the view at their end; Docker may have more
    let rows = shown(&mut x, 60, 12);
    assert!(rows[1].starts_with(" line 2491 ") && rows[10].starts_with(" line 2500 "), "{rows:#?}");
    assert!(rows[11].starts_with("── lines 991–1000 of 1000+ ──"), "{}", rows[11]);
    x.pump();
    let both = "stdout=1&stderr=1&timestamps=1&tail=1000";
    assert_eq!(asked(&f), [both.to_string(), format!("{both}&follow=1")]);

    // near the first line the ones before it are read, as many again as are held; the view
    // stays on its lines
    x.scroll(-985);
    assert!(shown(&mut x, 60, 12)[1].starts_with(" line 1506 "));
    pump(&mut x, 2000);
    let rows = shown(&mut x, 60, 12);
    assert!(
      rows[1].starts_with(" line 1506 ") && rows[11].starts_with("── lines 1006–1015 of 2000+ ──")
    );
    assert_eq!(asked(&f)[2], "stdout=1&stderr=1&timestamps=1&tail=2000");
    assert!(!x.follow && text(&x)[0] == "line 501" && text(&x)[1999] == "line 2500");

    // `g` goes to the first line Docker has, through those that come meanwhile
    x.handle_key(KeyCode::Char('g'));
    assert!(shown(&mut x, 60, 12)[1].starts_with(" line 501 "));
    pump(&mut x, 2500);
    let rows = shown(&mut x, 60, 12);
    assert!(rows[1].starts_with(" line 1 ") && rows[11].starts_with("── lines 1–10 of 2500 ──"));
    assert_eq!(asked(&f)[3], "stdout=1&stderr=1&timestamps=1&tail=4000");

    // Docker has no more: it is not asked again
    (0..3).for_each(|_| x.pump());
    assert!(matches!(x.older, Older::None) && asked(&f).len() == 4 && x.failed.is_none());

    // a log that grew by more than was asked for is asked for again, twice as long
    let f = fake(vec![("~tail=1000", logged(41..=1040)), ("~tail=2000", logged(1..=1040))]);
    let first = (1_797_310_800 + 41, 0);
    let mut x = view(mpsc::sync_channel(1).1);
    x.take(&[(Some(first), b"line 41\n".to_vec())]);
    x.older = before(f.docker.clone(), "0a1b".into(), first, 1000);
    pump(&mut x, 41);
    let lines = text(&x);
    assert_eq!(
      (lines[0].as_str(), lines[39].as_str(), lines[40].as_str()),
      ("line 1", "line 40", "line 41")
    );
    assert!(matches!(x.older, Older::None));
    assert_eq!(
      asked(&f),
      ["stdout=1&stderr=1&timestamps=1&tail=1000", "stdout=1&stderr=1&timestamps=1&tail=2000"]
    );
  }

  #[test]
  fn shuts_its_connection_when_the_stream_ends() {
    let (ours, mut theirs) = UnixStream::pair().unwrap();
    let (tx, rx) = mpsc::sync_channel(1);
    let mut x = view(rx);
    x.stream = ours;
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
    settle(&mut a, t, |a| a.logs.as_ref().is_some_and(|x| x.text.rows.len() >= 10));
    f.wait_open(2);
    let rows = screen(&mut a, 100);
    assert!(rows[0].starts_with("── shop-api-1 · ● up now ──"), "{}", rows[0]);
    assert!(rows[1].starts_with(" GET /orders/"), "{}", rows[1]);
    assert!(rows[23].ends_with("── drag select | esc close ──"), "{}", rows[23]);
    assert_eq!(color_of(&mut a, "shop-api-1", "●"), Color::Green);

    // its keys move in it; the tabs' keys wait, `q` quits
    assert_eq!(
      press(
        &mut a,
        &[KeyCode::Char('2'), KeyCode::Char('d'), KeyCode::Char(' '), KeyCode::Char('?')]
      ),
      Action::None
    );
    assert!(a.logs.is_some() && a.window.is_none() && !a.help);
    assert_eq!(press(&mut a, &[KeyCode::Char('q')]), Action::Quit);

    // text picked with the pointer is copied when its button is let go, and the bottom says so
    let at = |x: u16, y: u16| Position::new(x, y);
    assert_eq!(click(&mut a, DOWN, at(5, 1)), Action::None);
    assert_eq!(click(&mut a, DRAG, at(4, 2)), Action::None);
    assert_eq!(cell_of(&mut a, "GET /orders", "/orders").bg, Color::DarkGray);
    let Action::Copy(text) = click(&mut a, UP, at(4, 2)) else { panic!() };
    assert!(text.starts_with("/orders/1 200\n") && text.lines().count() == 2, "{text}");
    assert!(screen(&mut a, 100)[23].starts_with("── Copied 2 lines ──"));
    click(&mut a, DOWN, at(1, 1));
    click(&mut a, DRAG, at(3, 1));
    assert_eq!(click(&mut a, UP, at(3, 1)), Action::Copy("GET".into()));
    assert!(screen(&mut a, 100)[23].starts_with("── Copied ──"));

    // a window that comes over the logs while the button is held takes its release: the view
    // is let go, and the click that closes the window copies nothing again
    click(&mut a, DOWN, at(1, 1));
    click(&mut a, DRAG, at(3, 1));
    a.refuse("Cannot stop", "shop-web-1", "no".into());
    a.tick(t);
    assert!(a.logs.as_ref().is_some_and(|x| x.held.is_none() && x.picked.is_some()));
    screen(&mut a, 100);
    let ok = a.hits.answers[0].as_position();
    assert_eq!((click(&mut a, DOWN, ok), click(&mut a, UP, ok)), (Action::None, Action::None));
    assert!(a.window.is_none());

    // the first Esc lets go of what is picked, the next closes
    press(&mut a, &[KeyCode::Esc]);
    assert!(a.logs.is_some() && screen(&mut a, 100)[23].starts_with("── lines 1–12 of 12 ──"));

    // closed, its connection is: only the events hold Docker
    for close in [KeyCode::Esc, KeyCode::Left, KeyCode::Char('h'), KeyCode::Char('р')] {
      press(&mut a, &[close]);
      assert!(a.logs.is_none(), "{close:?}");
      f.wait_open(1);
      press(&mut a, &[KeyCode::Char('l')]);
      settle(&mut a, t, |a| a.logs.as_ref().is_some_and(|x| x.read));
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
    let streams = |f: &Fake| asked(f).iter().filter(|x| x.ends_with("&follow=1")).count();
    assert_eq!((streams(&f), asked(&f).len()), (1, 2));

    // the stream ended with the container; the lists say it runs: the logs read on after the
    // last line held, which the stream brings again
    let lists = || (a.containers.clone(), a.images.clone(), a.volumes.clone());
    let (mut containers, images, volumes) = lists();
    containers.iter_mut().for_each(|x| x.state = "exited".into());
    a.take(Msg::Lists(Ok((containers, images, volumes))), t);
    assert_eq!(streams(&f), 1);
    let (mut containers, images, volumes) =
      (a.containers.clone(), a.images.clone(), a.volumes.clone());
    containers.iter_mut().for_each(|x| x.state = "running".into());
    a.take(Msg::Lists(Ok((containers, images, volumes))), t);
    assert!(a.logs.as_ref().is_some_and(|x| !x.ended));
    settle(&mut a, t, |a| a.logs.as_ref().is_some_and(|x| x.ended));
    assert_eq!((streams(&f), asked(&f).len()), (2, 3));
    assert_eq!(a.logs.as_ref().map(|x| x.text.rows.len()), Some(12));

    // one who reads above the end keeps the place, whatever the container does meanwhile
    press(&mut a, &[KeyCode::Up, KeyCode::Up]);
    let place = |a: &App| a.logs.as_ref().map(|x| (x.follow, x.top, x.text.rows.len()));
    let before = place(&a);
    let same = (a.containers.clone(), a.images.clone(), a.volumes.clone());
    a.take(Msg::Lists(Ok(same)), t);
    assert_eq!((streams(&f), place(&a)), (2, before));
    assert_eq!(before, Some((false, 9, 12)));

    // and reads on with `G`
    press(&mut a, &[KeyCode::Char('G')]);
    settle(&mut a, t, |a| a.logs.as_ref().is_some_and(|x| x.ended));
    assert_eq!(streams(&f), 3);
  }
}
