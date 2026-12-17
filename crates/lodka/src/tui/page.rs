// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! The page Enter opens over the tabs. A container's: its logs, its environment, its processes
//! and what else Docker says of it; a Compose project's: the logs of all its containers together
//! and its containers, Enter on one opening its page. Each a part with a number on the top line,
//! as the tabs have.

use std::time::Instant;
use std::{io, thread};

use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::layout::{Constraint, Flex, Layout, Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, Row};

use super::docker::{self, Container, Inspect, SERVICE, Top};
use super::logs::Logs;
use super::widgets::{
  DASH, DIM, GAP, List, dim, faint, fit, fmt_size, fmt_time, hints, left, plural, right, rule,
  shorten_end, table, tabs, text, warn,
};
use super::{Action, App, Msg, STATS, containers, projects};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Part {
  #[default]
  Logs,
  Env,
  Processes,
  Info,
  Containers,
}

pub const PARTS: [(Part, &str); 4] =
  [(Part::Logs, "Logs"), (Part::Env, "Env"), (Part::Processes, "Processes"), (Part::Info, "Info")];
pub const PROJECT_PARTS: [(Part, &str); 2] =
  [(Part::Logs, "Logs"), (Part::Containers, "Containers")];

/// What a page is of.
#[derive(Clone, Debug, PartialEq)]
pub enum Of {
  /// A container, by id.
  Container(String),
  /// A Compose project, by name.
  Project(String),
}

impl Default for Of {
  fn default() -> Of {
    Of::Container(String::new())
  }
}

/// The top line: the parts with where each is, and the container with its state.
type Title = (Vec<Span<'static>>, Vec<(Part, u16, u16)>, Vec<Span<'static>>);

/// The width of the labels on the Info part.
const LABEL: u16 = 11;

/// A part's rows as a table: the widths of the columns but the last, which takes the rest, the
/// header, the rows with the key of each, what `c` and `n` copy of each, and how many there are.
#[derive(Default)]
struct Sheet {
  widths: Vec<u16>,
  head: Option<Vec<Cell<'static>>>,
  rows: Vec<Row<'static>>,
  keys: Vec<String>,
  /// None in a part that copies nothing.
  values: Vec<String>,
  names: Vec<String>,
  count: Span<'static>,
}

/// What the page shows besides the logs: Docker's inspect, read as it opens and as the
/// container changes, and its processes, read every 2 s while their part is shown.
#[derive(Default)]
pub struct Page {
  pub of: Of,
  pub part: Part,
  pub inspect: Option<Result<Inspect, String>>,
  pub top: Option<Result<Top, String>>,
  /// The processes are being read; when they were last asked for.
  pub topping: bool,
  pub topped: Option<Instant>,
  /// Each part's rows as a list, as the tabs' are; the logs' is not used.
  lists: [List; 5],
  /// The part's rows in the last frame: the keys, what `c` and `n` copy, where they are and
  /// the rows a page moves.
  keys: Vec<String>,
  values: Vec<String>,
  names: Vec<String>,
  rows: Rect,
  page: usize,
}

impl Page {
  pub fn show(&mut self, part: Part) {
    self.part = part;
  }

  /// The parts it has.
  fn parts(&self) -> &'static [(Part, &'static str)] {
    match self.of {
      Of::Container(_) => &PARTS,
      Of::Project(_) => &PROJECT_PARTS,
    }
  }

  /// The wheel or a click on the rows of the part shown: whether the click was on the selected
  /// row.
  pub fn point(&mut self, at: Position, wheel: isize) -> bool {
    self.lists[self.part as usize].point(&self.keys, self.rows, at, wheel)
  }

  /// The key of the selected row of the part shown.
  fn picked(&mut self) -> Option<String> {
    let list = &mut self.lists[self.part as usize];
    list.refresh(&self.keys);
    self.keys.get(list.pos).cloned()
  }
}

impl App {
  /// The container of the open page.
  fn paged(&self) -> Option<&Container> {
    let Of::Container(id) = &self.inside.of else { return None };
    self.logs.as_ref()?;
    self.containers.iter().find(|x| x.id == *id)
  }

