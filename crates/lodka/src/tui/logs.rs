// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! A container's logs over the screen, or those of a project's containers together, by time, each
//! line after its container's service: the last lines at once, new ones following while the view
//! is at the end, older ones read as the view nears the first one it has; the colors a program
//! wrote are kept in the terminal's own palette. The view, its keys and its wrapping are those
//! of the file viewer of vladkens/dudl (MIT License),
//! https://github.com/vladkens/dudl/blob/main/src/view.rs.

use std::collections::VecDeque;
use std::io::{self, Read};
use std::iter::Peekable;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::str::Chars;
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::thread;

use ratatui::Frame;
use ratatui::crossterm::event::KeyCode;
use ratatui::layout::{Constraint, Flex, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, StyledGrapheme};
use ratatui::widgets::{Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState};

use super::Action;
use super::docker::{self, Docker, Entries, Entry, Stamp};
use super::widgets::{
  BORDER, SELECTED, TEXT, dim, faint, fit, fmt_time, hints, left, right, rule, warn,
};

/// Lines asked of Docker when the logs open.
const TAIL: usize = 1000;
/// The most lines kept while the view follows the end, and while one reads above it.
const KEEP: usize = 10_000;
const MOST: usize = 100_000;
/// The colors of the containers' tags in a project's logs, as Compose's, none red.
const TAGS: [Color; 10] = [
  Color::Cyan,
  Color::Yellow,
  Color::Green,
  Color::Magenta,
  Color::Blue,
  Color::LightCyan,
  Color::LightYellow,
  Color::LightGreen,
  Color::LightMagenta,
  Color::LightBlue,
];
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

/// What a stream's thread sends, with the number of its container in the view.
enum Got {
  /// The last lines Docker had when the logs opened, at once, and whether they are all it has.
  Tail(Vec<Entry>, bool),
  /// The lines that came since.
  New(Vec<Entry>),
  /// The stream is not after what the view has: it starts anew from what comes next.
  Anew,
  /// Why Docker gave none.
  Failed(String),
  /// Docker closed the stream: the container stopped, or was stopped all along.
  End,
}

type Tx = SyncSender<(usize, Got)>;

/// What the read of older lines brings: of each container asked, those before the first line
/// held, and whether Docker has none before them; or why it gave none.
type Answer = Result<Vec<(usize, Vec<Entry>, bool)>, String>;

