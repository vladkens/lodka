// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! The container page Enter opens over the tabs: its logs, its environment, its processes and
//! what else Docker says of it, each a part with a number on the top line, as the tabs have.

use std::time::Instant;
use std::{io, thread};

use ratatui::Frame;
use ratatui::crossterm::event::KeyCode;
use ratatui::layout::{Constraint, Flex, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use super::docker::{self, Container, Inspect, Top};
use super::widgets::{
  DASH, DIM, dim, faint, fit, fmt_size, fmt_time, hints, left, right, rule, scrollbar, shorten_end,
  text, warn,
};
use super::{App, Msg, STATS, containers, numbered};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Part {
  #[default]
  Logs,
  Env,
  Processes,
  Info,
}

pub const PARTS: [(Part, &str); 4] =
  [(Part::Logs, "Logs"), (Part::Env, "Env"), (Part::Processes, "Processes"), (Part::Info, "Info")];

/// A part's rows: a table's header, the rows, and how many there are for the bottom line.
type Rows = (Option<Line<'static>>, Vec<Line<'static>>, Span<'static>);
/// The top line: the parts with where each is, and the container with its state.
type Title = (Vec<Span<'static>>, Vec<(Part, u16, u16)>, Vec<Span<'static>>);

/// The width of the labels on the Info part.
const LABEL: usize = 13;

/// What the page shows besides the logs: Docker's inspect, read as it opens and as the
/// container changes, and its processes, read every 2 s while their part is shown.
#[derive(Default)]
pub struct Page {
  pub part: Part,
  pub inspect: Option<Result<Inspect, String>>,
  pub top: Option<Result<Top, String>>,
  /// The processes are being read; when they were last asked for.
  pub topping: bool,
  pub topped: Option<Instant>,
  /// The first row on screen of the part shown, the rows it has and the rows the screen holds.
  offset: usize,
  len: usize,
  height: usize,
}

impl Page {
  /// Moves the part shown, as the logs move: by a row, a page, to the first or last row.
  /// Esc closes the page.
  pub fn handle_key(&mut self, code: KeyCode) -> bool {
    let page = self.height.max(1);
    let last = self.len.saturating_sub(self.height);
    self.offset = match code {
      KeyCode::Esc => return true,
      KeyCode::Up | KeyCode::Char('k') => self.offset.saturating_sub(1),
      KeyCode::Down | KeyCode::Char('j') => self.offset + 1,
      KeyCode::PageUp => self.offset.saturating_sub(page),
      KeyCode::PageDown => self.offset + page,
      KeyCode::Char('g') => 0,
      KeyCode::Char('G') => last,
      _ => self.offset,
    }
    .min(last);
    false
  }

  pub fn scroll(&mut self, by: isize) {
    let last = self.len.saturating_sub(self.height);
    self.offset = self.offset.saturating_add_signed(by).min(last);
  }

  pub fn show(&mut self, part: Part) {
    (self.part, self.offset) = (part, 0);
  }
}

impl App {
  /// The container of the open page.
  fn paged(&self) -> Option<&Container> {
    let logs = self.logs.as_ref()?;
    self.containers.iter().find(|x| x.id == logs.id)
  }

  /// Reads Docker's inspect of the page's container on a thread.
  pub fn inspect_page(&mut self) {
    let Some(logs) = &self.logs else { return };
    let (d, tx, id) = (self.docker.clone(), self.tx.clone(), logs.id.clone());
    thread::spawn(move || _ = tx.send(Msg::Inspect(id.clone(), d.inspect(&id))));
  }

  /// What Docker says of the container of `id`, if its page is still open.
  pub fn inspected(&mut self, id: &str, x: io::Result<Inspect>) {
    if self.logs.as_ref().is_some_and(|x| x.id == id) {
      self.inside.inspect = Some(x.map_err(|e| e.to_string()));
    }
  }

  pub fn topped(&mut self, id: &str, x: io::Result<Top>) {
    self.inside.topping = false;
    if self.logs.as_ref().is_some_and(|x| x.id == id) {
      self.inside.top = Some(x.map_err(|e| e.to_string()));
    }
  }

  /// Reads the processes of the page's container on a thread, every 2 s while their part shows
  /// and the container runs.
  pub fn top_page(&mut self, now: Instant) {
    let up = self.paged().is_some_and(Container::up);
    let page = &mut self.inside;
    let due = page.topped.is_none_or(|x| now.saturating_duration_since(x) >= STATS);
    if page.part != Part::Processes || !up || page.topping || !due {
      return;
    }

    let Some(logs) = &self.logs else { return };
    (page.topping, page.topped) = (true, Some(now));
    let (d, tx, id) = (self.docker.clone(), self.tx.clone(), logs.id.clone());
    thread::spawn(move || _ = tx.send(Msg::Top(id.clone(), d.top(&id))));
  }

  /// The top line: the parts left, the container with its state right; its name gives way
  /// first, then the names of the other parts.
  fn page_title(&self, width: usize) -> Title {
    let state = match self.paged() {
      Some(c) => containers::state(c, self.at),
      None => vec![dim("removed")],
    };

    let name = self.logs.as_ref().map_or("", |x| x.name.as_str());
    let wide = numbered(&PARTS, self.inside.part, true).0.iter().map(Span::width).sum::<usize>();
    let (parts, places) = numbered(&PARTS, self.inside.part, 8 + wide <= width);
    let taken = 8 + parts.iter().map(Span::width).sum::<usize>();
    let state_w = 3 + state.iter().map(Span::width).sum::<usize>();
    let room = width.saturating_sub(taken + state_w);
    let mut about = vec![];
    if room >= 4 {
      about.extend([text(shorten_end(name, room)), dim(" · ")]);
      about.extend(state);
    }

    (parts, places, about)
  }

  /// The page: the logs, or another part's rows under the same top line.
  pub fn draw_page(&mut self, f: &mut Frame) {
    let area = f.area();
    let (parts, places, about) = self.page_title(usize::from(area.width));
    // a part starts after the corner and `─ `
    let place = |&(part, x, w): &(Part, u16, u16)| (part, Rect::new(area.x + 3 + x, area.y, w, 1));
    self.hits.parts = places.iter().map(place).collect();
    if self.inside.part == Part::Logs {
      if let Some(logs) = &mut self.logs {
        logs.draw(f, parts, about);
      }

      return;
    }

    let (head, rows, count) = self.part_rows(usize::from(area.width).saturating_sub(2));
    let keys = hints(&[("esc", "close")]);
    let low =
      usize::from(area.width).saturating_sub(9 + keys.iter().map(Span::width).sum::<usize>());
    let mut block = rule().title(left(parts)).title_bottom(right(keys));
    if !about.is_empty() {
      block = block.title(right(about));
    }

    if low >= 8 && !count.content.is_empty() {
      block = block.title_bottom(left(fit(vec![count], low)));
    }

    let inner = block.inner(area);
    f.render_widget(block, area);
    let body = match head {
      Some(head) => {
        f.render_widget(Paragraph::new(head), Rect { height: 1, ..inner });
        Rect { y: inner.y + 1, height: inner.height.saturating_sub(1), ..inner }
      }
      None => inner,
    };

    let page = &mut self.inside;
    (page.len, page.height) = (rows.len(), usize::from(body.height));
    page.offset = page.offset.min(page.len.saturating_sub(page.height));
    let shown: Vec<Line> = rows.into_iter().skip(page.offset).take(page.height).collect();
    if shown.is_empty() {
      let why = self.part_blank();
      let [mid] = Layout::vertical([Constraint::Length(1)]).flex(Flex::Center).areas(body);
      f.render_widget(Line::from(why).centered(), mid);
    }

    f.render_widget(Paragraph::new(shown), body);
    let bar = Rect { x: area.x, width: area.width, ..body };
    scrollbar(f, bar, self.inside.len, self.inside.offset);
  }

  /// What a part says with no rows: why there are none.
  fn part_blank(&self) -> Span<'static> {
    let failed = match self.inside.part {
      Part::Processes => self.inside.top.as_ref().and_then(|x| x.as_ref().err()),
      _ => self.inside.inspect.as_ref().and_then(|x| x.as_ref().err()),
    };

    match (self.inside.part, failed) {
      (_, Some(e)) => warn(format!("Docker: {e}")),
      (Part::Processes, None) if !self.paged().is_some_and(Container::up) => dim("not running"),
      (Part::Processes, None) if self.inside.top.is_none() => dim("reading…"),
      (Part::Processes, None) => dim("no processes"),
      (Part::Env, None) if self.inside.inspect.is_some() => dim("no variables"),
      _ => dim("reading…"),
    }
  }

  /// The rows of the part shown in `room` columns: a header for a table, the rows, and how
  /// many there are for the bottom line.
  fn part_rows(&self, room: usize) -> Rows {
    let inspect = self.inside.inspect.as_ref().and_then(|x| x.as_ref().ok());
    match self.inside.part {
      Part::Env => {
        let Some(x) = inspect else { return (None, vec![], Span::default()) };
        env_rows(&x.config.env, room)
      }
      Part::Processes => match (&self.inside.top, self.paged().is_some_and(Container::up)) {
        (Some(Ok(top)), true) => top_rows(top, room),
        _ => (None, vec![], Span::default()),
      },
      Part::Info => match (self.paged(), inspect) {
        (Some(c), Some(x)) => (None, info_rows(c, x, room), Span::default()),
        _ => (None, vec![], Span::default()),
      },
      Part::Logs => (None, vec![], Span::default()),
    }
  }
}

/// A table's header: bold dim names, as the tabs' headers.
fn head(cells: Vec<String>) -> Line<'static> {
  let style = Style::new().fg(DIM).add_modifier(Modifier::BOLD);
  Line::from(cells.into_iter().map(|x| Span::styled(x, style)).collect::<Vec<_>>())
}