  /// The page of the selected container, over the tabs.
  pub fn open_container(&mut self, id: &str) {
    let Some(c) = self.containers.iter().find(|x| x.id == id) else { return };
    let name = c.name().to_string();
    match Logs::open(&self.docker, &name, &[(c.id.clone(), String::new())]) {
      Ok(x) => {
        let page = Page { of: Of::Container(c.id.clone()), ..Page::default() };
        (self.logs, self.inside) = (Some(x), page);
        self.inspect_page();
      }
      Err(e) => self.refuse("Cannot read logs", format!("{name}: {e}")),
    }
  }

  /// The page of the selected project: the logs of all its containers.
  pub fn open_project(&mut self) {
    let Some((name, _)) = self.picked() else { return };
    match Logs::open(&self.docker, &name, &self.tags(&name)) {
      Ok(x) => {
        let page = Page { of: Of::Project(name), ..Page::default() };
        (self.logs, self.inside) = (Some(x), page);
      }
      Err(e) => self.refuse("Cannot read logs", format!("{name}: {e}")),
    }
  }

  /// The containers of project `name` by id, each with what its lines show before them: its
  /// service, or with several of it the container's name after the project's.
  pub fn tags(&self, name: &str) -> Vec<(String, String)> {
    let mut all: Vec<&Container> =
      self.containers.iter().filter(|x| x.project() == Some(name)).collect();
    all.sort_by_key(|x| (x.labels.get(SERVICE), x.name()));
    let service = |c: &Container| c.labels.get(SERVICE).cloned().unwrap_or_default();
    let tag = |c: &&Container| {
      let alone = all.iter().filter(|x| service(x) == service(c)).count() == 1;
      let short = c.name().strip_prefix(&format!("{name}-")).unwrap_or(c.name());
      let tag = if alone && !service(c).is_empty() { service(c) } else { short.to_string() };
      (c.id.clone(), tag)
    };

    all.iter().map(tag).collect()
  }

  /// Esc on a page: back to the project's page it was opened from, or to the tabs.
  fn close_page(&mut self) {
    match self.back.take() {
      Some((logs, page)) => (self.logs, self.inside) = (Some(logs), page),
      None => self.logs = None,
    }
  }

  /// Enter, or a click on the selected row, on a project's containers: the page of the one
  /// selected, with the project's to go back to.
  fn open_picked(&mut self) {
    let Some(id) = self.inside.picked() else { return };
    let page = std::mem::take(&mut self.inside);
    let back = self.logs.take().map(|x| (x, page));
    self.open_container(&id);
    match self.logs {
      Some(_) => self.back = back,
      None => (self.logs, self.inside) = back.map(|(x, p)| (Some(x), p)).unwrap_or_default(),
    }
  }

  /// Reads Docker's inspect of the page's container on a thread.
  pub fn inspect_page(&mut self) {
    let Of::Container(id) = &self.inside.of else { return };
    if self.logs.is_none() {
      return;
    }

    let (d, tx, id) = (self.docker.clone(), self.tx.clone(), id.clone());
    thread::spawn(move || _ = tx.send(Msg::Inspect(id.clone(), d.inspect(&id))));
  }

  /// Whether the page shows the container of `id`.
  fn shows(&self, id: &str) -> bool {
    self.logs.is_some() && self.inside.of == Of::Container(id.into())
  }

  /// What Docker says of the container of `id`, if its page is still open.
  pub fn inspected(&mut self, id: &str, x: io::Result<Inspect>) {
    if self.shows(id) {
      self.inside.inspect = Some(x.map_err(|e| e.to_string()));
    }
  }