/// The lines before the first one held.
enum Older {
  /// Docker may have some: they are asked for when the view nears the first line.
  Maybe,
  Asked(Receiver<Answer>),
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

/// The lines of several containers as one, in the order of their times, each with the number
/// of its container; and whether Docker has none of each one's lines before those taken. They
/// start at the latest first time of those with older lines left, so none misses lines in
/// between. A container's lines alone stay as they came, a clock set back or not.
fn merge(each: Vec<(Vec<Entry>, bool)>) -> (Vec<(usize, Entry)>, Vec<bool>) {
  if each.len() == 1 {
    let (got, whole) = each.into_iter().next().expect("one");
    return (got.into_iter().map(|x| (0, x)).collect(), vec![whole]);
  }

  let start = |x: &[Entry]| x.iter().find_map(|x| x.0);
  let from = each.iter().filter(|x| !x.1).filter_map(|x| start(&x.0)).max();
  let (mut lines, mut wholes) = (vec![], vec![]);
  for (i, (got, whole)) in each.into_iter().enumerate() {
    // the pieces of a long line have no time: that of the line
    let mut at = start(&got).unwrap_or_default();
    let timed = got.into_iter().map(|x| {
      at = x.0.unwrap_or(at);
      (at, i, x)
    });

    let (kept, cut): (Vec<_>, Vec<_>) = timed.partition(|x| from.is_none_or(|f| x.0 >= f));
    wholes.push(whole && cut.is_empty());
    lines.extend(kept);
  }

  // stable: a line's pieces stay after it
  lines.sort_by_key(|x| x.0);
  (lines.into_iter().map(|(_, i, x)| (i, x)).collect(), wholes)
}

/// A line of the logs.
struct Held {
  line: Line<'static>,
  /// When Docker took its start.
  at: Stamp,
  /// Rows it takes at the view's width; 0 when not measured yet.
  height: usize,
  /// The number of its container in the view.
  from: usize,
}

/// Lines put together from the entries Docker sent.
#[derive(Default)]
struct Text {
  rows: VecDeque<Held>,
  /// The bytes of each container's last line while its end hasn't come: it shows as far as it
  /// is. The colors a program set carry on to its next lines: those at the start of it.
  parts: Vec<(Vec<u8>, Style)>,
}

impl Text {
  /// Adds an entry of container `from`: each line ends at its `\n`, the last one shows before
  /// its end comes.
  fn feed(&mut self, from: usize, (at, data): &Entry) {
    let Text { rows, parts } = self;
    if parts.len() <= from {
      parts.resize_with(from + 1, Default::default);
    }

    let (part, style) = &mut parts[from];
    for piece in data.split_inclusive(|x| *x == b'\n') {
      // the start of a line is on the last row: the rest takes its place, or once another
      // container's line came under it, a row of its own
      if !rows.back().is_some_and(|x| x.from == from) {
        part.clear();
      }

      let open = !part.is_empty();
      part.extend_from_slice(piece);
      let whole = piece.ends_with(b"\n") || part.len() >= LONG;
      let (line, after) = paint(part, *style);

      // the line takes the place of its start, and keeps its time
      let last = rows.back().map(|x| x.at);
      if open {
        rows.pop_back();
      }

      let at = if open { last } else { at.or(last) }.unwrap_or_default();
      rows.push_back(Held { line, at, height: 0, from });
      if whole {
        part.clear();
        *style = after;
      }
    }
  }
}

/// A container the view shows the logs of.
struct Source {
  id: String,
  /// What its lines show before them among those of others: its service.
  tag: String,
  /// Its stream's connection, shut when it ends or the view closes: an open one keeps the VM
  /// awake.
  stream: UnixStream,
  /// Docker closed the stream: the container stopped, or was stopped all along.
  ended: bool,
  failed: Option<String>,
  /// What its stream goes on after.
  seen: Option<Seen>,
  /// Its last lines, and whether they are all Docker has: held until every container's came,
  /// with what came after them meanwhile.
  tail: Option<(Vec<Entry>, bool)>,
  early: Vec<Entry>,
  /// Docker has none of its lines before the first line held.
  whole: bool,
}

pub struct Logs {
  pub name: String,
  docker: Docker,
  sources: Vec<Source>,
  /// What the streams' threads read; what a new one sends on.
  rx: Receiver<(usize, Got)>,
  tx: Tx,
  /// The last lines came: before them there is nothing to show yet.
  pub read: bool,
  text: Text,
  older: Older,
  /// The width the lines' rows are counted at.
  wide: usize,
  /// The first line on screen, from its row `sub` when it wraps.
  top: usize,
  sub: usize,
  /// Rows on screen and columns for a line, in the last frame.
  page: usize,
  room: usize,
  /// The view stays at the end as lines come.
  follow: bool,
  /// `g` was the last move: the view goes on to the first line as the older ones come.
  home: bool,
  /// A line longer than the screen goes on in the rows under it, else it is cut there, as it
  /// is at first: one line a row reads down faster.
  wraps: bool,
  /// Each line starts with the time Docker took it: a program's own time, if it writes one,
  /// may be another.
  times: bool,
  /// The lines selected: the one a click started on, and the one the mouse took it to.
  picked: Option<(usize, usize)>,
  /// The line on each row of the screen, and where the rows are, in the last frame.
  shown: Vec<usize>,
  rows: Rect,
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
/// live, and sends them on `tx` as those of container `i` of the view.
fn read(d: Docker, s: UnixStream, id: String, seen: Option<Seen>, (tx, i): (Tx, usize)) {
  thread::spawn(move || {
    if stream(&d, s, &id, seen, |x| tx.send((i, x)).is_ok()) {
      let _ = tx.send((i, Got::End));
    }
  });
}

/// Sends the last lines Docker has, unless the view has the lines up to `seen`; then the new
/// ones on `s` as they come. False once the view is gone.
fn stream(
  d: &Docker,
  s: UnixStream,
  id: &str,
  mut seen: Option<Seen>,
  send: impl Fn(Got) -> bool,
) -> bool {
  if seen.is_none() {
    let tail = match last(d, id, TAIL) {
      Ok(x) => x,
      Err(e) => return send(Got::Failed(e.to_string())),
    };

    seen = after(None, &tail);
    let whole = all(&tail, TAIL);
    if !send(Got::Tail(tail, whole)) {
      return false;
    }
  }

  let (mut body, framed) = match docker::logs(s, id, TAIL, true) {
    Ok(x) => x,
    Err(e) => return send(Got::Failed(e.to_string())),
  };

  let (mut entries, mut buf) = (Entries::new(framed), vec![0; 16 << 10]);
  let mut join = Join::new(seen);
  while let Ok(n @ 1..) = body.read(&mut buf) {
    let (anew, new) = join.take(entries.push(&buf[..n]));
    if anew && !send(Got::Anew) || !new.is_empty() && !send(Got::New(new)) {
      return false;
    }
  }

  true
}

/// Reads the entries of containers `ids` before the one taken at `first`, on a thread.
fn before(d: Docker, ids: Vec<(usize, String)>, first: Stamp, tail: usize) -> Older {
  let (tx, rx) = mpsc::sync_channel(1);
  thread::spawn(move || {
    let got: Answer = thread::scope(|s| {
      let asks: Vec<_> =
        ids.iter().map(|(i, id)| (*i, s.spawn(|| older(&d, id, first, tail)))).collect();
      let got = |(i, ask): (usize, thread::ScopedJoinHandle<_>)| {
        let got = ask.join().unwrap_or_else(|_| Err("a read failed".into()));
        got.map(|(x, whole)| (i, x, whole))
      };

      asks.into_iter().map(got).collect()
    });

    let _ = tx.send(got);
  });

  Older::Asked(rx)
}

/// The entries of container `id` before the one taken at `first`, and whether Docker has none
/// before them. Docker counts `tail` from the end of the log, which grows meanwhile: an answer
/// with nothing older is asked for again, twice as long.
fn older(
  d: &Docker,
  id: &str,
  first: Stamp,
  mut tail: usize,
) -> Result<(Vec<Entry>, bool), String> {
  loop {
    let mut got = last(d, id, tail).map_err(|e| e.to_string())?;
    let whole = all(&got, tail);
    match got.iter().position(|x| x.0.is_some_and(|at| at >= first)) {
      Some(0) if !whole && tail < 8 * MOST => tail *= 2,
      // with nothing older in so long an answer, there is no use in asking again
      Some(n) => {
        got.truncate(n);
        return Ok((got, whole || n == 0));
      }
      // all before it: another container's line is the first held, or the clock was set back
      None => return Ok((got, whole)),
    }
  }
}

impl Logs {
  /// Opens the logs of `containers`, by id, each with what its lines show before them when
  /// there are several; `name` is what the view is of.
  pub fn open(d: &Docker, name: &str, containers: &[(String, String)]) -> io::Result<Logs> {
    let (tx, rx) = mpsc::sync_channel(AHEAD);
    let mut x = Logs::new(d, name, rx, tx);
    for (id, tag) in containers {
      x.add(id, tag)?;
    }

    Ok(x)
  }

  fn new(d: &Docker, name: &str, rx: Receiver<(usize, Got)>, tx: Tx) -> Logs {
    Logs {
      name: name.into(),
      docker: d.clone(),
      sources: vec![],
      rx,
      tx,
      read: false,
      text: Text::default(),
      older: Older::Maybe,
      wide: 0,
      top: 0,
      sub: 0,
      page: 1,
      room: 80,
      follow: true,
      home: false,
      wraps: false,
      times: false,
      picked: None,
      shown: vec![],
      rows: Rect::default(),
    }
  }

  /// Reads the logs of one more container, on a stream of its own: one of the project that
  /// came after the view opened goes on after the lines it has.
  pub fn add(&mut self, id: &str, tag: &str) -> io::Result<()> {
    let s = self.docker.dial()?;
    let stream = s.try_clone()?;
    read(self.docker.clone(), s, id.into(), None, (self.tx.clone(), self.sources.len()));
    // the tags may be wider now
    self.wide = usize::MAX;
    self.sources.push(Source {
      id: id.into(),
      tag: tag.into(),
      stream,
      ended: false,
      failed: None,
      seen: None,
      tail: None,
      early: vec![],
      whole: false,
    });

    Ok(())
  }

  /// The containers it reads, by id.
  pub fn ids(&self) -> impl Iterator<Item = &str> {
    self.sources.iter().map(|x| x.id.as_str())
  }

  /// Every stream ended.
  pub fn ended(&self) -> bool {
    self.sources.iter().all(|x| x.ended)
  }

  pub fn failed(&self) -> Option<&String> {
    self.sources.iter().find_map(|x| x.failed.as_ref())
  }

  /// The containers whose stream Docker closed, by id, to read on from once they run again,
  /// while the view is at the end. Not above it, where one reads and keeps the place; not after
  /// a stream Docker refused, which it would refuse again.
  pub fn waiting(&self) -> Vec<String> {
    let waits = |x: &&Source| x.ended && x.failed.is_none() && self.follow;
    self.sources.iter().filter(waits).map(|x| x.id.clone()).collect()
  }

