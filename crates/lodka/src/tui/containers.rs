// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! The Containers tab: the Compose projects with their containers under them, then the rest;
//! each one's state, CPU, memory and ports; the info panel of the selected one.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use ratatui::Frame;
use ratatui::layout::{Margin, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, Paragraph, Row as Cells};

use super::docker::{self, CONFIG, Container, Df, WORKDIR};
use super::theme::{BORDER, DASH, DIM, dim, faint, heading, text, warn};
use super::widgets::{
  fmt_age, fmt_size, fmt_time, hints, left, plural, right, several, shorten, shorten_end, tilde,
};
use super::{App, GAP, Job, What, Window, fmt_load, load_color};

/// Cells of STATE (`○ exited 11mo`, `● 10 of 12 up`), and of CPU% and MEM each.
const STATE: u16 = 13;
const LOAD: u16 = 5;
/// The most cells PROJECT, NAME and IMAGE take: a longer value ends in `…`.
const PROJECT: u16 = 16;
const NAME: u16 = 32;
const IMAGE: u16 = 36;
/// The most cells PORTS asks for: two published ports. Last, it takes what is left.
const PORTS: u16 = 23;
/// Cells of a label in the info panel.
const LABEL: usize = 10;

/// The info panel's labels and values.
type Fields = Vec<(&'static str, String)>;

/// A row of the tab.
pub enum Row<'a> {
  /// A Compose project and its containers.
  Project(&'a str, Vec<&'a Container>),
  /// A container, and whether it is under a project's heading.
  One(&'a Container, bool),
}

impl Row<'_> {
  /// What tells the row from the others: a container's id, which is hex, or the project.
  pub fn key(&self) -> String {
    match self {
      Row::Project(name, _) => format!("project {name}"),
      Row::One(c, _) => c.id.clone(),
    }
  }
}

/// The rows: the projects by name, each with its containers under it, then the containers of
/// no project.
pub fn rows(all: &[Container]) -> Vec<Row<'_>> {
  let mut projects: BTreeMap<&str, Vec<&Container>> = BTreeMap::new();
  let mut loose = Vec::new();
  for c in all {
    match c.project() {
      Some(x) => projects.entry(x).or_default().push(c),
      None => loose.push(c),
    }
  }

  let mut out = Vec::new();
  for (name, mut inside) in projects {
    inside.sort_by(|a, b| a.name().cmp(b.name()));
    out.push(Row::Project(name, inside.clone()));
    out.extend(inside.into_iter().map(|c| Row::One(c, true)));
  }

  loose.sort_by(|a, b| a.name().cmp(b.name()));
  out.extend(loose.into_iter().map(|c| Row::One(c, false)));
  out
}

/// A container's state as its row shows it: a green dot and `up 2h`, a dim circle and `exited
/// 3d`, red after a failure, yellow while it restarts or is unhealthy.
pub fn state(c: &Container, now: i64) -> Vec<Span<'static>> {
  let age = c.since.map(|t| format!(" {}", fmt_age(t, now))).unwrap_or_default();
  match c.state.as_str() {
    "running" if c.unhealthy() => vec![Span::styled("● unhealthy", Color::Yellow)],
    "running" => vec![Span::styled("●", Color::Green), text(format!(" up{age}"))],
    "restarting" => vec![Span::styled("● restarting", Color::Yellow)],
    "paused" => vec![Span::styled("● paused", Color::Yellow)],
    "exited" | "dead" if c.code != 0 => vec![warn(format!("○ exited{age}"))],
    "exited" => vec![dim(format!("○ exited{age}"))],
    x => vec![dim(format!("○ {x}"))],
  }
}

/// The last line of a window before what can't be taken back.
pub const UNDONE: &str = "This cannot be undone";

/// What a window says of the containers it asks about: one's image, a project's containers.
pub fn about(all: &[&Container], project: bool) -> String {
  match all {
    [c] if !project => image(c).to_string(),
    _ => {
      let names: Vec<&str> = all.iter().map(|x| x.name()).collect();
      format!("{} {}: {}", all.len(), plural(all.len(), "container"), names.join(", "))
    }
  }
}

/// A project's state as its row shows it: how many of its containers are up, green when all
/// are, yellow when some, dim when none.
fn together(inside: &[&Container]) -> Vec<Span<'static>> {
  let up = inside.iter().filter(|c| c.up()).count();
  let said = format!(" {up} of {} up", inside.len());
  match up {
    0 => vec![dim(format!("○{said}"))],
    n if n == inside.len() => vec![Span::styled("●", Color::Green), text(said)],
    _ => vec![Span::styled("●", Color::Yellow), text(said)],
  }
}

/// A container's image as its row shows it: a name, or the start of an id.
fn image(c: &Container) -> &str {
  match c.image.strip_prefix("sha256:") {
    Some(x) => &x[..x.len().min(12)],
    None => &c.image,
  }
}

impl App {
  /// The selected row's name and containers: one, or a project's.
  pub fn picked(&self) -> Option<(String, Vec<&Container>)> {
    rows(&self.containers).into_iter().find(|x| x.key() == self.sel()).map(|x| match x {
      Row::Project(name, inside) => (name.to_string(), inside),
      Row::One(c, _) => (c.name().to_string(), vec![c]),
    })
  }

  /// The selected row's project, on its heading.
  pub fn project(&self) -> Option<&str> {
    self.sel().strip_prefix("project ")
  }