/// The environment, a variable a row: its name, then its value cut to the screen.
fn env_rows(env: &[String], room: usize) -> Rows {
  let pairs: Vec<(&str, &str)> = env.iter().map(|x| x.split_once('=').unwrap_or((x, ""))).collect();
  let w = pairs.iter().map(|x| x.0.chars().count()).max().unwrap_or(0).clamp(4, 40);
  let rest = room.saturating_sub(w + 2);
  let rows = pairs
    .iter()
    .map(|(k, v)| {
      Line::from(vec![text(format!("{:<w$}  ", shorten_end(k, w))), text(shorten_end(v, rest))])
    })
    .collect();
  let n = pairs.len();
  let count = faint(format!("{n} {}", if n == 1 { "variable" } else { "variables" }));
  (Some(head(vec![format!("{:<w$}  ", "NAME"), "VALUE".into()])), rows, count)
}

/// The processes, one a row: pid, user, memory, how long it runs, its command line.
fn top_rows(top: &Top, room: usize) -> Rows {
  let rows: Vec<[String; 5]> = top
    .processes
    .iter()
    .filter(|x| x.len() >= 5)
    .map(|x| {
      let mem = docker::rss(&x[2]).map_or(DASH.to_string(), fmt_size);
      [x[0].clone(), x[1].clone(), mem, x[3].clone(), x[4..].join(" ")]
    })
    .collect();
  let widest = |i: usize, name: &str| {
    rows.iter().map(|x| x[i].chars().count()).chain([name.len()]).max().unwrap_or(0)
  };
  let (pid, user, mem, up) =
    (widest(0, "PID"), widest(1, "USER"), widest(2, "MEM"), widest(3, "UP"));
  let rest = room.saturating_sub(pid + user + mem + up + 8);
  let lines = rows
    .iter()
    .map(|x| {
      let cells = format!("{:>pid$}  {:<user$}  {:>mem$}  {:>up$}  ", x[0], x[1], x[2], x[3]);
      Line::from(vec![text(cells), text(shorten_end(&x[4], rest))])
    })
    .collect();
  let header = format!("{:>pid$}  {:<user$}  {:>mem$}  {:>up$}  ", "PID", "USER", "MEM", "UP");
  let n = rows.len();
  let count = faint(format!("{n} {}", if n == 1 { "process" } else { "processes" }));
  (Some(head(vec![header, "COMMAND".into()])), lines, count)
}