  /// Reads on after the last line held of container `id`, on a stream of its own again.
  pub fn resume(&mut self, id: &str) -> io::Result<()> {
    let Some(i) = self.sources.iter().position(|x| x.id == id) else { return Ok(()) };
    let s = self.docker.dial()?;
    let x = &mut self.sources[i];
    x.stream = s.try_clone()?;
    read(self.docker.clone(), s, id.into(), x.seen, (self.tx.clone(), i));
    x.ended = false;
    Ok(())
  }

  /// Takes what the threads brought since the last frame, of the streams `AHEAD` chunks at
  /// most: a container that writes faster than the UI reads waits for it, the keys don't.
  pub fn pump(&mut self) {
    for _ in 0..AHEAD {
      let Ok((i, got)) = self.rx.try_recv() else { break };
      self.got(i, got);
    }

    let came = |x: &Source| x.tail.is_some() || x.failed.is_some() || x.ended;
    if !self.read && self.sources.iter().all(came) {
      self.start();
    }

    self.reach();
  }

  fn got(&mut self, i: usize, got: Got) {
    let read = self.read;
    let Some(x) = self.sources.get_mut(i) else { return };
    match got {
      Got::Tail(new, whole) if !read => {
        x.seen = after(None, &new);
        x.tail = Some((new, whole));
      }
      Got::New(new) if !read => x.early.extend(new),
      // a container that came after the view read the rest: its lines go on after theirs
      Got::Tail(new, whole) => {
        x.whole = whole;
        self.take(&new.into_iter().map(|x| (i, x)).collect::<Vec<_>>());
      }
      Got::New(new) => self.take(&new.into_iter().map(|x| (i, x)).collect::<Vec<_>>()),
      Got::Anew => self.anew(i),
      Got::Failed(e) => x.failed = Some(e),
      Got::End => {
        // Docker keeps a connection after its answer ended, and the view may stay for long
        let _ = x.stream.shutdown(Shutdown::Both);
        x.ended = true;
      }
    }
  }

  /// Every container's last lines came: they show as one, then what came after them.
  fn start(&mut self) {
    let tails = self.sources.iter_mut().map(|x| x.tail.take().unwrap_or((vec![], true)));
    let (lines, wholes) = merge(tails.collect());
    self.sources.iter_mut().zip(wholes).for_each(|(x, whole)| x.whole = whole);
    self.read = true;
    self.older = if self.sources.iter().all(|x| x.whole) { Older::None } else { Older::Maybe };
    self.take(&lines);

    let early = self
      .sources
      .iter_mut()
      .enumerate()
      .flat_map(|(i, x)| std::mem::take(&mut x.early).into_iter().map(move |e| (i, e)));

    let early: Vec<(usize, Entry)> = early.collect();
    self.take(&early);
  }

  /// Starts anew from what container `i`'s stream brings next: no line held, the view at the
  /// end, the others' older lines to read again.
  fn anew(&mut self, i: usize) {
    (self.text, self.older) = (Text::default(), Older::Maybe);
    (self.top, self.sub, self.follow, self.picked) = (0, 0, true, None);
    self.sources.iter_mut().for_each(|x| x.whole = false);
    self.sources[i].seen = None;
  }

  /// Adds what the streams brought, each entry with the number of its container. The oldest
  /// lines go past the most kept: fewer while the view follows the end, where nobody reads them.
  fn take(&mut self, new: &[(usize, Entry)]) {
    for (i, x) in new {
      self.text.feed(*i, x);
      if let Some(s) = self.sources.get_mut(*i) {
        s.seen = after(s.seen, std::slice::from_ref(x));
      }
    }

    let most = if self.follow { KEEP } else { MOST };
    let n = self.text.rows.len().saturating_sub(most);
    if n > 0 {
      self.text.rows.drain(..n);
      self.shift(-(n as isize));
      self.older = Older::Maybe;
      self.sources.iter_mut().for_each(|x| x.whole = false);
    }
  }

  /// The lines before the first one held: takes those a thread read, and asks for more when
  /// the view is within two pages of the first line. Twice as many lines as are held are asked
  /// for, so a long way back takes few asks.
  fn reach(&mut self) {
    if let Older::Asked(rx) = &self.older {
      match rx.try_recv() {
        Ok(Ok(got)) => self.prepend(got),
        Err(TryRecvError::Empty) => {}
        // not the stream's failure: the logs read on, and their place stays
        Ok(Err(_)) | Err(TryRecvError::Disconnected) => self.older = Older::Failed,
      }
    }

    self.settle();
    let held = self.text.rows.len();
    let Some(first) = self.text.rows.front().map(|x| x.at) else { return };
    let asked = self.sources.iter().enumerate().filter(|(_, x)| !x.whole && x.failed.is_none());
    let asked: Vec<(usize, String)> = asked.map(|(i, x)| (i, x.id.clone())).collect();
    let wanted = matches!(self.older, Older::Maybe) && !asked.is_empty() && held < MOST;
    if wanted && self.top < 2 * self.page {
      let tail = held + held.max(TAIL).min(MOST - held);
      self.older = before(self.docker.clone(), asked, first, tail);
    }
  }

  /// Puts the older lines that came before those held.
  fn prepend(&mut self, got: Vec<(usize, Vec<Entry>, bool)>) {
    let mut each = vec![(vec![], true); self.sources.len()];
    for (i, x, whole) in got {
      each[i] = (x, whole);
    }

    let (lines, wholes) = merge(each);
    let asked = |x: &Source| !x.whole && x.failed.is_none();
    for (x, whole) in self.sources.iter_mut().zip(wholes) {
      x.whole = x.whole || asked(x) && whole;
    }

    self.older = if self.sources.iter().all(|x| x.whole) { Older::None } else { Older::Maybe };
    let mut text = Text::default();
    lines.iter().for_each(|(i, x)| text.feed(*i, x));
    let n = text.rows.len();
    text.rows.into_iter().rev().for_each(|x| self.text.rows.push_front(x));
    self.shift(n as isize);
    if self.home {
      (self.top, self.sub) = (0, 0);
      self.picked = self.picked.map(|_| (0, 0));
    }
  }

  /// The lines are `by` further in the list: older ones came before them, or the oldest went.
  /// The view stays on its line, or goes to the first when that one went.
  fn shift(&mut self, by: isize) {
    (self.top, self.sub) = self.top.checked_add_signed(by).map_or((0, 0), |x| (x, self.sub));

    // the selection goes with its lines, as far as they are kept
    let moved = |x: usize| x.checked_add_signed(by);
    self.picked = match self.picked.map(|(a, b)| (moved(a), moved(b))) {
      Some((Some(a), Some(b))) => Some((a, b)),
      Some((Some(x), None) | (None, Some(x))) => Some((0, x)),
      _ => None,
    };
  }