  /// The window before a container or a project goes.
  pub fn ask_container(&self) -> Option<Window> {
    let (name, all) = self.picked()?;
    let ids: Vec<String> = all.iter().map(|x| x.id.clone()).collect();
    let size = written(self.df.as_ref(), &ids);

    let up = all.iter().any(|x| x.up());
    let mut lines = vec![about(&all, self.project().is_some())];
    match self.project() {
      Some(_) if up => lines.push("Stops those up. Its networks go too, its volumes stay".into()),
      Some(_) => lines.push("Its networks go too, its volumes stay".into()),
      None if up => lines.push("It runs: it is stopped first".into()),
      None => {}
    }

    lines.push(UNDONE.into());
    let mut rows = ids;
    rows.push(self.sel().to_string());
    rows.dedup();
    let waves = docker::waves(&all).into_iter().rev().collect();
    let job = What::Remove(waves, self.project().map(String::from));
    let job = Job { what: job, name: name.clone(), rows };
    Some(Window::ask("Remove", &name, size, lines, "delete", job))
  }

  /// The selected row's folder on the Mac: its project's, else the first folder mounted in the
  /// container from those the VM shares. Without one: what a window says of it.
  pub fn folder(&self) -> Option<Result<PathBuf, (&'static str, String, String)>> {
    let (name, all) = self.picked()?;
    let shared = |x: &Path| self.info.folders.iter().any(|f| x.starts_with(f));
    let binds = all.iter().flat_map(|c| &c.mounts).filter(|m| m.kind == "bind");
    let bind = binds.map(|m| PathBuf::from(&m.source)).find(|x| shared(x));
    let project = all.iter().find_map(|c| c.labels.get(WORKDIR)).map(PathBuf::from);
    Some(match project.or(bind) {
      Some(x) if x.exists() => Ok(x),
      Some(x) => Err(("Cannot show", tilde(&x), "It is not on this Mac".into())),
      None => Err(("Cannot show", name, "It has no folder of the Mac".into())),
    })
  }