/// What Docker says of a container that its row and panel don't: a label, then the value,
/// one a row for what has several.
fn info_rows(c: &Container, x: &Inspect, room: usize) -> Vec<Line<'static>> {
  let rest = room.saturating_sub(LABEL);
  let or_dash = |x: String| if x.is_empty() { DASH.to_string() } else { x };
  let time =
    |t: &str| docker::epoch(t).filter(|&x| x > 0).map_or(DASH.to_string(), |x| fmt_time(x, true));
  let command =
    x.config.entrypoint.iter().chain(&x.config.cmd).cloned().collect::<Vec<_>>().join(" ");
  let restart = match (
    x.host_config.restart_policy.name.as_str(),
    x.host_config.restart_policy.maximum_retry_count,
  ) {
    ("" | "no", _) => "no".to_string(),
    ("on-failure", n) if n > 0 => format!("on-failure, {n} times at most"),
    (name, _) => name.to_string(),
  };
  let restart = match x.restart_count {
    0 => restart,
    n => format!("{restart}, restarted {n} {}", if n == 1 { "time" } else { "times" }),
  };

  let health = x.state.health.as_ref().map(|h| match h.failing_streak {
    0 => h.status.clone(),
    n => format!("{}, {n} checks failed in a row", h.status),
  });
  let mut state = c.state.clone();
  if let Some(h) = health {
    state = format!("{state}, {h}");
  }

  if x.state.oom_killed {
    state.push_str(", killed out of memory");
  }

  let mounts: Vec<String> = c.mounts.iter().map(containers::mount).collect();

  let networks: Vec<String> = x
    .network_settings
    .networks
    .iter()
    .map(|(name, e)| match e.ip.as_str() {
      "" => name.clone(),
      ip => format!("{name}  {ip}"),
    })
    .collect();
  let labels: Vec<String> = x.config.labels.iter().map(|(k, v)| format!("{k}={v}")).collect();

  let one = vec![
    ("Image", vec![c.image.clone()]),
    ("Command", vec![or_dash(command)]),
    ("Working dir", vec![or_dash(x.config.working_dir.clone())]),
    ("User", vec![or_dash(x.config.user.clone())]),
    ("State", vec![state]),
    ("Restart", vec![restart]),
    ("Created", vec![fmt_time(c.created, true)]),
    ("Started", vec![time(&x.state.started_at)]),
    // a running one's is of the run before
    ("Finished", vec![if c.up() { DASH.to_string() } else { time(&x.state.finished_at) }]),
    ("Ports", c.published()),
    ("Mounts", mounts),
    ("Networks", networks),
    ("Labels", labels),
    ("ID", vec![c.id.clone()]),
  ];

  let mut out = vec![];
  for (label, values) in one {
    let values = if values.is_empty() { vec![DASH.to_string()] } else { values };
    for (i, v) in values.iter().enumerate() {
      let label = if i == 0 { label } else { "" };
      out.push(Line::from(vec![faint(format!("{label:<LABEL$}")), text(shorten_end(v, rest))]));
    }
  }

  out
}