  pub fn topped(&mut self, id: &str, x: io::Result<Top>) {
    self.inside.topping = false;
    if self.shows(id) {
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

    let Of::Container(id) = &page.of else { return };
    let id = id.clone();
    (page.topping, page.topped) = (true, Some(now));
    let (d, tx) = (self.docker.clone(), self.tx.clone());
    thread::spawn(move || _ = tx.send(Msg::Top(id.clone(), d.top(&id))));
  }

  /// A key on the page: a number, Tab or Back Tab shows a part; Esc lets go of the logs'
  /// selection, then closes the page; the rest go to the part shown, with Shift held or not.
  pub fn page_keys(&mut self, code: KeyCode, shift: bool) -> Action {
    self.msg = Span::default();
    let parts = self.inside.parts();
    let at = parts.iter().position(|x| x.0 == self.inside.part).unwrap_or(0);
    let nth = |c: char| c.to_digit(10).and_then(|n| parts.get((n as usize).checked_sub(1)?));
    let part = match code {
      KeyCode::Char(c) => nth(c).map(|x| x.0),
      KeyCode::Tab => Some(parts[(at + 1) % parts.len()].0),
      KeyCode::BackTab => Some(parts[(at + parts.len() - 1) % parts.len()].0),
      _ => None,
    };

    let Some(logs) = &mut self.logs else { return Action::None };
    let on_logs = self.inside.part == Part::Logs;
    let action = match part {
      Some(x) => {
        self.inside.show(x);
        Action::None
      }
      None if code == KeyCode::Esc && !(on_logs && logs.unpick()) => {
        self.close_page();
        Action::None
      }
      None if on_logs => logs.handle_key(code, shift),
      None if code == KeyCode::Enter && self.inside.part == Part::Containers => {
        self.open_picked();
        Action::None
      }
      None => self.page_key(code),
    };

    if matches!(action, Action::Copy(_)) {
      self.msg = faint("Copied");
    }

    action
  }

  /// A click on a part shows it; on the logs the mouse selects lines, on another part rows, as
  /// on the tabs; the wheel moves the logs, or the selection.
  pub fn page_mouse(&mut self, m: MouseEvent, wheel: isize) {
    self.msg = Span::default();
    let at = Position::new(m.column, m.row);
    let part = self.hits.parts.iter().find(|x| x.1.contains(at)).map(|x| x.0);
    let Some(logs) = &mut self.logs else { return };
    let shift = m.modifiers.contains(KeyModifiers::SHIFT);
    match (self.inside.part, m.kind, part) {
      (_, MouseEventKind::Down(_), Some(part)) => self.inside.show(part),
      (Part::Logs, MouseEventKind::Down(_), _) => logs.press(at, shift),
      (Part::Logs, MouseEventKind::Drag(_), _) => logs.drag(at),
      (Part::Logs, _, _) => logs.scroll(wheel),
      (_, MouseEventKind::Drag(_), _) => {}
      (part, ..) => {
        if self.inside.point(at, wheel) && part == Part::Containers {
          self.open_picked();
        }
      }
    }
  }

  /// A key on a part but the logs: it moves the selection as on the tabs, or copies the
  /// selected row's value (`c`) or name (`n`).
  fn page_key(&mut self, code: KeyCode) -> Action {
    let Page { part, lists, keys, values, names, page, .. } = &mut self.inside;
    let list = &mut lists[*part as usize];
    let copies = match code {
      KeyCode::Char('c') => values,
      KeyCode::Char('n') => names,
      _ => {
        list.step(keys, code, *page);
        return Action::None;
      }
    };

    list.refresh(keys);
    copies.get(list.pos).cloned().map_or(Action::None, Action::Copy)
  }

  /// The top line: the parts left, the container with its state right; its name gives way
  /// first, then the names of the other parts.
  fn page_title(&self, width: usize) -> Title {
    let state = match &self.inside.of {
      Of::Project(name) => match self.projects().into_iter().find(|x| x.name == name) {
        Some(p) => projects::state(&p),
        None => vec![dim("removed")],
      },
      Of::Container(_) => match self.paged() {
        Some(c) => containers::state(c, self.at),
        None => vec![dim("removed")],
      },
    };

    let name = self.logs.as_ref().map_or("", |x| x.name.as_str());
    let all = self.inside.parts();
    let wide = tabs(all, self.inside.part, true).0.iter().map(Span::width).sum::<usize>();
    let (parts, places) = tabs(all, self.inside.part, 8 + wide <= width);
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
        logs.draw(f, parts, about, self.msg.clone());
      }

      return;
    }