  pub fn draw_containers(&mut self, f: &mut Frame, inner: Rect) {
    let now = self.at;
    let rows = rows(&self.containers);
    let all = &self.containers;
    let widest = |of: &dyn Fn(&Container) -> usize| all.iter().map(of).max().unwrap_or(0) as u16;

    // a column is as wide as its widest value, up to a limit; the last one shown takes the rest
    let projects = widest(&|c| c.project().map_or(0, |x| x.chars().count()));
    let w_project = projects.clamp(7, PROJECT);
    let w_name = widest(&|c| c.name().chars().count()).clamp(4, NAME);
    let w_image = widest(&|c| image(c).chars().count()).clamp(5, IMAGE);
    let w_ports = widest(&|c| c.published().join(" ").chars().count()).clamp(5, PORTS);

    // narrow, the image gives way first, then the ports, memory and CPU, the project; the name
    // always shows
    let mut need = STATE + GAP + w_name;
    let mut fits = |w: u16, there: bool| {
      let fits = there && need + w + GAP <= inner.width;
      need += if fits { w + GAP } else { 0 };
      fits
    };

    let has_project = fits(w_project, projects > 0);
    let has_load = fits(2 * LOAD + GAP, has_project || projects == 0);
    let has_ports = fits(w_ports, has_load);
    let has_image = fits(w_image, has_ports);
    let shown = [has_project, true, has_load, has_load, true, has_image, has_ports];
    let only = |cells: [Cell<'static>; 7]| -> Vec<Cell<'static>> {
      cells.into_iter().zip(shown).filter(|x| x.1).map(|x| x.0).collect()
    };

    let widths = [w_project, STATE, LOAD, LOAD, w_name, w_image, w_ports];
    let mut widths: Vec<u16> = widths.into_iter().zip(shown).filter(|x| x.1).map(|x| x.0).collect();
    widths.pop();
    // the cells of the ports, which are last when they show
    let room = usize::from(inner.width.saturating_sub(widths.iter().map(|w| w + GAP).sum()));

    let head =
      |name: &'static str| Span::styled(name, Style::new().fg(DIM).add_modifier(Modifier::BOLD));
    let header = only([
      Cell::from(head("PROJECT")),
      Cell::from(head("STATE")),
      Cell::from(Line::from(head("CPU%")).right_aligned()),
      Cell::from(Line::from(head("MEM")).right_aligned()),
      Cell::from(head("NAME")),
      Cell::from(head("IMAGE")),
      Cell::from(head("PORTS")),
    ]);

    let cells = rows.iter().map(|row| {
      let doing = self.busy.get(&row.key()).map(|x| vec![faint(*x)]);
      let blank = || Cell::from("");
      let cpu = |x: Option<f64>| match x {
        Some(x) => Span::styled(fmt_load(x), load_color(x, self.info.conf.cpus)),
        None => dim(DASH),
      };

      let mem = |x: Option<u64>| x.map_or(dim(DASH), |x| text(fmt_size(x)));
      Cells::new(only(match row {
        // a project's row: how many of its containers are up, and what they take together
        Row::Project(project, inside) => {
          let up = inside.iter().filter(|c| c.up());
          let stats: Vec<_> = up.filter_map(|c| self.stats.get(&c.id)).collect();
          let load = stats.iter().filter_map(|x| x.1).reduce(|a, b| a + b);
          let used = (!stats.is_empty()).then(|| stats.iter().map(|x| x.0.mem).sum());
          [
            Cell::from(heading(shorten_end(project, usize::from(PROJECT)))),
            Cell::from(Line::from(doing.unwrap_or_else(|| together(inside)))),
            Cell::from(Line::from(cpu(load)).right_aligned()),
            Cell::from(Line::from(mem(used)).right_aligned()),
            blank(),
            blank(),
            blank(),
          ]
        }
        Row::One(c, inside) => {
          let stat = self.stats.get(&c.id).filter(|_| c.up());
          let port = match several(&c.published(), " ", room) {
            x if x.is_empty() => dim(DASH),
            x => text(x),
          };

          [
            if *inside { blank() } else { Cell::from(dim(DASH)) },
            Cell::from(Line::from(doing.unwrap_or_else(|| state(c, now)))),
            Cell::from(Line::from(cpu(stat.and_then(|x| x.1))).right_aligned()),
            Cell::from(Line::from(mem(stat.map(|x| x.0.mem))).right_aligned()),
            Cell::from(text(shorten_end(c.name(), usize::from(w_name)))),
            Cell::from(dim(shorten_end(image(c), usize::from(w_image)))),
            Cell::from(port),
          ]
        }
      }))
    });

    let cells: Vec<Cells> = cells.collect();
    self.draw_rows(f, inner, &widths, header, cells);
  }

  /// The info panel in `area`, across the screen, as dudl's: a line as the ones above and below
  /// with the name on it, what is long on lines of its own, then labels and values.
  pub fn draw_panel(&self, f: &mut Frame, area: Rect) {
    let Some((name, all)) = self.picked() else { return };
    let w = usize::from(area.width);
    f.buffer_mut().set_string(area.x, area.y, "─".repeat(w), BORDER);
    let title = Rect { x: area.x + 1, width: area.width.saturating_sub(2), height: 1, ..area };
    f.render_widget(left(vec![heading(shorten_end(&name, w.saturating_sub(8)))]), title);
    f.render_widget(right(hints(&[("esc", "close")])), title);

    let label = |x: &str| all.iter().find_map(|c| c.labels.get(x).cloned());
    let (long, fields): (Fields, Fields) = match (self.project(), all[0]) {
      (Some(_), _) => {
        let up = all.iter().filter(|c| c.up()).count();
        let path =
          |x: Option<String>| x.map(|x| tilde(Path::new(&x))).unwrap_or_else(|| DASH.into());
        let long = vec![("Folder", path(label(WORKDIR))), ("Config", path(label(CONFIG)))];
        (long, vec![("Containers", format!("{up} of {} up", all.len()))])
      }
      (None, c) => {
        let mounts: Vec<String> = c.mounts.iter().map(mount).collect();
        let networks: Vec<&str> = c.network_settings.networks.keys().map(String::as_str).collect();
        let state = match (c.state.as_str(), c.code) {
          ("running", _) if c.unhealthy() => "running, unhealthy".into(),
          ("exited", 0) => "exited".into(),
          ("exited", code) => format!("exited with code {code}"),
          (x, _) => x.to_string(),
        };

        let or_dash = |x: String| if x.is_empty() { DASH.to_string() } else { x };
        let long = vec![("Command", c.command.clone()), ("Mounts", or_dash(mounts.join(", ")))];
        let fields = vec![
          ("Image", c.image.clone()),
          ("State", state),
          ("Ports", or_dash(c.published().join(" "))),
          ("Networks", or_dash(networks.join(", "))),
          ("Created", fmt_time(c.created)),
          ("ID", c.id[..c.id.len().min(12)].to_string()),
        ];
        (long, fields)
      }
    };

    // the margins of the list
    let body = Rect { y: area.y + 1, height: area.height - 1, ..area }.inner(Margin::new(1, 0));
    let room = usize::from(body.width).saturating_sub(LABEL);
    let cols = if area.width >= 64 { 2 } else { 1 };
    let col = usize::from(body.width) / cols;
    let mut lines: Vec<Line> = long
      .into_iter()
      .map(|(k, v)| Line::from(vec![faint(format!("{k:<LABEL$}")), text(shorten_end(&v, room))]))
      .collect();
    for row in fields.chunks(cols) {
      let mut spans = vec![];
      for (k, v) in row {
        let w = col.saturating_sub(LABEL);
        let value = shorten(v, w.saturating_sub(1));
        spans.extend([faint(format!("{k:<LABEL$}")), text(format!("{value:<w$}"))]);
      }

      lines.push(Line::from(spans));
    }

    f.render_widget(Paragraph::new(lines), body);
  }
}

/// Rows of the info panel: the divider, two long lines, then up to 6 fields, two to a row when
/// the panel is wide enough; the same for every row, so the list doesn't jump.
pub fn panel_height(width: u16) -> u16 {
  let cols = if width >= 64 { 2 } else { 1 };
  3 + 6u16.div_ceil(cols)
}

/// A mount as the panel shows it: the Mac's folder, or the volume, and where it is inside.
/// What the containers `ids` wrote, as their dialog says it: nothing until Docker's disk usage
/// is read.
pub fn written(df: Option<&Df>, ids: &[String]) -> String {
  let Some(df) = df else { return String::new() };
  let size = |id: &String| df.containers.iter().find(|x| x.id == *id).map(|x| x.size_rw.max(0));
  fmt_size(ids.iter().filter_map(size).sum::<i64>() as u64)
}

fn mount(m: &docker::Mount) -> String {
  let from = match m.kind.as_str() {
    "volume" if m.name.len() == 64 => m.name[..12].to_string(),
    "volume" => m.name.clone(),
    _ => tilde(Path::new(&m.source)),
  };

  format!("{from} → {}", m.destination)
}

#[cfg(test)]
mod tests {
  use std::time::Instant;