#[cfg(test)]
mod tests {
  use std::time::{Duration, Instant};

  use ratatui::crossterm::event::{KeyCode, MouseButton, MouseEventKind};
  use ratatui::layout::Position;

  use super::super::docker::tests::recorded;
  use super::super::tests::{click, linked, press, row, screen, settle};
  use super::super::{Action, Tab};
  use super::*;

  /// The page of the selected container, open with what Docker says of it read.
  fn opened() -> (App, super::super::docker::tests::Fake, Instant) {
    let t = Instant::now();
    let (mut a, f) = linked(recorded(), t);
    press(&mut a, &[KeyCode::Enter]);
    settle(&mut a, t, |a| a.inside.inspect.is_some());
    (a, f, t)
  }

  #[test]
  fn opens_on_the_logs_with_the_parts_above() {
    let (mut a, _f, _) = opened();
    assert!(a.logs.is_some() && a.inside.part == Part::Logs && a.lends());
    let rows = screen(&mut a, 100);
    assert!(rows[0].starts_with("── 1 Logs  2 Env  3 Processes  4 Info ──"), "{}", rows[0]);
    assert!(rows[0].ends_with("── shop-api-1 · ● up now ──"), "{}", rows[0]);
    assert!(rows[23].ends_with("── time | wrap | esc close ──"), "{}", rows[23]);

    // narrow, the name gives way first, then the names of the other parts
    let top = screen(&mut a, 50).remove(0);
    assert!(top.starts_with("── 1 Logs  2 Env  3 Processes  4 Info ──"), "{top}");
    assert!(!top.contains("shop-api-1"), "{top}");
    let top = screen(&mut a, 30).remove(0);
    assert!(top.starts_with("── 1 Logs  2  3  4 ──"), "{top}");
  }