    let sheet = self.sheet(usize::from(area.width).saturating_sub(2));
    let mut keys = match self.inside.part {
      Part::Env => vec![("c", "copy value"), ("n", "copy name")],
      Part::Info => vec![("c", "copy")],
      Part::Containers => vec![("enter", "open"), ("c", "copy")],
      _ => vec![],
    };

    keys.retain(|_| !sheet.values.is_empty());
    keys.push(("esc", "close"));
    let keys = hints(&keys);
    let low =
      usize::from(area.width).saturating_sub(9 + keys.iter().map(Span::width).sum::<usize>());
    let note = if self.msg.content.is_empty() { sheet.count } else { self.msg.clone() };
    let mut block = rule().title(left(parts)).title_bottom(right(keys));
    if !about.is_empty() {
      block = block.title(right(about));
    }

    if low >= 8 && !note.content.is_empty() {
      block = block.title_bottom(left(fit(vec![note], low)));
    }

    let inner = block.inner(area);
    f.render_widget(block, area);
    if sheet.rows.is_empty() {
      let why = self.part_blank();
      let [mid] = Layout::vertical([Constraint::Length(1)]).flex(Flex::Center).areas(inner);
      f.render_widget(Line::from(why).centered(), mid);
    }

    let page = &mut self.inside;
    (page.keys, page.values, page.names) = (sheet.keys, sheet.values, sheet.names);
    page.rows = Rect::default();
    if !sheet.rows.is_empty() {
      let list = &mut page.lists[page.part as usize];
      list.refresh(&page.keys);
      (_, page.rows, page.page) = table(f, inner, &sheet.widths, sheet.head, sheet.rows, list);
    }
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
      (Part::Containers, _) => dim("removed"),
      (Part::Env, None) if self.inside.inspect.is_some() => dim("no variables"),
      // the VM stopped, or the container went, as the title says
      (Part::Info, None) if self.inside.inspect.is_some() && self.paged().is_none() => {
        dim("removed")
      }
      _ => dim("reading…"),
    }
  }

  /// The rows of the part shown in `room` columns.
  fn sheet(&self, room: usize) -> Sheet {
    let inspect = self.inside.inspect.as_ref().and_then(|x| x.as_ref().ok());
    match (self.inside.part, inspect) {
      (Part::Containers, _) => match &self.inside.of {
        Of::Project(name) => self.containers_sheet(name, room),
        Of::Container(_) => Sheet::default(),
      },
      (Part::Env, Some(x)) => env_sheet(&x.config.env, room),
      (Part::Processes, _) => match (&self.inside.top, self.paged().is_some_and(Container::up)) {
        (Some(Ok(top)), true) => top_sheet(top, room),
        _ => Sheet::default(),
      },
      (Part::Info, Some(x)) => match self.paged() {
        Some(c) => info_sheet(c, x, room),
        None => Sheet::default(),
      },
      _ => Sheet::default(),
    }
  }
}

impl App {
  /// The containers of project `name`, a row each: its tag in the logs, its state, its name
  /// and image.
  fn containers_sheet(&self, name: &str, room: usize) -> Sheet {
    let tags = self.tags(name);
    let all: Vec<(&Container, &String)> = tags
      .iter()
      .filter_map(|(id, tag)| Some((self.containers.iter().find(|x| x.id == *id)?, tag)))
      .collect();
    let widest = |of: &dyn Fn(&(&Container, &String)) -> usize, head: &str| {
      all.iter().map(of).chain([head.len()]).max().unwrap_or(0) as u16
    };

    let widths = vec![
      widest(&|x| x.1.chars().count(), "SERVICE"),
      containers::STATE,
      widest(&|x| x.0.name().chars().count(), "NAME"),
    ];
    let rest = room.saturating_sub(widths.iter().map(|&x| usize::from(x + GAP)).sum());
    let row = |(c, tag): &(&Container, &String)| {
      Row::new([
        Cell::from(text(tag.to_string())),
        Cell::from(Line::from(containers::state(c, self.at))),
        Cell::from(text(c.name().to_string())),
        Cell::from(text(shorten_end(containers::image(c), rest))),
      ])
    };

    let head = ["SERVICE", "STATE", "NAME", "IMAGE"].map(|x| head(x.into()));
    let n = all.len();
    Sheet {
      widths,
      head: Some(head.into()),
      rows: all.iter().map(row).collect(),
      keys: all.iter().map(|x| x.0.id.clone()).collect(),
      values: all.iter().map(|x| x.0.name().to_string()).collect(),
      count: faint(format!("{n} {}", plural(n, "container"))),
      ..Sheet::default()
    }
  }
}