  use ratatui::crossterm::event::KeyCode;

  use super::super::docker::Sample;
  use super::super::tests::{app, cell_of, color_of, press, row, said, screen, screen_of};
  use super::super::theme::{KEY, TEXT};
  use super::super::{Action, Msg};
  use super::*;

  /// The names of containers by their ids.
  fn named(a: &App, ids: &[String]) -> Vec<String> {
    let name =
      |id: &String| a.containers.iter().find(|x| x.id == *id).map(|x| x.name().to_string());
    ids.iter().map(|x| name(x).unwrap_or_else(|| x.clone())).collect()
  }

  fn job(a: &mut App, keys: &[KeyCode]) -> (What, String, Vec<String>) {
    match press(a, keys) {
      Action::Job(x) => (x.what, x.name, named(a, &x.rows)),
      x => panic!("{x:?}"),
    }
  }

  #[test]
  fn lists_projects_then_the_rest() {
    let mut a = app();
    let names: Vec<String> = rows(&a.containers)
      .iter()
      .map(|x| match x {
        Row::Project(name, inside) => format!("{name} {}", inside.len()),
        Row::One(c, inside) => format!("{}{}", if *inside { "  " } else { "" }, c.name()),
      })
      .collect();
    let want = [
      "shop 3",
      "  shop-api-1",
      "  shop-db-1",
      "  shop-web-1",
      "failed",
      "frozen",
      "healthy",
      "loop",
      "made",
      "notes",
      "old",
      "sick",
    ];
    assert_eq!(names, want);

    let rows = screen(&mut a, 100);
    let want = [
      " PROJECT  STATE           CPU%    MEM  NAME        IMAGE         PORTS",
      " shop     ● 3 of 3 up        –      –",
      "          ● up now           –      –  shop-api-1  alpine        –",
      "          ● up now           –      –  shop-db-1   redis:alpine  –",
      "          ● up now           –      –  shop-web-1  nginx:alpine  8080→80",
      " –        ○ exited now       –      –  failed      alpine        –",
    ];
    for (i, x) in want.iter().enumerate() {
      assert_eq!(rows[1 + i].trim_end(), *x);
    }

    for x in ["● paused", "● restarting", "○ created", "● unhealthy"] {
      row(&rows, x);
    }

    // some of a project stopped: its heading counts those up
    a.containers
      .iter_mut()
      .filter(|x| x.name() == "shop-db-1")
      .for_each(|x| x.state = "exited".into());
    let rows = screen(&mut a, 100);
    assert!(row(&rows, "● 2 of 3 up").starts_with(" shop "));

    // many ports: those that fit, then how many more
    let web = a.containers.iter_mut().find(|x| x.name() == "shop-web-1").unwrap();
    let port = |n: u16| docker::Port { private_port: n, public_port: 8000 + n, kind: "tcp".into() };
    web.ports = (80..90).map(port).collect();
    assert!(row(&screen(&mut a, 100), "shop-web-1").trim_end().ends_with("8082→82 8083→83 +6"));
    assert!(row(&screen(&mut a, 120), "shop-web-1").trim_end().ends_with("8084→84 8085→85 +4"));
    assert!(row(&screen(&mut a, 76), "shop-web-1").trim_end().ends_with("  8080→80 8081→81 +8"));
  }

  #[test]
  fn narrow_the_image_goes_first() {
    let mut a = app();
    let head =
      |a: &mut App, w: u16| screen(a, w)[1].split_whitespace().collect::<Vec<_>>().join(" ");
    for (w, want) in [
      (73, "PROJECT STATE CPU% MEM NAME IMAGE PORTS"),
      (72, "PROJECT STATE CPU% MEM NAME PORTS"),
      (59, "PROJECT STATE CPU% MEM NAME PORTS"),
      (58, "PROJECT STATE CPU% MEM NAME"),
      (50, "PROJECT STATE CPU% MEM NAME"),
      (49, "PROJECT STATE NAME"),
      (36, "PROJECT STATE NAME"),
      (35, "STATE NAME"),
      (27, "STATE NAME"),
    ] {
      assert_eq!(head(&mut a, w), want, "{w}");
    }

    // the name always shows
    assert_eq!(screen(&mut a, 36)[5].trim_end(), "          ● up now       shop-web-1");
    assert_eq!(screen(&mut a, 24)[5].trim_end(), " ● up now       shop-we");

    // with no project there is no column for one
    a.containers.retain(|x| x.project().is_none());
    assert_eq!(head(&mut a, 100), "STATE CPU% MEM NAME IMAGE PORTS");
    assert_eq!(
      screen(&mut a, 100)[2].trim_end(),
      " ○ exited now       –      –  failed   alpine  –"
    );
  }