  #[test]
  fn numbers_tab_and_clicks_switch_the_parts() {
    let (mut a, _f, _) = opened();
    for (key, part) in [
      (KeyCode::Char('2'), Part::Env),
      (KeyCode::Tab, Part::Processes),
      (KeyCode::Tab, Part::Info),
      (KeyCode::Tab, Part::Logs),
      (KeyCode::BackTab, Part::Info),
      (KeyCode::Char('1'), Part::Logs),
    ] {
      press(&mut a, &[key]);
      assert_eq!(a.inside.part, part, "{key:?}");
    }

    // off the logs the mouse is the UI's: a click on a part shows it
    press(&mut a, &[KeyCode::Char('3')]);
    assert!(!a.lends());
    let top = screen(&mut a, 100).remove(0);
    let x = top[..top.find("2 Env").unwrap()].chars().count() as u16;
    click(&mut a, MouseEventKind::Down(MouseButton::Left), Position::new(x, 0));
    assert_eq!(a.inside.part, Part::Env);

    // the tabs stay as they were; Esc or q goes back to them, and opens on the logs again
    for close in [KeyCode::Esc, KeyCode::Char('q')] {
      assert_eq!(press(&mut a, &[close]), Action::None);
      assert!(a.logs.is_none() && a.tab == Tab::Containers, "{close:?}");
      press(&mut a, &[KeyCode::Enter, KeyCode::Char('4')]);
      assert_eq!(a.inside.part, Part::Info);
    }

    press(&mut a, &[KeyCode::Esc, KeyCode::Enter]);
    assert_eq!(a.inside.part, Part::Logs);
  }

  #[test]
  fn env_is_a_variable_a_row() {
    let (mut a, _f, _) = opened();
    press(&mut a, &[KeyCode::Char('2')]);
    let rows = screen(&mut a, 60);
    assert_eq!(rows[1].trim_end(), " NAME       VALUE");
    assert_eq!(rows[2].trim_end(), " PATH       /usr/local/bin:/usr/bin");
    assert_eq!(rows[3].trim_end(), " SHOP_MODE  dev");
    assert_eq!(rows[4].trim_end(), " EMPTY");
    assert!(rows[23].starts_with("── 3 variables ──"), "{}", rows[23]);
    assert!(rows[23].ends_with("── esc close ──"), "{}", rows[23]);

    // a long value is cut at the screen's edge
    let rows = screen(&mut a, 30);
    assert_eq!(rows[2].trim_end(), " PATH       /usr/local/bin:/…");
  }