/// A header's cell: a bold dim name, as the tabs' headers.
fn head(name: String) -> Cell<'static> {
  Cell::from(Span::styled(name, Style::new().fg(DIM).add_modifier(Modifier::BOLD)))
}

/// The environment, a variable a row: its name, then its value cut to the screen.
fn env_sheet(env: &[String], room: usize) -> Sheet {
  let pairs: Vec<(&str, &str)> = env.iter().map(|x| x.split_once('=').unwrap_or((x, ""))).collect();
  let w = pairs.iter().map(|x| x.0.chars().count()).max().unwrap_or(0).clamp(4, 40);
  let rest = room.saturating_sub(w + usize::from(GAP));
  let rows = pairs.iter().map(|(k, v)| {
    Row::new([Cell::from(text(shorten_end(k, w))), Cell::from(text(shorten_end(v, rest)))])
  });

  Sheet {
    widths: vec![w as u16],
    head: Some(vec![head("NAME".into()), head("VALUE".into())]),
    rows: rows.collect(),
    // a name may come twice
    keys: pairs.iter().enumerate().map(|(i, x)| format!("{i} {}", x.0)).collect(),
    values: pairs.iter().map(|x| x.1.to_string()).collect(),
    names: pairs.iter().map(|x| x.0.to_string()).collect(),
    count: faint(format!("{} {}", pairs.len(), plural(pairs.len(), "variable"))),
  }
}

/// The processes, one a row: pid, user, memory, how long it runs, its command line.
fn top_sheet(top: &Top, room: usize) -> Sheet {
  let rows: Vec<[String; 5]> = top
    .processes
    .iter()
    .filter(|x| x.len() >= 5)
    .map(|x| {
      let mem = docker::rss(&x[2]).map_or(DASH.to_string(), fmt_size);
      [x[0].clone(), x[1].clone(), mem, x[3].clone(), x[4..].join(" ")]
    })
    .collect();
  let names = ["PID", "USER", "MEM", "UP"];
  let widths: Vec<usize> = (0..4)
    .map(|i| rows.iter().map(|x| x[i].chars().count()).chain([names[i].len()]).max().unwrap_or(0))
    .collect();
  // the numbers to the right of their column, the user to the left
  let cells = |x: [&str; 4]| {
    let pad = |i: usize| match i {
      1 => format!("{:<w$}", x[i], w = widths[i]),
      _ => format!("{:>w$}", x[i], w = widths[i]),
    };
    (0..4).map(pad).collect::<Vec<_>>()
  };

  let rest = room.saturating_sub(widths.iter().sum::<usize>() + 4 * usize::from(GAP));
  let lines = rows.iter().map(|x| {
    let mut row: Vec<Cell> =
      cells([&x[0], &x[1], &x[2], &x[3]]).into_iter().map(|x| Cell::from(text(x))).collect();
    row.push(Cell::from(text(shorten_end(&x[4], rest))));
    Row::new(row)
  });

  let mut header: Vec<Cell> = cells(names).into_iter().map(head).collect();
  header.push(head("COMMAND".into()));
  Sheet {
    widths: widths.iter().map(|&x| x as u16).collect(),
    head: Some(header),
    rows: lines.collect(),
    keys: rows.iter().map(|x| x[0].clone()).collect(),
    count: faint(match rows.len() {
      1 => "1 process".to_string(),
      n => format!("{n} processes"),
    }),
    ..Sheet::default()
  }
}