  /// A click on a line selects it; with Shift, the lines from the selection's start to it.
  pub fn press(&mut self, at: Position, shift: bool) {
    if !self.rows.contains(at) {
      return;
    }

    self.moved();
    let Some(line) = self.line_at(at.y) else { return };
    self.picked = match (self.picked, shift) {
      (Some((from, _)), true) => Some((from, line)),
      _ => Some((line, line)),
    };
  }

  /// The mouse held down takes the selection to the line under it; above or below the rows it
  /// moves the view a row that way, and the selection to the line that comes.
  pub fn drag(&mut self, at: Position) {
    let Some((from, _)) = self.picked else { return };
    self.moved();
    let line = if at.y < self.rows.y {
      self.scroll(-1);
      Some(self.top)
    } else if at.y >= self.rows.bottom() {
      self.scroll(1);
      self.screen().2.checked_sub(1)
    } else {
      self.line_at(at.y)
    };

    if let Some(line) = line {
      self.picked = Some((from, line));
    }
  }

  /// Moves the selected line by `by` lines, and the view to it; with `extend` the selection's
  /// start stays. With none, the last line on screen is selected first.
  fn step(&mut self, by: isize, extend: bool) {
    self.settle();
    let Some(last) = self.text.rows.len().checked_sub(1) else { return };
    let Some((from, to)) = self.picked else {
      self.picked = self.screen().2.checked_sub(1).map(|x| (x, x));
      return;
    };

    // at the first or last line: the line shown again, then the view goes on into it when it
    // is taller than the screen
    let next = to.saturating_add_signed(by).min(last);
    if next == to && !extend {
      self.picked = Some((to, to));
      let view = (self.top, self.sub);
      self.reveal(to);
      if (self.top, self.sub) == view {
        self.scroll(by);
      }

      return;
    }

    self.picked = Some((if extend { from } else { next }, next));
    self.reveal(next);
  }

  /// Moves the view the least that shows line `i` whole: from its start when it is above the
  /// view or longer than the screen, else to its end on the last row.
  fn reveal(&mut self, i: usize) {
    let (view, h) = ((self.top, self.sub), self.height(i));
    (self.top, self.sub) = if (i, 0) < view {
      (i, 0)
    } else if h >= self.page {
      view.max((i, 0))
    } else {
      let (mut top, mut rows) = (i, h);
      while rows < self.page && top > 0 {
        top -= 1;
        rows += self.height(top);
      }

      view.max((top, rows.saturating_sub(self.page)))
    };

    self.clamp();
    self.follow = (self.top, self.sub) == self.last();
  }

  /// Lets go of the selection; whether there was one.
  pub fn unpick(&mut self) -> bool {
    self.picked.take().is_some()
  }

  /// The line on the screen's row `y`.
  fn line_at(&self, y: u16) -> Option<usize> {
    self.shown.get(usize::from(y.checked_sub(self.rows.y)?)).copied()
  }

  /// The lines selected, whole, as the screen shows them: with their times when it does.
  fn copied(&self) -> Option<String> {
    let (a, b) = self.picked?;
    let last = self.text.rows.len().checked_sub(1)?;
    let lines = (a.min(b)..=a.max(b).min(last)).map(|i| {
      let line = self.line(i);
      line.spans.iter().map(|x| x.content.as_ref()).collect::<String>()
    });

    Some(lines.collect::<Vec<_>>().join("\n"))
  }

  /// The view moves: it is not on its way to the first line any more, and a read of older
  /// lines that failed may be tried again.
  fn moved(&mut self) {
    self.home = false;
    if let Older::Failed = self.older {
      self.older = Older::Maybe;
    }
  }