  #[test]
  fn processes_are_read_while_shown() {
    let (mut a, f, t) = opened();
    let tops = |f: &super::super::docker::tests::Fake| {
      f.asked().iter().filter(|x| x.contains("/top?")).count()
    };
    idle(&mut a, t);
    assert_eq!(tops(&f), 0);

    // shown: read at once, then every 2 s
    press(&mut a, &[KeyCode::Char('3')]);
    settle(&mut a, t, |a| a.inside.top.is_some());
    let rows = screen(&mut a, 70);
    assert_eq!(rows[1].trim_end(), "  PID  USER  MEM    UP  COMMAND");
    assert_eq!(
      rows[2].trim_end(),
      " 4242  0     21M  1h02  nginx: master process nginx -g daemon off;"
    );
    assert_eq!(rows[3].trim_end(), " 4250  101    7M  1h02  nginx: worker process");
    assert!(rows[23].starts_with("── 2 processes ──"), "{}", rows[23]);
    idle(&mut a, t + Duration::from_secs(1));
    assert_eq!(tops(&f), 1);
    settle(&mut a, t + Duration::from_secs(3), |a| !a.inside.topping);
    assert_eq!(tops(&f), 2);

    // another part reads none
    press(&mut a, &[KeyCode::Char('4')]);
    idle(&mut a, t + Duration::from_secs(9));
    assert_eq!(tops(&f), 2);

    // a container that is not running has none
    a.containers.iter_mut().for_each(|x| x.state = "exited".into());
    press(&mut a, &[KeyCode::Char('3')]);
    idle(&mut a, t + Duration::from_secs(20));
    assert_eq!(tops(&f), 2);
    row(&screen(&mut a, 70), "not running");
  }

  #[test]
  fn info_says_what_inspect_does() {
    let (mut a, _f, _) = opened();
    press(&mut a, &[KeyCode::Char('4')]);
    let rows = screen_of_height(&mut a, 80, 24);
    for x in [
      " Image        alpine",
      " Command      /docker-entrypoint.sh nginx -g daemon off;",
      " Working dir  /srv",
      " User         –",
      " State        running, unhealthy, 4 checks failed in a row",
      " Restart      on-failure, 3 times at most, restarted 2 times",
      " Finished     –",
      " Networks     shop_default  172.18.0.3",
      " Labels       com.docker.compose.project=shop",
    ] {
      row(&rows, x);
    }

    // longer than the screen, it moves as the logs do
    let rows = screen_of_height(&mut a, 80, 8);
    assert_eq!(rows[1].trim_end(), " Image        alpine");
    press(&mut a, &[KeyCode::Char('G')]);
    let rows = screen_of_height(&mut a, 80, 8);
    assert!(rows[6].starts_with(" ID "), "{}", rows[6]);
    press(&mut a, &[KeyCode::Char('g'), KeyCode::Down]);
    let rows = screen_of_height(&mut a, 80, 8);
    assert!(rows[1].starts_with(" Command "), "{}", rows[1]);
  }

  #[test]
  fn sizes_of_ps() {
    assert_eq!(docker::rss("7140"), Some(7140 << 10));
    assert_eq!(docker::rss("21m"), Some(21 << 20));
    assert_eq!(docker::rss("2g"), Some(2 << 30));
    assert_eq!(docker::rss("-"), None);
  }

  /// The screen's rows without the scrollbar's thumb on the right.
  fn screen_of_height(a: &mut App, w: u16, h: u16) -> Vec<String> {
    let rows = super::super::tests::screen_of(a, w, h);
    rows.into_iter().map(|x| x.trim_end_matches(['┃', ' ']).to_string()).collect()
  }

  /// Ticks a while at `now`: what the threads send comes, nothing waits for a state.
  fn idle(a: &mut App, now: Instant) {
    for _ in 0..20 {
      a.tick(now);
      std::thread::sleep(Duration::from_millis(5));
    }
  }
}