  #[test]
  fn colors_a_state() {
    let mut a = app();
    press(&mut a, &[KeyCode::Char('G')]);
    for (mark, text, want) in [
      ("shop-web-1", "●", Color::Green),
      ("shop-web-1", "up now", TEXT),
      ("failed", "○ exited", Color::Red),
      ("old", "○ exited", DIM),
      ("made", "○ created", DIM),
      ("frozen", "● paused", Color::Yellow),
      ("● restarting", "● restarting", Color::Yellow),
      ("healthy", "●", Color::Green),
      ("STATE", "STATE", DIM),
      ("3 of 3 up", "●", Color::Green),
      ("3 of 3 up", "3 of 3 up", TEXT),
      ("PROJECT", "PROJECT", DIM),
      ("shop-web-1", "nginx:alpine", DIM),
      ("shop-web-1", "8080→80", TEXT),
      ("shop-web-1", "–", DIM),
    ] {
      assert_eq!(color_of(&mut a, mark, text), want, "{mark} {text}");
    }

    assert!(cell_of(&mut a, "3 of 3 up", "shop").modifier.contains(Modifier::BOLD));
    // unhealthy, under the selection: the bar's text color
    assert_eq!(color_of(&mut a, "sick", "● unhealthy"), TEXT);
    press(&mut a, &[KeyCode::Up]);
    assert_eq!(color_of(&mut a, "sick", "● unhealthy"), Color::Yellow);
  }

  #[test]
  fn shows_cpu_and_memory_of_what_runs() {
    let mut a = app();
    let now = Instant::now();
    let id =
      |a: &App, name: &str| a.containers.iter().find(|x| x.name() == name).unwrap().id.clone();
    let (web, db, old) = (id(&a, "shop-web-1"), id(&a, "shop-db-1"), id(&a, "old"));
    let at = |cpu, mem| Sample { cpu, system: 0, cpus: 2, mem };
    let then = |cpu, system| Sample { cpu, system, cpus: 2, mem: 12 << 20 };

    // one sample has the memory, two the load between them
    a.take(
      Msg::Stats(vec![
        (web.clone(), Sample { system: 4_000, ..at(1_000, 11 << 20) }),
        (old.clone(), at(5, 5)),
      ]),
      now,
    );
    let rows = screen(&mut a, 100);
    assert_eq!(
      rows[5].trim_end(),
      "          ● up now           –    11M  shop-web-1  nginx:alpine  8080→80"
    );
    a.take(Msg::Stats(vec![(web.clone(), then(2_000, 8_000)), (db.clone(), at(1, 3 << 30))]), now);
    let rows = screen(&mut a, 100);
    assert_eq!(
      rows[5].trim_end(),
      "          ● up now          50    12M  shop-web-1  nginx:alpine  8080→80"
    );
    assert_eq!(
      rows[4].trim_end(),
      "          ● up now           –   3.0G  shop-db-1   redis:alpine  –"
    );
    assert!(!row(&rows, " old ").contains('5'));

    // a project's row has what its containers take together
    assert_eq!(rows[2].trim_end(), " shop     ● 3 of 3 up       50   3.0G");

    // colored as a load of the VM's 2 cores; a sample without a change keeps the last load
    assert_eq!(color_of(&mut a, "shop-web-1", "50"), Color::Green);
    a.take(Msg::Stats(vec![(web.clone(), then(2_000, 8_000))]), now);
    row(&screen(&mut a, 100), "50    12M  shop-web-1");
    for (cpu, system, shown, color) in [
      (2_150, 12_000, "7.5", Color::Green),
      (5_010, 16_000, "143", Color::Red),
      (6_910, 20_000, "95", Color::Yellow),
    ] {
      a.take(Msg::Stats(vec![(web.clone(), then(cpu, system))]), now);
      assert_eq!(color_of(&mut a, "shop-web-1", shown), color, "{shown}");
    }

    // stopped, its numbers go
    a.containers.iter_mut().filter(|x| x.id == web).for_each(|x| x.state = "exited".into());
    let (containers, images, volumes) = (a.containers.clone(), a.images.clone(), a.volumes.clone());
    a.take(Msg::Lists(Ok((containers, images, volumes))), now);
    assert!(!a.stats.contains_key(&web) && a.stats.contains_key(&db));
    row(&screen(&mut a, 100), "–      –  shop-web-1");
  }