/// What Docker says of a container that its row and panel don't: a label, then the value, one
/// a row for what has several, so each is selected and copied alone.
fn info_sheet(c: &Container, x: &Inspect, room: usize) -> Sheet {
  let rest = room.saturating_sub(usize::from(LABEL + GAP));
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
    n => format!("{restart}, restarted {n} {}", plural(n as usize, "time")),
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

  let networks = x.network_settings.networks.iter().map(|(name, e)| match e.ip.as_str() {
    "" => name.clone(),
    ip => format!("{name}  {ip}"),
  });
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
    ("Mounts", c.mounts.iter().map(containers::mount).collect()),
    ("Networks", networks.collect()),
    ("Labels", x.config.labels.iter().map(|(k, v)| format!("{k}={v}")).collect()),
    ("ID", vec![c.id.clone()]),
  ];

  let mut out = Sheet { widths: vec![LABEL], ..Sheet::default() };
  for (label, values) in one {
    let values = if values.is_empty() { vec![DASH.to_string()] } else { values };
    for (i, v) in values.into_iter().enumerate() {
      let shown = if i == 0 { label } else { "" };
      let cells = [Cell::from(faint(shown)), Cell::from(text(shorten_end(&v, rest)))];
      out.rows.push(Row::new(cells));
      out.keys.push(format!("{label} {i}"));
      out.values.push(v);
    }
  }

  out
}

#[cfg(test)]
mod tests {
  use std::time::{Duration, Instant};