  /// A key on the logs. The arrows move the selected line, the first time from the last one on
  /// screen; with Shift they take the selection on from where it started. While a line is
  /// selected, a page and `g`/`G` move it too; else they move the view.
  pub fn handle_key(&mut self, code: KeyCode, shift: bool) -> Action {
    let page = self.page.max(1) as isize;
    let picked = self.picked.is_some();
    self.moved();
    match code {
      KeyCode::Char('c') => return self.copied().map_or(Action::None, Action::Copy),
      // the rows change: the view stays on its line
      KeyCode::Char('w') => (self.wraps, self.wide, self.sub) = (!self.wraps, usize::MAX, 0),
      KeyCode::Char('t') => (self.times, self.wide, self.sub) = (!self.times, usize::MAX, 0),
      KeyCode::Up | KeyCode::Char('k') => self.step(-1, shift),
      KeyCode::Down | KeyCode::Char('j') => self.step(1, shift),
      KeyCode::PageUp if picked => self.step(-page, shift),
      KeyCode::PageDown if picked => self.step(page, shift),
      KeyCode::PageUp => self.scroll(-page),
      KeyCode::PageDown => self.scroll(page),
      // on to the first line as older ones come
      KeyCode::Char('g') => {
        match picked {
          true => self.step(isize::MIN, false),
          false => (self.top, self.sub, self.follow) = (0, 0, self.last() == (0, 0)),
        }

        self.home = true;
      }
      // the end follows: a last line taller than the screen shows its end
      KeyCode::Char('G') => {
        if picked {
          self.step(isize::MAX, false);
        }

        self.follow = true;
      }
      _ => {}
    }

    Action::None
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

    if !self.wraps {
      return 1;
    }

    if self.text.rows[i].height == 0 {
      self.text.rows[i].height = wrap(&self.line(i), self.room, usize::MAX).len();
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

  /// Puts the view where it is to be: at the end while it follows.
  fn settle(&mut self) {
    match self.follow {
      true => (self.top, self.sub) = self.last(),
      false => self.clamp(),
    }
  }

  /// Line `i` as it shows: among the lines of several containers after its container's tag,
  /// and after its time when the times show.
  fn line(&self, i: usize) -> Line<'static> {
    let held = &self.text.rows[i];
    let mut spans = vec![];
    if self.sources.len() > 1 {
      let w = self.sources.iter().map(|x| x.tag.chars().count()).max().unwrap_or(0);
      let tag = self.sources.get(held.from).map_or("", |x| x.tag.as_str());
      let color = TAGS[held.from % TAGS.len()];
      spans.extend([Span::styled(format!("{tag:<w$}"), Style::new().fg(color)), dim(" │ ")]);
    }

    if self.times {
      let (at, nanos) = held.at;
      spans.push(dim(format!("{}.{:03} ", fmt_time(at, true), nanos / 1_000_000)));
    }

    if spans.is_empty() {
      return held.line.clone();
    }

    spans.extend(held.line.spans.iter().cloned());
    Line::from(spans)
  }

  /// The rows from row `sub` of line `top` on, a page at most, the line of each, and the line
  /// after the last.
  fn screen(&self) -> (Vec<Line<'static>>, Vec<usize>, usize) {
    let (mut out, mut lines, mut i) = (vec![], vec![], self.top);
    while out.len() < self.page && i < self.text.rows.len() {
      let skip = if i == self.top { self.sub } else { 0 };
      let line = self.line(i);
      match self.wraps {
        true => {
          let rows = wrap(&line, self.room, skip + self.page - out.len());
          out.extend(rows.into_iter().skip(skip).map(Line::from));
        }
        // the screen cuts it
        false => out.push(line),
      }

      lines.resize(out.len(), i);
      i += 1;
    }

    (out, lines, i)
  }

  /// Draws the logs under the page's top line: `parts` left, `about` right, and `note` in the
  /// place of where the view is when there is one.
  pub fn draw(
    &mut self,
    f: &mut Frame,
    parts: Vec<Span<'static>>,
    about: Vec<Span<'static>>,
    note: Span<'static>,
  ) {
    let area = f.area();
    let full = usize::from(area.width);
    let block = rule();
    let inner = block.inner(area);
    self.page = usize::from(inner.height).max(1);
    self.room = usize::from(inner.width);
    self.settle();
    let (rows, shown, end) = self.screen();
    // the rows from edge to edge, as a table's
    (self.shown, self.rows) = (shown, Rect { x: area.x, width: area.width, ..inner });

    // the lines are counted from the first one held: Docker doesn't say how many it has
    let more = if matches!(self.older, Older::None) { "" } else { "+" };
    let failed = self.sources.iter().find_map(|x| Some((&x.tag, x.failed.as_ref()?)));
    let at = match (failed, self.text.rows.len()) {
      (Some((tag, e)), _) if self.sources.len() > 1 => {
        warn(format!("Cannot read the logs of {tag}: {e}"))
      }
      (Some((_, e)), _) => warn(format!("Cannot read the logs: {e}")),
      (None, 0) if !self.read => Span::default(),
      (None, 0) => faint("no lines"),
      (None, n) => faint(format!("lines {}–{end} of {n}{more}", self.top + 1)),
    };

    let at = if note.content.is_empty() { at } else { note };

    // narrow, the keys but the last give way to where the view is, then that to the last key
    let mut keys = vec![("t", "time"), ("w", "wrap")];
    keys.extend((!self.follow).then_some(("G", "end")));
    keys.extend(self.picked.map(|_| ("c", "copy")));
    keys.push(("esc", "close"));

    let room = |keys: &[(&'static str, &'static str)]| {
      full.saturating_sub(9 + hints(keys).iter().map(Span::width).sum::<usize>())
    };

    while keys.len() > 1 && room(&keys) < at.width().max(8) {
      keys.remove(0);
    }

    let low = room(&keys);
    let mut block = block.title(left(parts)).title_bottom(right(hints(&keys)));
    if low >= 8 && !at.content.is_empty() {
      block = block.title_bottom(left(fit(vec![at], low)));
    }

    if !about.is_empty() {
      block = block.title(right(about));
    }

    f.render_widget(block, area);
    f.render_widget(Paragraph::new(rows), inner);
    if let Some((a, b)) = self.picked {
      for (y, line) in self.shown.iter().enumerate() {
        if (a.min(b)..=a.max(b)).contains(line) {
          let row = Rect { y: self.rows.y + y as u16, height: 1, ..self.rows };
          f.buffer_mut().set_style(row.intersection(area), SELECTED);
        }
      }
    }

    if self.text.rows.is_empty() && self.failed().is_none() {
      let why = match (self.read, self.ended()) {
        (false, _) => "reading…",
        (true, true) => "no logs",
        (true, false) => "no logs yet",
      };

      let [mid] = Layout::vertical([Constraint::Length(1)]).flex(Flex::Center).areas(inner);
      f.render_widget(Line::from(dim(why)).centered(), mid);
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
    for x in &self.sources {
      let _ = x.stream.shutdown(Shutdown::Both);
    }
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
  use std::path::PathBuf;
  use std::sync::atomic::Ordering;
  use std::time::{Duration, Instant};

  use ratatui::Terminal;
  use ratatui::backend::TestBackend;
  use ratatui::buffer::Buffer;
  use ratatui::crossterm::event::{MouseButton, MouseEventKind};

  use super::super::docker::tests::{Fake, fake, json, logged, recorded};
  use super::super::tests::{click, color_of, linked, press, screen, settle};
  use super::super::widgets::DIM;
  use super::super::{Action, App, Msg, Tab};
  use super::*;

  /// A view on `rx` with no Docker behind, its last lines read.
  fn view(rx: Receiver<(usize, Got)>) -> Logs {
    let d = Docker::new(PathBuf::from("/nowhere"));
    let mut x = Logs::new(&d, "web", rx, mpsc::sync_channel(1).0);
    x.sources.push(source("0a1b", ""));
    (x.read, x.older) = (true, Older::None);
    x
  }

  /// A container of the view with no stream behind.
  fn source(id: &str, tag: &str) -> Source {
    Source {
      id: id.into(),
      tag: tag.into(),
      stream: UnixStream::pair().unwrap().0,
      ended: false,
      failed: None,
      seen: None,
      tail: None,
      early: vec![],
      whole: true,
    }
  }

  /// A view of what a stream brought so far.
  fn logs(text: &[u8]) -> Logs {
    let mut x = view(mpsc::sync_channel(1).1);
    feed(&mut x, text);
    x
  }

  fn feed(x: &mut Logs, text: &[u8]) {
    x.take(&[(0, (None, text.to_vec()))]);
  }

  fn text(x: &Logs) -> Vec<String> {
    x.text.rows.iter().map(|x| x.line.to_string()).collect()
  }

  fn drawn(x: &mut Logs, width: u16, height: u16) -> Buffer {
    let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
    let about = vec![Span::raw(x.name.clone()), dim(" · "), dim("○ exited 3d")];
    term.draw(|f| x.draw(f, vec![Span::raw("1 Logs")], about, Span::default())).unwrap();
    term.backend().buffer().clone()
  }

  fn shown(x: &mut Logs, width: u16, height: u16) -> Vec<String> {
    let buf = drawn(x, width, height);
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
      if x.failed().is_some() || if n > 0 { x.text.rows.len() >= n } else { x.ended() } {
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
    x.take(&[(0, (Some((7, 1)), b"a long ".to_vec())), (0, (Some((8, 0)), b"line\n".to_vec()))]);
    x.take(&[(0, (None, b"next\n".to_vec())), (0, (Some((9, 5)), b"last\n".to_vec()))]);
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

    // one who reads above keeps them, and the place
    (x.top, x.follow) = (500, false);
    feed(&mut x, b"more\nand more\n");
    assert_eq!((x.text.rows.len(), x.top, text(&x)[500].as_str()), (KEEP + 2, 500, "line 550"));
    x.follow = true;
    feed(&mut x, b"the last\n");
    assert_eq!((x.text.rows.len(), x.top, text(&x)[497].as_str()), (KEEP, 497, "line 550"));
    x.shift(-600);
    assert_eq!((x.top, x.sub), (0, 0));

    // a frame takes what a channel holds and no more, so a fast stream leaves the keys their turn
    let (tx, rx) = mpsc::channel();
    let mut x = view(rx);
    (0..AHEAD + 5)
      .for_each(|i| tx.send((0, Got::New(vec![(None, format!("{i}\n").into())]))).unwrap());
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

    // the view starts anew: at the end, older lines to ask for again
    let (tx, rx) = mpsc::channel();
    let mut x = view(rx);
    feed(&mut x, b"old 1\nold 2\n");
    (x.top, x.follow) = (1, false);
    tx.send((0, Got::Anew)).unwrap();
    tx.send((0, Got::New(vec![e(9, "new\n")]))).unwrap();
    x.pump();
    assert_eq!(
      (text(&x), x.sources[0].seen, x.follow),
      (vec!["new".into()], Some(((9, 0), 1)), true)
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
    assert!(x.failed().is_none() && matches!(x.older, Older::Failed));
    assert_eq!(shown(&mut x, 40, 7)[6], "── lines 1–1 of 1+ ─ wrap | esc close ──");
    x.scroll(-1);
    x.pump();
    assert!(matches!(x.older, Older::Asked(_)));
    failed(&mut x);
    x.handle_key(KeyCode::Char('g'), false);
    assert!(matches!(x.older, Older::Maybe));
  }

  #[test]
  fn follows_the_end_until_a_move() {
    let many: String = (1..=100).map(|i| format!("line {i}\n")).collect();
    let mut x = logs(many.as_bytes());
    let rows = shown(&mut x, 60, 12);
    assert!(rows[0].starts_with("── 1 Logs ──") && rows[0].ends_with("── web · ○ exited 3d ──"));
    assert!(rows[1].starts_with(" line 91 ") && rows[10].starts_with(" line 100 "), "{rows:#?}");
    assert!(rows[11].starts_with("── lines 91–100 of 100 ──"), "{}", rows[11]);
    assert!(rows[11].ends_with("── time | wrap | esc close ──"), "{}", rows[11]);
    // the thumb over the right border, at the end
    let thumb = |x: &mut Logs| {
      let buf = drawn(x, 60, 12);
      (1..11).filter(|&y| buf[(59, y)].symbol() == "┃").collect::<Vec<u16>>()
    };
    assert_eq!(thumb(&mut x), [10]);

    // new lines move the view while it is at the end
    feed(&mut x, b"line 101\n");
    assert!(shown(&mut x, 60, 12)[10].starts_with(" line 101 "));

    // a move up stops it; the lines that come wait below, `G` is the way back to them
    x.scroll(-1);
    assert!(!x.follow);
    feed(&mut x, b"line 102\nline 103\n");
    let rows = shown(&mut x, 60, 12);
    assert!(rows[1].starts_with(" line 91 ") && rows[11].starts_with("── lines 91–100 of 103 ──"));
    assert!(rows[11].ends_with("── time | wrap | G end | esc close ──"), "{}", rows[11]);
    // nothing selected, a page and `g` move the view
    for (key, top) in [
      (KeyCode::PageUp, 81),
      (KeyCode::PageDown, 91),
      (KeyCode::Char('g'), 1),
      (KeyCode::PageDown, 11),
    ] {
      assert_eq!(x.handle_key(key, false), Action::None);
      assert!(
        shown(&mut x, 60, 12)[1].starts_with(&format!(" line {top} ")) && !x.follow,
        "{key:?}"
      );
    }

    // `G`, or a move down to the end, follows again
    x.handle_key(KeyCode::Char('G'), false);
    feed(&mut x, b"line 104\n");
    assert!(shown(&mut x, 60, 12)[10].starts_with(" line 104 ") && x.follow);
    x.scroll(-3);
    assert!(shown(&mut x, 60, 12)[10].starts_with(" line 101 ") && !x.follow);
    x.scroll(3);
    feed(&mut x, b"line 105\n");
    assert!(shown(&mut x, 60, 12)[10].starts_with(" line 105 ") && x.follow);
    x.handle_key(KeyCode::PageDown, false);
    assert!(x.follow);

    // nothing is selected: `c` copies nothing, and the other keys do nothing
    for key in [
      KeyCode::Char('c'),
      KeyCode::Left,
      KeyCode::Char('h'),
      KeyCode::Right,
      KeyCode::Char('l'),
      KeyCode::Enter,
      KeyCode::Char('d'),
      KeyCode::Char(' '),
      KeyCode::Char('?'),
    ] {
      assert_eq!(x.handle_key(key, false), Action::None, "{key:?}");
    }
  }

  #[test]
  fn shows_times_and_wraps_on_a_key() {
    let mut x = view(mpsc::sync_channel(1).1);
    let (one, two) = (1_797_312_543, 1_797_312_544);
    x.take(&[
      (0, (Some((one, 5_000_000)), b"one\n".to_vec())),
      (0, (Some((two, 0)), b"two\n".to_vec())),
    ]);
    let rows = shown(&mut x, 40, 6);
    assert_eq!((rows[1].trim_end(), rows[2].trim_end()), (" one", " two"));

    // `t`: the time Docker took each line at, dim, to the millisecond, in the Mac's zone
    x.handle_key(KeyCode::Char('t'), false);
    let rows = shown(&mut x, 40, 6);
    assert_eq!(rows[1].trim_end(), format!(" {}.005 one", fmt_time(one, true)));
    assert_eq!(rows[2].trim_end(), format!(" {}.000 two", fmt_time(two, true)));
    let buf = drawn(&mut x, 40, 6);
    assert_eq!((buf[(1, 1)].fg, buf[(25, 1)].fg), (DIM, Color::Reset));
    x.handle_key(KeyCode::Char('t'), false);
    assert_eq!(shown(&mut x, 40, 6)[1].trim_end(), " one");

    // a long line is cut at the edge; `w` wraps it, and again cuts it
    let long = "GET /orders/1 200 took a long while to answer";
    let mut x = logs(format!("short\n{long}\nlast\n").as_bytes());
    let lines = |x: &mut Logs| -> Vec<String> {
      let rows = shown(x, 23, 5);
      rows[1..4].iter().map(|x| x.trim_end_matches([' ', '┃']).to_string()).collect()
    };
    assert_eq!(lines(&mut x), [" short", " GET /orders/1 200 too", " last"]);
    x.handle_key(KeyCode::Char('w'), false);
    assert_eq!(lines(&mut x), [" took a long while to", " answer", " last"]);
    x.handle_key(KeyCode::Char('w'), false);
    assert_eq!(lines(&mut x), [" short", " GET /orders/1 200 too", " last"]);
  }

  #[test]
  fn wraps_a_line_wider_than_the_screen() {
    let mut x =
      logs(b"short\n\x1b[31mGET /orders/1 200 took a long while to answer\x1b[0m\nlast\n");
    x.handle_key(KeyCode::Char('w'), false);
    let rows = shown(&mut x, 23, 8);
    let want = [" short", " GET /orders/1 200", " took a long while to", " answer", " last"];
    for (i, line) in want.iter().enumerate() {
      assert_eq!(rows[1 + i].trim_end(), *line);
    }

    // narrow, the keys but the last give way to where the view is, then that does
    assert_eq!(rows[7], "────────── esc close ──");
    let low = shown(&mut x, 34, 8).remove(7);
    assert_eq!(low, "── lines 1–3 of 3 ─── esc close ──");
    let low = shown(&mut x, 48, 8).remove(7);
    assert!(
      low.starts_with("── lines 1–3 of 3 ──") && low.ends_with("── time | wrap | esc close ──")
    );
    assert_eq!(x.text.rows[1].line.spans[0].style.fg, Some(Color::Red));

    // rows scroll one by one into a wrapped line; the end stays at the bottom
    let rows = shown(&mut x, 23, 4);
    assert!(rows[1].starts_with(" answer ") && rows[2].starts_with(" last "), "{rows:#?}");
    x.scroll(-1);
    let rows = shown(&mut x, 23, 4);
    assert!(
      rows[1].starts_with(" took a long while to") && rows[2].starts_with(" answer "),
      "{rows:#?}"
    );
    x.handle_key(KeyCode::Char('g'), false);
    assert!(shown(&mut x, 23, 4)[1].starts_with(" short "));

    // tiny and empty, nothing breaks
    for (w, h) in [(1, 1), (3, 2), (8, 3)] {
      shown(&mut x, w, h);
      x.scroll(-1);
    }

    let mut none = logs(b"");
    let rows = shown(&mut none, 40, 7);
    assert!(rows[3].trim() == "no logs yet" && rows[6].starts_with("── no lines ─"), "{rows:#?}");
    none.sources[0].ended = true;
    none.scroll(5);
    assert_eq!(shown(&mut none, 40, 7)[3].trim(), "no logs");

    // before the last lines came
    none.read = false;
    let rows = shown(&mut none, 40, 7);
    assert!(rows[3].trim() == "reading…" && rows[6].starts_with("─────────"), "{rows:#?}");
  }

  #[test]
  fn reads_both_of_dockers_streams() {
    let f = fake(recorded());

    // a TTY's raw stream, with the colors it wrote and without the times Docker adds
    let mut tty = Logs::open(&f.docker, "notes", &[("tty".into(), String::new())]).unwrap();
    pump(&mut tty, 0);
    let rows = shown(&mut tty, 60, 14);
    assert_eq!((rows[1].trim_end(), rows[11].trim_end()), (" note 1", " note 11"));
    assert!(rows[13].starts_with("── lines 1–11 of 11 ──") && tty.ended());
    assert_eq!(tty.text.rows[0].line.spans[0].style.fg, Some(Color::Green));
    assert_eq!(tty.text.rows[10].at, (1_797_312_543, 111_039_254));

    // stdout and stderr in frames, in the order they came: the last lines at once, then the
    // stream, whose first lines the view has
    let mut api = Logs::open(&f.docker, "shop-api-1", &[("0a1b".into(), String::new())]).unwrap();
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
    let mut gone = Logs::open(&f.docker, "gone", &[("gone".into(), String::new())]).unwrap();
    pump(&mut gone, 0);
    let low = shown(&mut gone, 80, 6).remove(5);
    assert!(low.starts_with("── Cannot read the logs: No such container: gone ──"), "{low}");

    // and not asked for again at every key and every change, as logs that ended are
    for _ in 0..500 {
      gone.pump();
      if gone.ended() {
        break;
      }

      thread::sleep(Duration::from_millis(10));
    }

    assert!(gone.ended() && gone.follow && gone.waiting().is_empty());
    assert_eq!(asked(&f).len(), 1);
  }

  #[test]
  fn merges_the_logs_of_several_containers() {
    // a busy container's last 1000 lines; a calm one's three, two of them older than those
    let f = fake(vec![
      ("~/busy/logs?stdout=1&stderr=1&timestamps=1&tail=1000", logged(1001..=2000)),
      ("~/busy/logs", logged(1..=2000)),
      ("~/calm/logs", logged(999..=1001)),
    ]);
    let all = [("busy".to_string(), "api".to_string()), ("calm".to_string(), "db".to_string())];
    let mut x = Logs::open(&f.docker, "shop", &all).unwrap();
    pump(&mut x, 1001);
    let lines = |x: &Logs, at: std::ops::Range<usize>| {
      x.text.rows.range(at).map(|x| (x.from, x.line.to_string())).collect::<Vec<_>>()
    };

    // from the first line both have on, by time, each after its container's tag
    let line = |from: usize, i: usize| (from, format!("line {i}"));
    assert_eq!(lines(&x, 0..2), [line(0, 1001), line(1, 1001)]);
    let rows = shown(&mut x, 40, 5);
    assert!(rows[3].starts_with(" api │ line 2000 "), "{rows:#?}");
    x.scroll(-1000);
    assert!(shown(&mut x, 40, 5)[2].starts_with(" db  │ line 1001 "));

    // older ones come of both, in the order of their times
    x.handle_key(KeyCode::Char('g'), false);
    pump(&mut x, 2003);
    let want = [line(0, 999), line(1, 999), line(0, 1000), line(1, 1000), line(0, 1001)];
    assert_eq!(lines(&x, 998..1003), want);
    assert!(shown(&mut x, 40, 5)[1].starts_with(" api │ line 1 "));
    for _ in 0..500 {
      x.pump();
      if !matches!(x.older, Older::Asked(_)) {
        break;
      }

      thread::sleep(Duration::from_millis(10));
    }

    assert!(matches!(x.older, Older::None) && x.text.rows.len() == 2003);

    // the tags in colors of their own
    let buf = drawn(&mut x, 40, 5);
    assert_eq!((buf[(1, 1)].fg, buf[(5, 1)].fg), (TAGS[0], DIM));
    let db = x.text.rows.iter().position(|x| x.from == 1).unwrap();
    assert_eq!(x.line(db).spans[0].style.fg, Some(TAGS[1]));

    // a line with no end yet shows as far as it is; another container's under it puts the
    // rest on a row of its own
    let mut x = view(mpsc::sync_channel(1).1);
    x.sources.push(source("1b2c", "db"));
    let e = |from: usize, text: &str| (from, (None, text.as_bytes().to_vec()));
    x.take(&[e(0, "one "), e(0, "two\n"), e(0, "thr"), e(1, "db\n"), e(0, "ee\n")]);
    assert_eq!(text(&x), ["one two", "thr", "db", "ee"]);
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
    let mut x = Logs::open(&f.docker, "api", &[("0a1b".into(), String::new())]).unwrap();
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
    x.handle_key(KeyCode::Char('g'), false);
    assert!(shown(&mut x, 60, 12)[1].starts_with(" line 501 "));
    pump(&mut x, 2500);
    let rows = shown(&mut x, 60, 12);
    assert!(rows[1].starts_with(" line 1 ") && rows[11].starts_with("── lines 1–10 of 2500 ──"));
    assert_eq!(asked(&f)[3], "stdout=1&stderr=1&timestamps=1&tail=4000");

    // Docker has no more: it is not asked again
    (0..3).for_each(|_| x.pump());
    assert!(matches!(x.older, Older::None) && asked(&f).len() == 4 && x.failed().is_none());

    // a log that grew by more than was asked for is asked for again, twice as long
    let f = fake(vec![("~tail=1000", logged(41..=1040)), ("~tail=2000", logged(1..=1040))]);
    let first = (1_797_310_800 + 41, 0);
    let mut x = view(mpsc::sync_channel(1).1);
    x.take(&[(0, (Some(first), b"line 41\n".to_vec()))]);
    x.older = before(f.docker.clone(), vec![(0, "0a1b".into())], first, 1000);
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
    x.sources[0].stream = ours;
    theirs.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
    x.pump();
    assert!(!x.ended() && theirs.read(&mut [0; 1]).is_err());

    // the container stopped and the view stays open: nothing of it holds Docker, or the VM
    // would never sleep under it
    tx.send((0, Got::End)).unwrap();
    x.pump();
    assert!(x.ended());
    assert_eq!(theirs.read(&mut [0; 1]).unwrap(), 0);
  }

  #[test]
  fn opens_over_the_tabs_and_closes_its_stream() {
    let t = Instant::now();
    let (mut a, f) = linked(recorded(), t);
    f.wait_open(1);

    // Enter on a container: its logs over the screen, on a connection of their own
    press(&mut a, &[KeyCode::Enter]);
    assert!(a.logs.is_some());
    settle(&mut a, t, |a| a.logs.as_ref().is_some_and(|x| x.text.rows.len() >= 10));
    f.wait_open(2);
    let rows = screen(&mut a, 100);
    assert!(rows[0].starts_with("── 1 Logs  2 Env"), "{}", rows[0]);
    assert!(rows[0].ends_with("── shop-api-1 · ● up now ──"), "{}", rows[0]);
    assert!(rows[1].starts_with(" GET /orders/"), "{}", rows[1]);
    assert!(rows[23].ends_with("── time | wrap | esc close ──"), "{}", rows[23]);
    assert_eq!(color_of(&mut a, "shop-api-1", "●"), Color::Green);

    // its keys move in it; the lists' keys and the arrows to the sides do nothing
    let keys = [KeyCode::Char('d'), KeyCode::Char(' '), KeyCode::Char('?')];
    assert_eq!(press(&mut a, &keys), Action::None);
    let keys = [KeyCode::Left, KeyCode::Char('h'), KeyCode::Right, KeyCode::Char('l')];
    assert_eq!(press(&mut a, &keys), Action::None);
    assert!(a.logs.is_some() && a.window.is_none() && !a.help && a.tab == Tab::Containers);

    // a window over the logs takes their clicks
    let down = MouseEventKind::Down(MouseButton::Left);
    a.refuse("Cannot stop", "shop-web-1: no".into());
    screen(&mut a, 100);
    let ok = a.hits.answers[0].as_position();
    assert_eq!(click(&mut a, down, ok), Action::None);
    assert!(a.window.is_none() && a.logs.is_some());

    // Esc or `q` closes it, and its connection: only the events hold Docker
    for close in [KeyCode::Esc, KeyCode::Char('q'), KeyCode::Char('й')] {
      assert_eq!(press(&mut a, &[close]), Action::None);
      assert!(a.logs.is_none(), "{close:?}");
      f.wait_open(1);
      press(&mut a, &[KeyCode::Enter]);
      settle(&mut a, t, |a| a.logs.as_ref().is_some_and(|x| x.read));
      f.wait_open(2);
    }

    // its container removed meanwhile: the title says so
    let api = a.logs.as_ref().unwrap().ids().next().unwrap().to_string();
    a.containers.retain(|x| x.id != api);
    assert!(screen(&mut a, 100)[0].ends_with("── shop-api-1 · removed ──"));
    press(&mut a, &[KeyCode::Esc]);

    // the other tabs have none, and `→` opens nothing
    press(&mut a, &[KeyCode::Char('3'), KeyCode::Enter, KeyCode::Char('1'), KeyCode::Right]);
    assert!(a.logs.is_none());
  }

  #[test]
  fn reads_on_when_the_container_runs_again() {
    let t = Instant::now();
    let (mut a, f) = linked(recorded(), t);
    f.hold.store(false, Ordering::SeqCst);
    press(&mut a, &[KeyCode::Enter]);
    settle(&mut a, t, |a| a.logs.as_ref().is_some_and(|x| x.ended()));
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
    assert!(a.logs.as_ref().is_some_and(|x| !x.ended()));
    settle(&mut a, t, |a| a.logs.as_ref().is_some_and(|x| x.ended()));
    assert_eq!((streams(&f), asked(&f).len()), (2, 3));
    assert_eq!(a.logs.as_ref().map(|x| x.text.rows.len()), Some(12));

    // one who reads above the end keeps the place, whatever the container does meanwhile
    press(&mut a, &[KeyCode::PageUp]);
    let place = |a: &App| a.logs.as_ref().map(|x| (x.follow, x.top, x.text.rows.len()));
    let before = place(&a);
    let same = (a.containers.clone(), a.images.clone(), a.volumes.clone());
    a.take(Msg::Lists(Ok(same)), t);
    assert_eq!((streams(&f), place(&a)), (2, before));
    assert_eq!(before, Some((false, 10, 12)));

    // and reads on with `G`
    press(&mut a, &[KeyCode::Char('G')]);
    settle(&mut a, t, |a| a.logs.as_ref().is_some_and(|x| x.ended()));
    assert_eq!(streams(&f), 3);
  }
}