  #[test]
  fn starts_stops_and_restarts() {
    let mut a = app();
    let ids = |a: &App, names: &[&str]| -> Vec<String> {
      let id = |name: &&str| a.containers.iter().find(|x| x.name() == *name).unwrap().id.clone();
      names.iter().map(id).collect()
    };

    // a project that runs stops as Compose stops it, once asked: web before the api it
    // depends on
    let shop = vec![ids(&a, &["shop-web-1"]), ids(&a, &["shop-api-1", "shop-db-1"])];
    assert_eq!(press(&mut a, &[KeyCode::Char(' ')]), Action::None);
    assert_eq!(said(&a), "Stop shop?: 3 containers: shop-api-1, shop-db-1, shop-web-1");
    // a stop shows no size: Docker is not asked to measure its disk for it
    assert!(!a.sized());
    let rows = screen(&mut a, 100);
    row(&rows, "╭─ Stop shop? ─");
    row(&rows, "── enter stop | esc cancel ─╯");
    let (what, name, rows) = job(&mut a, &[KeyCode::Enter]);
    assert_eq!((what, name.as_str()), (What::Stop(shop), "shop"));
    assert_eq!(rows, ["shop-api-1", "shop-db-1", "shop-web-1", "project shop"]);
    assert!(screen(&mut a, 100)[23].contains("| space stop |"));

    // Esc leaves it running
    assert_eq!(press(&mut a, &[KeyCode::Char(' '), KeyCode::Esc]), Action::None);
    assert!(a.window.is_none());

    // restarts in the order of its dependencies, once asked: web after api
    press(&mut a, &[KeyCode::Char('r')]);
    assert_eq!(said(&a), "Restart shop?: 3 containers: shop-api-1, shop-db-1, shop-web-1");
    row(&screen(&mut a, 100), "── enter restart | esc cancel ─╯");
    let (what, ..) = job(&mut a, &[KeyCode::Enter]);
    let What::Restart(order) = what else { panic!() };
    let at = |name: &str| order.iter().position(|x| *x == ids(&a, &[name])[0]).unwrap();
    assert!(order.len() == 3 && at("shop-api-1") < at("shop-web-1"));

    // partly up, it stops those; all stopped, it starts in the same order, without asking
    a.containers
      .iter_mut()
      .filter(|x| x.name() == "shop-db-1")
      .for_each(|x| x.state = "exited".into());
    press(&mut a, &[KeyCode::Char(' ')]);
    assert_eq!(said(&a), "Stop shop?: 2 containers: shop-api-1, shop-web-1");
    let (what, ..) = job(&mut a, &[KeyCode::Enter]);
    assert_eq!(what, What::Stop(vec![ids(&a, &["shop-web-1"]), ids(&a, &["shop-api-1"])]));
    a.containers
      .iter_mut()
      .filter(|x| x.project().is_some())
      .for_each(|x| x.state = "exited".into());
    let (what, ..) = job(&mut a, &[KeyCode::Char(' ')]);
    let What::Start(order) = what else { panic!() };
    let at = |name: &str| order.iter().position(|x| *x == ids(&a, &[name])[0]).unwrap();
    assert!(order.len() == 3 && at("shop-api-1") < at("shop-web-1"));
    assert!(screen(&mut a, 100)[23].contains("| space start |"));
    assert!(!screen(&mut a, 100)[23].contains("restart"));

    // one container: its window says its image
    press(&mut a, &[KeyCode::Char('G'), KeyCode::Char(' ')]);
    assert_eq!(said(&a), "Stop sick?: alpine");
    let (what, name, rows) = job(&mut a, &[KeyCode::Enter]);
    assert_eq!(
      (what, name.as_str(), rows),
      (What::Stop(vec![ids(&a, &["sick"])]), "sick", vec!["sick".to_string()])
    );
    press(&mut a, &[KeyCode::Up]);
    assert_eq!(job(&mut a, &[KeyCode::Char(' ')]).0, What::Start(ids(&a, &["old"])));
    assert_eq!(
      job(&mut a, &[KeyCode::Char('к'), KeyCode::Enter]).0,
      What::Restart(ids(&a, &["old"]))
    );

    // paused or restarting, it is stopped
    for (name, ups) in [("loop", 4), ("frozen", 6)] {
      press(&mut a, &[KeyCode::Char('G')]);
      press(&mut a, &vec![KeyCode::Up; ups]);
      let stop = job(&mut a, &[KeyCode::Char(' '), KeyCode::Enter]).0;
      assert_eq!(stop, What::Stop(vec![ids(&a, &[name])]));
    }
  }

  #[test]
  fn deletes_only_after_a_confirmation() {
    let mut a = app();
    press(&mut a, &[KeyCode::Char('G'), KeyCode::Up]);
    press(&mut a, &[KeyCode::Char('d')]);
    assert!(a.sized());
    let rows = screen(&mut a, 100);
    for x in [
      "╭─ Remove old? ─",
      " 8K ─╮",
      "│  alpine ",
      "│  This cannot be undone ",
      "── enter delete | esc cancel ─╯",
    ] {
      row(&rows, x);
    }

    // the keys are on the border, lit as every hint; what can't be taken back is dim
    assert_eq!(color_of(&mut a, "enter delete", "enter"), KEY);
    assert_eq!(color_of(&mut a, "enter delete", "delete"), TEXT);
    assert_eq!(color_of(&mut a, "enter delete", "esc"), KEY);
    assert_eq!(color_of(&mut a, "This cannot be undone", "This"), DIM);
    assert_eq!(color_of(&mut a, "│  alpine", "alpine"), TEXT);

    // no: Esc. No other key answers, or reaches the list under the window
    assert_eq!(press(&mut a, &[KeyCode::Esc]), Action::None);
    assert!(a.window.is_none());
    press(&mut a, &[KeyCode::Char('d')]);
    for key in ['y', 'n', 'н', 'h', 'l', 'j', 'd', ' ', 'r', 'G', '2'] {
      assert_eq!(press(&mut a, &[KeyCode::Char(key)]), Action::None, "{key}");
    }

    assert_eq!(press(&mut a, &[KeyCode::Left, KeyCode::Right, KeyCode::Down]), Action::None);
    assert!(a.window.is_some() && a.picked().unwrap().0 == "old");

    // yes: Enter
    let old = a.picked().unwrap().1[0].id.clone();
    let (what, name, rows) = job(&mut a, &[KeyCode::Enter]);
    assert_eq!(
      (what, name.as_str(), rows),
      (What::Remove(vec![vec![old]], None), "old", vec!["old".to_string()])
    );
    assert!(a.window.is_none());

    // Enter alone opens no window to answer: a held one deletes nothing
    assert_eq!(press(&mut a, &[KeyCode::Enter, KeyCode::Enter, KeyCode::Enter]), Action::None);
    press(&mut a, &[KeyCode::Esc]);
    assert!(a.window.is_none() && a.picked().unwrap().0 == "old");

    // one that runs is stopped first, which the window says
    press(&mut a, &[KeyCode::Down, KeyCode::Char('d')]);
    assert_eq!(
      said(&a),
      "Remove sick?: alpine | It runs: it is stopped first | This cannot be undone"
    );

    // a project goes with its networks, not its volumes
    press(&mut a, &[KeyCode::Esc, KeyCode::Char('g'), KeyCode::Char('d')]);
    let rows = screen(&mut a, 100);
    row(&rows, "╭─ Remove shop? ─");
    row(&rows, " 88K ─╮");
    row(&rows, "│  3 containers: shop-api-1, shop-db-1, shop-web-1 ");
    row(&rows, "│  Stops those up. Its networks go too, its volumes stay   │");

    // as Compose takes it down: web before the api it depends on
    let (what, name, rows) = job(&mut a, &[KeyCode::Enter]);
    let What::Remove(waves, project) = what else { panic!() };
    let waves: Vec<Vec<String>> = waves.iter().map(|x| named(&a, x)).collect();
    assert_eq!(waves, [vec!["shop-web-1"], vec!["shop-api-1", "shop-db-1"]]);
    assert_eq!(rows, ["shop-api-1", "shop-db-1", "shop-web-1", "project shop"]);
    assert_eq!((project.as_deref(), name.as_str()), (Some("shop"), "shop"));
  }