  use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEventKind};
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
    assert!(a.logs.is_some() && a.inside.part == Part::Logs);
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

    // a click on a part shows it, from the logs as from the others
    let top = screen(&mut a, 100).remove(0);
    let x = |name: &str| top[..top.find(name).unwrap()].chars().count() as u16;
    for (name, part) in [("2 Env", Part::Env), ("1 Logs", Part::Logs), ("4 Info", Part::Info)] {
      screen(&mut a, 100);
      click(&mut a, MouseEventKind::Down(MouseButton::Left), Position::new(x(name), 0));
      assert_eq!(a.inside.part, part, "{name}");
    }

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
    assert!(rows[23].ends_with("── copy value | copy name | esc close ──"), "{}", rows[23]);

    // a list as the tabs' are: `c` copies the selected value, `n` its name
    let copy = |a: &mut App, keys: &[KeyCode]| press(a, keys);
    assert_eq!(copy(&mut a, &[KeyCode::Char('c')]), Action::Copy("/usr/local/bin:/usr/bin".into()));
    assert!(screen(&mut a, 60)[23].starts_with("── Copied ──"));
    assert_eq!(copy(&mut a, &[KeyCode::Down, KeyCode::Char('c')]), Action::Copy("dev".into()));
    assert_eq!(copy(&mut a, &[KeyCode::Char('n')]), Action::Copy("SHOP_MODE".into()));
    press(&mut a, &[KeyCode::Down]);
    assert!(screen(&mut a, 60)[23].starts_with("── 3 variables ──"));
    let down = MouseEventKind::Down(MouseButton::Left);
    click(&mut a, down, Position::new(20, 4));
    assert_eq!(copy(&mut a, &[KeyCode::Char('n')]), Action::Copy("EMPTY".into()));
    click(&mut a, MouseEventKind::ScrollUp, Position::new(20, 4));
    assert_eq!(copy(&mut a, &[KeyCode::Char('n')]), Action::Copy("PATH".into()));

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
    assert!(rows[23].ends_with("── esc close ──"), "{}", rows[23]);
    assert_eq!(press(&mut a, &[KeyCode::Char('c')]), Action::None);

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

    // longer than the screen, a list as the tabs' are, whose rows `c` copies whole: a label
    // alone, an id in full
    let rows = screen_of_height(&mut a, 80, 8);
    assert_eq!(rows[1].trim_end(), " Image        alpine");
    assert!(rows[7].ends_with("── copy | esc close ──"), "{}", rows[7]);
    let copied = press(&mut a, &[KeyCode::Char('G'), KeyCode::Char('c')]);
    let id = a.paged().unwrap().id.clone();
    assert_eq!(copied, Action::Copy(id));
    let rows = screen_of_height(&mut a, 80, 8);
    assert!(rows[6].starts_with(" ID "), "{}", rows[6]);

    let label = rows.iter().position(|x| x.contains("com.docker.compose.project=shop")).unwrap();
    click(&mut a, MouseEventKind::Down(MouseButton::Left), Position::new(20, label as u16));
    let copied = press(&mut a, &[KeyCode::Char('c')]);
    assert_eq!(copied, Action::Copy("com.docker.compose.project=shop".into()));
    let copied = press(&mut a, &[KeyCode::Char('g'), KeyCode::Down, KeyCode::Char('c')]);
    assert_eq!(copied, Action::Copy("/docker-entrypoint.sh nginx -g daemon off;".into()));
    assert_eq!(press(&mut a, &[KeyCode::Char('n')]), Action::None);
  }

  #[test]
  fn logs_lines_are_selected_and_copied_whole() {
    let (mut a, _f, t) = opened();
    settle(&mut a, t, |a| a.logs.as_ref().is_some_and(|x| x.read));
    let rows = screen_of_height(&mut a, 200, 12);
    let line = |y: usize| rows[y].trim().to_string();
    let (down, drag) =
      (MouseEventKind::Down(MouseButton::Left), MouseEventKind::Drag(MouseButton::Left));

    // nothing selected, `c` copies nothing; a click selects a line, a drag the lines to it
    assert_eq!(press(&mut a, &[KeyCode::Char('c')]), Action::None);
    click(&mut a, down, Position::new(10, 2));
    assert_eq!(press(&mut a, &[KeyCode::Char('c')]), Action::Copy(line(2)));
    click(&mut a, down, Position::new(10, 4));
    click(&mut a, drag, Position::new(3, 3));
    click(&mut a, drag, Position::new(3, 2));
    let copied = press(&mut a, &[KeyCode::Char('c')]);
    assert_eq!(copied, Action::Copy([line(2), line(3), line(4)].join("\n")));
    let rows = screen_of_height(&mut a, 200, 12);
    assert!(rows[11].starts_with("── Copied ──"), "{}", rows[11]);
    assert!(rows[11].ends_with("── time | wrap | copy | esc close ──"), "{}", rows[11]);

    // with the times shown, the lines are copied with them
    press(&mut a, &[KeyCode::Char('t')]);
    let Action::Copy(timed) = press(&mut a, &[KeyCode::Char('c')]) else { panic!() };
    assert!(timed.lines().all(|x| x.chars().nth(4) == Some('-')), "{timed}");

    // Esc lets go of the selection first, then closes the page
    press(&mut a, &[KeyCode::Esc]);
    assert!(a.logs.is_some());
    assert_eq!(press(&mut a, &[KeyCode::Char('c')]), Action::None);
    press(&mut a, &[KeyCode::Esc]);
    assert!(a.logs.is_none());
  }

  #[test]
  fn logs_lines_are_selected_with_the_keys() {
    let (mut a, _f, t) = opened();
    settle(&mut a, t, |a| a.logs.as_ref().is_some_and(|x| x.read));
    let rows = screen_of_height(&mut a, 200, 12);
    let line = |rows: &[String], y: usize| rows[y].trim().to_string();
    let copy = |a: &mut App| press(a, &[KeyCode::Char('c')]);

    // the first arrow selects the last line on screen, the next ones move it
    press(&mut a, &[KeyCode::Up]);
    assert_eq!(copy(&mut a), Action::Copy(line(&rows, 10)));
    press(&mut a, &[KeyCode::Up, KeyCode::Up, KeyCode::Down]);
    assert_eq!(copy(&mut a), Action::Copy(line(&rows, 9)));

    // with Shift they take the selection on from where it started; without, it is a line again
    let shift = |a: &mut App, code| a.handle_key(KeyEvent::new(code, KeyModifiers::SHIFT), t);
    shift(&mut a, KeyCode::Up);
    shift(&mut a, KeyCode::Up);
    let three = [7, 8, 9].map(|y| line(&rows, y)).join("\n");
    assert_eq!(copy(&mut a), Action::Copy(three));
    press(&mut a, &[KeyCode::Down]);
    assert_eq!(copy(&mut a), Action::Copy(line(&rows, 8)));

    // past the screen's edge the view goes with it; `g` and `G` take it to the first and last
    press(&mut a, &[KeyCode::Up; 30]);
    let rows = screen_of_height(&mut a, 200, 12);
    assert_eq!(copy(&mut a), Action::Copy(line(&rows, 1)));
    press(&mut a, &[KeyCode::Char('G')]);
    let rows = screen_of_height(&mut a, 200, 12);
    assert_eq!(copy(&mut a), Action::Copy(line(&rows, 10)));
  }

  #[test]
  fn counts_and_keys_of_the_lists() {
    let one = Top {
      titles: vec![],
      processes: vec![["1", "0", "9.8m", "5:01", "nginx"].map(String::from).to_vec()],
    };
    assert_eq!(top_sheet(&one, 80).count.content, "1 process");
    let rows = top_sheet(&one, 80).rows.len();
    assert_eq!(rows, 1);

    // a name twice is two rows of their own
    let env = env_sheet(&["A=1".into(), "A=2".into()], 80);
    assert_eq!((env.keys.len(), env.keys[0] != env.keys[1]), (2, true));
    assert_eq!(env.values, ["1", "2"]);
  }

  #[test]
  fn sizes_of_ps() {
    assert_eq!(docker::rss("7140"), Some(7140 << 10));
    assert_eq!(docker::rss("21m"), Some(21 << 20));
    assert_eq!(docker::rss("2g"), Some(2 << 30));
    assert_eq!(docker::rss("9.8m"), Some((98 << 20) / 10));
    assert_eq!(docker::rss("1.5g"), Some(3 << 29));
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

  #[test]
  fn a_project_has_a_page_of_its_own() {
    let t = Instant::now();
    let (mut a, _f) = linked(recorded(), t);
    press(&mut a, &[KeyCode::Char('1'), KeyCode::Enter]);
    settle(&mut a, t, |a| a.logs.as_ref().is_some_and(|x| x.read));
    let rows = screen(&mut a, 100);
    assert!(rows[0].starts_with("── 1 Logs  2 Containers ──"), "{}", rows[0]);
    assert!(rows[0].ends_with("── shop · ● 3 up ──"), "{}", rows[0]);
    row(&rows, " web │ ");

    // its containers, a row each; Enter opens one's page, Esc goes back to the project's
    press(&mut a, &[KeyCode::Char('2')]);
    let rows = screen(&mut a, 100);
    row(&rows, " SERVICE  STATE          NAME        IMAGE");
    row(&rows, " api      ● up now       shop-api-1  alpine");
    assert!(rows[23].ends_with("── enter open | copy | esc close ──"), "{}", rows[23]);
    assert_eq!(press(&mut a, &[KeyCode::Char('c')]), Action::Copy("shop-api-1".into()));

    press(&mut a, &[KeyCode::Enter]);
    assert!(screen(&mut a, 100)[0].ends_with("── shop-api-1 · ● up now ──"));
    press(&mut a, &[KeyCode::Esc]);
    let rows = screen(&mut a, 100);
    assert!(rows[0].ends_with("── shop · ● 3 up ──") && a.inside.part == Part::Containers);
    press(&mut a, &[KeyCode::Esc]);
    assert!(a.logs.is_none() && a.tab == Tab::Projects);

    // a container Compose makes after it opened: its logs go on with the rest
    press(&mut a, &[KeyCode::Enter]);
    let mut more = a.containers.clone();
    let mut api = more.iter().find(|x| x.name() == "shop-api-1").unwrap().clone();
    (api.id, api.names) = ("9f8e".into(), vec!["/shop-api-2".into()]);
    more.push(api);
    a.take(Msg::Lists(Ok((more, a.images.clone(), a.volumes.clone()))), t);
    assert_eq!(a.logs.as_ref().unwrap().ids().count(), 4);
    assert_eq!(a.tags("shop")[0].1, "api-1");
  }
}