  #[test]
  fn a_click_presses_a_key_of_the_window() {
    use ratatui::crossterm::event::{MouseButton, MouseEventKind};
    use ratatui::layout::Position;

    use super::super::tests::click;

    let left = MouseEventKind::Down(MouseButton::Left);
    let mut a = app();
    press(&mut a, &[KeyCode::Char('G'), KeyCode::Char('d')]);
    let rows = screen(&mut a, 100);
    let [yes, no] = a.hits.answers.map(|x| x.as_position());
    let at = |x: Position, n: usize| -> String {
      rows[usize::from(x.y)].chars().skip(usize::from(x.x)).take(n).collect()
    };
    assert_eq!((at(yes, 12).as_str(), at(no, 10).as_str()), ("enter delete", "esc cancel"));

    // inside the window but on no key nothing, the wheel nothing
    let inside = a.hits.window.as_position();
    assert_eq!(click(&mut a, left, Position::new(inside.x + 3, inside.y + 2)), Action::None);
    assert_eq!(click(&mut a, MouseEventKind::ScrollDown, yes), Action::None);
    assert!(a.window.is_some() && a.picked().unwrap().0 == "sick");

    // on Esc's key, or outside the window: no
    assert_eq!(click(&mut a, left, no), Action::None);
    assert!(a.window.is_none());
    press(&mut a, &[KeyCode::Char('d')]);
    screen(&mut a, 100);
    assert_eq!(click(&mut a, left, Position::new(1, 3)), Action::None);
    assert!(a.window.is_none() && a.picked().unwrap().0 == "sick");

    // on Enter's key: yes
    press(&mut a, &[KeyCode::Char('d')]);
    screen(&mut a, 100);
    assert!(matches!(click(&mut a, left, Position::new(yes.x + 9, yes.y)), Action::Job(_)));
    assert!(a.window.is_none());
  }

  #[test]
  fn the_panel_follows_the_selection() {
    let mut a = app();
    press(&mut a, &[KeyCode::Down, KeyCode::Down, KeyCode::Down]);
    assert!(!screen(&mut a, 100).concat().contains("Command"));
    press(&mut a, &[KeyCode::Char('i')]);
    let rows = screen(&mut a, 100);
    assert!(
      rows[17].starts_with("── shop-web-1 ──") && rows[17].ends_with("── esc close ──"),
      "{}",
      rows[17]
    );
    assert_eq!(rows[18].trim_end(), " Command   /docker-entrypoint.sh nginx -g 'daemon off;'");
    assert_eq!(
      rows[19].trim_end(),
      " Mounts    /private/tmp/lodka-tui/demo/shop/site → /usr/share/nginx/html"
    );
    assert!(
      rows[20].starts_with(" Image     nginx:alpine  ") && rows[20].contains(" State     running")
    );
    assert!(
      rows[21].starts_with(" Ports     8080→80  ") && rows[21].contains(" Networks  shop_default")
    );
    assert!(
      rows[22].starts_with(" Created   2026-12-1") && rows[22].contains(" ID        "),
      "{}",
      rows[22]
    );
    assert!(cell_of(&mut a, "Command", "Command").modifier.contains(Modifier::DIM));

    // the list keeps the rows above it, the selection in them
    assert!(rows[16].trim().is_empty() && rows[5].contains("shop-web-1"));
    press(&mut a, &[KeyCode::Char('G')]);
    let rows = screen_of(&mut a, 100, 16);
    assert!(rows[8].contains("sick") && rows[9].starts_with("── sick ──"), "{rows:#?}");
    assert!(rows[12].contains("State     running, unhealthy"));

    // a project's folder and file; one that failed, its exit code; a volume by its name
    press(&mut a, &[KeyCode::Char('g')]);
    let rows = screen(&mut a, 100);
    assert_eq!(rows[18].trim_end(), " Folder    /private/tmp/lodka-tui/demo/shop");
    assert_eq!(rows[19].trim_end(), " Config    /private/tmp/lodka-tui/demo/shop/compose.yaml");
    assert_eq!(rows[20].trim_end(), " Containers3 of 3 up");
    press(&mut a, &[KeyCode::Down, KeyCode::Down]);
    row(&screen(&mut a, 100), " Mounts    shop_dbdata → /data");
    press(&mut a, &[KeyCode::Down, KeyCode::Down]);
    row(&screen(&mut a, 100), "State     exited with code 3");

    // narrow, one column; on a short screen the list keeps its rows and the panel waits
    let rows = screen(&mut a, 60);
    assert!(
      rows[14].starts_with("── failed ──") && rows[17].trim_end() == " Image     alpine",
      "{rows:#?}"
    );
    assert!(!screen_of(&mut a, 100, 13).concat().contains("Command"));
    assert!(screen_of(&mut a, 100, 14).concat().contains("Command"));

    // Esc closes it, `i` too; other tabs have none
    press(&mut a, &[KeyCode::Esc]);
    assert!(!a.panel);
    press(&mut a, &[KeyCode::Char('ш'), KeyCode::Char('i')]);
    assert!(!a.panel);
    press(&mut a, &[KeyCode::Char('i'), KeyCode::Char('2')]);
    assert!(!screen(&mut a, 100).concat().contains("esc close"));
    press(&mut a, &[KeyCode::Char('2'), KeyCode::Char('i')]);
    assert!(a.panel);
  }

  #[test]
  fn opens_what_a_container_has_on_the_mac() {
    let mut a = app();
    let dir = std::env::temp_dir().join(format!("lodka-tui-folder-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("site")).unwrap();

    // a project's folder is not on this Mac: said in a window, not opened
    assert_eq!(press(&mut a, &[KeyCode::Char('e')]), Action::None);
    assert_eq!(said(&a), "Cannot show /private/tmp/lodka-tui/demo/shop: It is not on this Mac");
    let rows = screen(&mut a, 100);
    row(&rows, "╭─ Cannot show /private/tmp/lodka-tui/demo/shop ─");
    row(&rows, "── enter ok ─╯");
    assert!(!screen(&mut a, 100)[23].contains("Finder"));
    press(&mut a, &[KeyCode::Enter]);
    assert!(a.window.is_none());
    for c in a.containers.iter_mut().filter(|x| x.project().is_some()) {
      c.labels.insert(WORKDIR.into(), dir.to_string_lossy().into_owned());
    }

    assert!(screen(&mut a, 100)[23].contains("| Finder |"));
    assert_eq!(press(&mut a, &[KeyCode::Char('e')]), Action::Reveal(dir.clone()));
    assert_eq!(press(&mut a, &[KeyCode::Down, KeyCode::Char('у')]), Action::Reveal(dir.clone()));

    // of no project: its first folder from the Mac's shared ones, not the VM's own
    press(&mut a, &[KeyCode::Char('G')]);
    assert_eq!(press(&mut a, &[KeyCode::Char('e')]), Action::None);
    assert_eq!(said(&a), "Cannot show sick: It has no folder of the Mac");
    press(&mut a, &[KeyCode::Esc]);
    let mount = |source: &Path| docker::Mount {
      kind: "bind".into(),
      source: source.to_string_lossy().into(),
      ..Default::default()
    };
    let last = a.containers.iter_mut().find(|x| x.name() == "sick").unwrap();
    last.mounts = vec![mount(Path::new("/var/lib/docker")), mount(&dir.join("site"))];
    assert_eq!(press(&mut a, &[KeyCode::Char('e'), KeyCode::Esc]), Action::None);
    a.info.folders = vec![dir.clone()];
    assert_eq!(press(&mut a, &[KeyCode::Char('e')]), Action::Reveal(dir.join("site")));

    // the first published TCP port in the browser, which the hints offer only then
    press(&mut a, &[KeyCode::Char('g'), KeyCode::Down, KeyCode::Down, KeyCode::Down]);
    assert!(screen(&mut a, 120)[23].contains("| open |"));
    assert_eq!(press(&mut a, &[KeyCode::Char('o')]), Action::Browse(8080));
    assert_eq!(press(&mut a, &[KeyCode::Up, KeyCode::Char('щ')]), Action::None);
    assert_eq!(said(&a), "Cannot open shop-db-1: It publishes no TCP port");
    assert!(!screen(&mut a, 120)[23].contains("open"));
    press(&mut a, &[KeyCode::Esc]);
    assert_eq!(press(&mut a, &[KeyCode::Char('g'), KeyCode::Char('o')]), Action::None);
    assert!(a.window.is_none() && a.msg.content.is_empty());

    // the name to the clipboard
    assert_eq!(press(&mut a, &[KeyCode::Char('c')]), Action::Copy("shop".into()));
    assert_eq!(
      press(&mut a, &[KeyCode::Down, KeyCode::Char('с')]),
      Action::Copy("shop-api-1".into())
    );
    assert_eq!(a.msg, faint("Copied"));

    // a shell in one that runs
    let id = a.picked().unwrap().1[0].id.clone();
    assert!(screen(&mut a, 120)[23].contains("| x shell |"));
    assert_eq!(press(&mut a, &[KeyCode::Char('x')]), Action::Shell(id, None, "shop-api-1".into()));
    assert_eq!(press(&mut a, &[KeyCode::Char('g'), KeyCode::Char('x')]), Action::None);
    press(&mut a, &[KeyCode::Char('G'), KeyCode::Up]);
    assert!(!screen(&mut a, 120)[23].contains("shell"));
    assert_eq!(press(&mut a, &[KeyCode::Char('ч')]), Action::None);
    assert_eq!(said(&a), "No shell in old: It is not running");
    std::fs::remove_dir_all(&dir).unwrap();
  }
}
