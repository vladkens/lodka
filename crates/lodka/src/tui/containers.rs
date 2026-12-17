// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! The Containers tab: a container a row with its Compose project, its state, CPU, memory and
//! ports; the info panel of the selected one.

use std::cmp::Ordering;
use std::path::{Path, PathBuf};

use ratatui::Frame;
use ratatui::layout::{Margin, Rect};
use ratatui::style::Color;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, Paragraph, Row as Cells};

use super::docker::{self, Container, Df, WORKDIR};
use super::widgets::{
  BORDER, DASH, DIM, GAP, dim, faint, fmt_age, fmt_size, fmt_time, heading, hints, left, right,
  several, shorten, shorten_end, text, tilde,
};
use super::{App, Job, Sort, Tab, What, Window, fmt_load, load_color};

/// Cells of STATE (`○ exited 11mo`, `● 10 of 12 up`), and of CPU% and MEM each.
const STATE: u16 = 13;
const LOAD: u16 = 6;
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

/// A row of the tab: a container, and whether it is of a project.
pub struct Row<'a>(&'a Container, bool);

impl Row<'_> {
  /// What tells the row from the others: the container's id.
  pub fn key(&self) -> String {
    self.0.id.clone()
  }
}

/// The rows: one a container, each with its project in a column, those `/` finds by name,
/// project or image, in the tab's order: by name; by CPU or memory, the most first, what stopped
/// last; by project, those of none last. Ties go by name.
pub fn rows<'a>(all: &'a [Container], app: &App) -> Vec<Row<'a>> {
  // a project's page: its containers in the order they start, whatever `/` finds
  if let Some((name, _)) = &app.project {
    let theirs: Vec<&Container> =
      all.iter().filter(|c| c.project() == Some(name.as_str())).collect();
    let order = docker::ordered(&theirs);
    let at = |id: &String| theirs.iter().find(|c| c.id == *id).map(|&c| Row(c, true));
    return order.iter().filter_map(at).collect();
  }

  let (by, rev) = app.chosen.orders[Tab::Containers as usize];
  let stat = |c: &Container| app.stats.get(&c.id).filter(|_| c.up());
  let load = |c: &Container| stat(c).and_then(|x| x.1).unwrap_or(-1.0);
  let mem = |c: &Container| stat(c).map_or(0, |x| x.0.mem);
  let found =
    |c: &&Container| app.finds(Tab::Containers, &[c.name(), c.project().unwrap_or(""), image(c)]);
  let mut out: Vec<&Container> = all.iter().filter(found).collect();
  out.sort_by(|a, b| {
    let first = match by {
      Sort::Cpu => load(b).total_cmp(&load(a)),
      Sort::Mem => mem(b).cmp(&mem(a)),
      Sort::Name => Ordering::Equal,
      _ => (a.project().is_none(), a.project()).cmp(&(b.project().is_none(), b.project())),
    };

    first.then_with(|| a.name().cmp(b.name()))
  });

  if rev {
    out.reverse();
  }

  out.into_iter().map(|c| Row(c, c.project().is_some())).collect()
}

/// A container's mark, its color and its state in a word: green when it runs, yellow while it
/// restarts, is paused or unhealthy, red after a failure, none when it stopped.
pub fn kind(c: &Container) -> (&'static str, Color, &str) {
  match c.state.as_str() {
    "running" if c.unhealthy() => ("●", Color::Yellow, "unhealthy"),
    "running" => ("●", Color::Green, "up"),
    "restarting" | "paused" => ("●", Color::Yellow, &c.state),
    "exited" | "dead" if c.code != 0 => ("○", Color::Red, "exited"),
    "exited" => ("○", DIM, "exited"),
    x => ("○", DIM, x),
  }
}

/// A container's state as its row shows it: the mark alone in a color, the word, how long.
pub fn state(c: &Container, now: i64) -> Vec<Span<'static>> {
  let (mark, color, word) = kind(c);
  let age = match word {
    "up" | "exited" => c.since.map(|t| format!(" {}", fmt_age(t, now))).unwrap_or_default(),
    _ => String::new(),
  };

  vec![Span::styled(mark, color), text(format!(" {word}{age}"))]
}

/// A container's image as its row shows it: a name, or the start of an id.
fn image(c: &Container) -> &str {
  match c.image.strip_prefix("sha256:") {
    Some(x) => &x[..x.len().min(12)],
    None => &c.image,
  }
}

impl App {
  pub fn container_rows(&self) -> Vec<Row<'_>> {
    rows(&self.containers, self)
  }

  /// The selected row's name and its container; on the Projects tab, the selected project's
  /// and its containers.
  pub fn picked(&self) -> Option<(String, Vec<&Container>)> {
    if self.tab == Tab::Projects {
      return self.picked_project();
    }

    let row = self.container_rows().into_iter().find(|x| x.key() == self.sel());
    row.map(|Row(c, _)| (c.name().to_string(), vec![c]))
  }

  /// The window before the selected container goes.
  pub fn ask_container(&self) -> Option<Window> {
    let (name, all) = self.picked()?;
    let ids: Vec<String> = all.iter().map(|x| x.id.clone()).collect();
    let size = written(self.df.as_ref(), &ids);

    let up = all.iter().any(|x| x.up());
    let text = match up {
      true => format!("{name} will be stopped and deleted with the {{size}} it wrote."),
      false => format!("{name} will be deleted with the {{size}} it wrote."),
    };

    let mut rows = ids;
    rows.push(self.sel().to_string());
    rows.dedup();
    let waves = docker::waves(&all).into_iter().rev().collect();
    let job = What::Remove(waves, None, vec![]);
    let job = Job { what: job, name: name.clone(), rows };
    let x = Window::ask("Delete container?", text, size, "delete", job);
    Some(self.with_volumes(x, &all, None))
  }

  /// The selected row's folder on the Mac: its project's, else the first folder mounted in the
  /// container from those the VM shares. Without one: what a window says of it.
  pub fn folder(&self) -> Option<Result<PathBuf, (&'static str, String)>> {
    let (name, all) = self.picked()?;
    let shared = |x: &Path| self.info.folders.iter().any(|f| x.starts_with(f));
    let binds = all.iter().flat_map(|c| &c.mounts).filter(|m| m.kind == "bind");
    let bind = binds.map(|m| PathBuf::from(&m.source)).find(|x| shared(x));
    let project = all.iter().find_map(|c| c.labels.get(WORKDIR)).map(PathBuf::from);
    Some(match project.or(bind) {
      Some(x) if x.exists() => Ok(x),
      Some(x) => Err(("Cannot show", format!("{} is not on this Mac.", tilde(&x)))),
      None => Err(("Cannot show", format!("{name} has no folder on the Mac."))),
    })
  }

  pub fn draw_containers(&mut self, f: &mut Frame, inner: Rect) {
    let now = self.at;
    let rows = self.container_rows();
    // the columns fit all the containers, so they stay as `/` finds; a project's page, its own
    let all: Vec<&Container> = match self.project {
      Some(_) => rows.iter().map(|x| x.0).collect(),
      None => self.containers.iter().collect(),
    };

    let widest =
      |of: &dyn Fn(&Container) -> usize| all.iter().map(|&c| of(c)).max().unwrap_or(0) as u16;

    // a column is as wide as its widest value, up to a limit; the last one shown takes the rest
    let projects = widest(&|c| c.project().map_or(0, |x| x.chars().count()));
    // a sorted header has its arrow: `NAME ↑`, `PROJECT ↑`
    let w_project = projects.clamp(9, PROJECT);
    // on a project's page, its containers are a part of it, under their own header
    let page = self.project.is_some();
    let w_name = widest(&|c| c.name().chars().count()).clamp(if page { 10 } else { 6 }, NAME);
    let w_image = widest(&|c| image(c).chars().count()).clamp(5, IMAGE);
    let w_ports = widest(&|c| c.published().join(" ").chars().count()).clamp(5, PORTS);

    // narrow, the project gives way first, then the image, the ports, memory and CPU; the name
    // and the state always show
    let mut need = w_name + GAP + STATE;
    let mut fits = |w: u16, there: bool| {
      let fits = there && need + w + GAP <= inner.width;
      need += if fits { w + GAP } else { 0 };
      fits
    };

    let has_load = fits(2 * LOAD + GAP, true);
    let has_ports = fits(w_ports, has_load);
    let has_image = fits(w_image, has_ports);
    let has_project = fits(w_project, has_image && projects > 0 && !page);
    let shown = [true, true, has_load, has_load, has_project, has_image, has_ports];
    let only = |cells: [Cell<'static>; 7]| -> Vec<Cell<'static>> {
      cells.into_iter().zip(shown).filter(|x| x.1).map(|x| x.0).collect()
    };

    let widths = [w_name, STATE, LOAD, LOAD, w_project, w_image, w_ports];
    let mut widths: Vec<u16> = widths.into_iter().zip(shown).filter(|x| x.1).map(|x| x.0).collect();
    widths.pop();
    // the cells of the ports, which are last when they show
    let room = usize::from(inner.width.saturating_sub(widths.iter().map(|w| w + GAP).sum()));

    // the page's rows go in the order they start: no column is sorted
    let (sort, rev) = self.chosen.orders[Tab::Containers as usize];
    let head = |of: Option<Sort>, name: &str| sort.head(rev, of.filter(|_| !page), name);
    let header = only([
      Cell::from(head(Some(Sort::Name), if page { "CONTAINERS" } else { "NAME" })),
      Cell::from(head(None, "STATE")),
      Cell::from(Line::from(head(Some(Sort::Cpu), "CPU%")).right_aligned()),
      Cell::from(Line::from(head(Some(Sort::Mem), "MEM")).right_aligned()),
      Cell::from(head(Some(Sort::Project), "PROJECT")),
      Cell::from(head(None, "IMAGE")),
      Cell::from(head(None, "PORTS")),
    ]);

    let cells = rows.iter().map(|row| {
      let doing = self.busy.get(&row.key()).map(|x| vec![faint(*x)]);
      let cpu = |x: Option<f64>| match x {
        Some(x) => Span::styled(fmt_load(x), load_color(x, self.info.conf.cpus)),
        None => dim(DASH),
      };

      let mem = |x: Option<u64>| x.map_or(dim(DASH), |x| text(fmt_size(x)));
      let Row(c, inside) = row;
      Cells::new(only({
        let stat = self.stats.get(&c.id).filter(|_| c.up());
        let port = match several(&c.published(), " ", room) {
          x if x.is_empty() => dim(DASH),
          x => text(x),
        };

        let project = match c.project() {
          Some(x) if *inside => text(shorten_end(x, usize::from(w_project))),
          _ => dim(DASH),
        };

        [
          Cell::from(text(shorten_end(c.name(), usize::from(w_name)))),
          Cell::from(Line::from(doing.unwrap_or_else(|| state(c, now)))),
          Cell::from(Line::from(cpu(stat.and_then(|x| x.1))).right_aligned()),
          Cell::from(Line::from(mem(stat.map(|x| x.0.mem))).right_aligned()),
          Cell::from(project),
          Cell::from(text(shorten_end(image(c), usize::from(w_image)))),
          Cell::from(port),
        ]
      }))
    });

    let cells: Vec<Cells> = cells.collect();
    let cols = self.draw_rows(f, inner, &widths, header, cells);
    let sorts =
      [Some(Sort::Name), None, Some(Sort::Cpu), Some(Sort::Mem), Some(Sort::Project), None, None];
    let sorts = sorts.into_iter().zip(shown).filter(|x| x.1).map(|x| x.0.filter(|_| !page));
    self.hits.heads = sorts.zip(cols).filter_map(|(x, r)| Some((x?, r))).collect();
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

    let c = all[0];
    let (long, fields): (Fields, Fields) = {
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
        ("Created", fmt_time(c.created, false)),
        ("ID", c.id[..c.id.len().min(12)].to_string()),
      ];
      (long, fields)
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

pub fn mount(m: &docker::Mount) -> String {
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

  use ratatui::crossterm::event::{KeyCode, MouseButton, MouseEventKind};
  use ratatui::layout::Position;
  use ratatui::style::Modifier;

  use super::super::docker::Sample;
  use super::super::tests::{app, cell_of, click, color_of, press, row, said, screen, screen_of};
  use super::super::widgets::TEXT;
  use super::super::{Action, Msg};
  use super::*;

  const LEFT: MouseEventKind = MouseEventKind::Down(MouseButton::Left);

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

  fn names(a: &App) -> Vec<String> {
    a.container_rows().iter().map(|Row(c, _)| c.name().to_string()).collect()
  }

  fn ids(a: &App, names: &[&str]) -> Vec<String> {
    let id = |name: &&str| a.containers.iter().find(|x| x.name() == *name).unwrap().id.clone();
    names.iter().map(id).collect()
  }

  /// The header's names, one space apart.
  fn head(a: &mut App, w: u16) -> String {
    screen(a, w)[2].split_whitespace().collect::<Vec<_>>().join(" ")
  }

  #[test]
  fn lists_containers_with_their_project() {
    let mut a = app();
    let want = [
      "shop-api-1",
      "shop-db-1",
      "shop-web-1",
      "failed",
      "frozen",
      "healthy",
      "loop",
      "made",
      "notes",
      "old",
      "sick",
    ];
    assert_eq!(names(&a), want);

    // a container a row, its project in a column, a dash for none; over them how many in
    // each state
    let rows = screen(&mut a, 100);
    assert!(rows[1].starts_with(" / search "));
    assert!(rows[1].contains("   11 containers   ● 5 up   ● 1 unhealthy   ● 1 restarting"));
    let want = [
      " NAME        STATE            CPU%     MEM  PROJECT ↑  IMAGE         PORTS",
      " shop-api-1  ● up now            –       –  shop       alpine        –",
      " shop-db-1   ● up now            –       –  shop       redis:alpine  –",
      " shop-web-1  ● up now            –       –  shop       nginx:alpine  8080→80",
      " failed      ○ exited now        –       –  –          alpine        –",
    ];
    for (i, x) in want.iter().enumerate() {
      assert_eq!(rows[2 + i].trim_end(), *x);
    }

    for x in ["● paused", "● restarting", "○ created", "● unhealthy"] {
      row(&rows, x);
    }

    // many ports: those that fit, then how many more
    let web = a.containers.iter_mut().find(|x| x.name() == "shop-web-1").unwrap();
    let port = |n: u16| docker::Port { private_port: n, public_port: 8000 + n, kind: "tcp".into() };
    web.ports = (80..90).map(port).collect();
    assert!(row(&screen(&mut a, 100), "shop-web-1").trim_end().ends_with("8081→81 8082→82 +7"));
    assert!(row(&screen(&mut a, 120), "shop-web-1").trim_end().ends_with("8084→84 8085→85 +4"));
    assert!(
      row(&screen(&mut a, 80), "shop-web-1")
        .trim_end()
        .ends_with("  8080→80 8081→81 8082→82 8083→83 +6")
    );
  }

  #[test]
  fn sorts_by_project_name_cpu_and_memory() {
    let mut a = app();
    let now = Instant::now();
    let at = |cpu, system, mem| Sample { cpu, system, cpus: 2, mem };
    let [web, db, notes] =
      [&["shop-web-1"], &["shop-db-1"], &["notes"]].map(|x| ids(&a, x)[0].clone());
    a.take(Msg::Stats(vec![(web.clone(), at(0, 0, 1)), (notes.clone(), at(0, 0, 2))]), now);
    a.take(
      Msg::Stats(vec![
        (web.clone(), at(1_000, 4_000, 11 << 20)),
        (db.clone(), at(1, 1, 3 << 30)),
        (notes.clone(), at(3_000, 4_000, 1 << 20)),
      ]),
      now,
    );

    // `s` sorts by the next column to the right, from the last to the first: the name, which
    // the UI opens on; CPU and memory, the most first and what shows none last, by name; then
    // the project again
    press(&mut a, &[KeyCode::Char('s')]);
    assert_eq!(names(&a)[..4], ["failed", "frozen", "healthy", "loop"]);
    assert_eq!(head(&mut a, 100), "NAME ↑ STATE CPU% MEM PROJECT IMAGE PORTS");
    press(&mut a, &[KeyCode::Char('s')]);
    assert_eq!(names(&a)[..4], ["notes", "shop-web-1", "failed", "frozen"]);
    assert_eq!(head(&mut a, 100), "NAME STATE CPU% ↓ MEM PROJECT IMAGE PORTS");
    press(&mut a, &[KeyCode::Char('ы')]);
    assert_eq!(names(&a)[..4], ["shop-db-1", "shop-web-1", "notes", "failed"]);
    assert_eq!(head(&mut a, 100), "NAME STATE CPU% MEM ↓ PROJECT IMAGE PORTS");
    press(&mut a, &[KeyCode::Char('s')]);
    assert_eq!(names(&a)[..3], ["shop-api-1", "shop-db-1", "shop-web-1"]);

    // `S` turns the order, and a sort by another column sets it back
    press(&mut a, &[KeyCode::Char('S')]);
    assert_eq!(names(&a)[..2], ["sick", "old"]);
    assert_eq!(names(&a)[8..], ["shop-web-1", "shop-db-1", "shop-api-1"]);
    assert_eq!(head(&mut a, 100), "NAME STATE CPU% MEM PROJECT ↓ IMAGE PORTS");
    press(&mut a, &[KeyCode::Char('s')]);
    assert_eq!(names(&a)[0], "failed");

    // a click on a header sorts by it, on the sorted one again turns the order; STATE, IMAGE
    // and PORTS have none
    let top = screen(&mut a, 100).remove(2);
    let x = |text: &str| top[..top.find(text).unwrap()].chars().count() as u16;
    for (x, want) in [
      (x("MEM"), (Sort::Mem, false)),
      (x("MEM") + 1, (Sort::Mem, true)),
      (x("CPU%"), (Sort::Cpu, false)),
      (x("NAME"), (Sort::Name, false)),
      (x("PROJECT") + 4, (Sort::Project, false)),
      (x("STATE"), (Sort::Project, false)),
      (x("IMAGE"), (Sort::Project, false)),
      (x("PORTS"), (Sort::Project, false)),
    ] {
      click(&mut a, LEFT, Position::new(x, 2));
      assert_eq!(a.chosen.orders[Tab::Containers as usize], want, "{x}");
      screen(&mut a, 100);
    }

    // each tab has its own order
    press(&mut a, &[KeyCode::Char('2'), KeyCode::Char('s'), KeyCode::Char('1')]);
    assert_eq!(a.chosen.orders[Tab::Containers as usize], (Sort::Project, false));
  }

  #[test]
  fn narrow_the_project_goes_first() {
    let mut a = app();
    for (w, want) in [
      (77, "NAME STATE CPU% MEM PROJECT ↑ IMAGE PORTS"),
      (76, "NAME STATE CPU% MEM IMAGE PORTS"),
      (66, "NAME STATE CPU% MEM IMAGE PORTS"),
      (65, "NAME STATE CPU% MEM PORTS"),
      (52, "NAME STATE CPU% MEM PORTS"),
      (51, "NAME STATE CPU% MEM"),
      (43, "NAME STATE CPU% MEM"),
      (42, "NAME STATE"),
      (27, "NAME STATE"),
    ] {
      assert_eq!(head(&mut a, w), want, "{w}");
    }

    // the name always shows
    assert_eq!(screen(&mut a, 38)[5].trim_end(), " shop-web-1  ● up now");
    assert_eq!(screen(&mut a, 16)[5].trim_end(), " shop-web-1  ●");

    // with no project there is no column for one
    a.containers.retain(|x| x.project().is_none());
    assert_eq!(head(&mut a, 100), "NAME STATE CPU% MEM IMAGE PORTS");
    assert_eq!(
      screen(&mut a, 100)[3].trim_end(),
      " failed   ○ exited now        –       –  alpine  –"
    );
  }

  #[test]
  fn colors_a_state() {
    let mut a = app();
    press(&mut a, &[KeyCode::Char('G')]);

    // only the mark has a color, and a dash for no value is dim; a row is found past the sums
    // over the list, which say `failed` and `unhealthy` too
    for (mark, text, want) in [
      ("shop-web-1", "●", Color::Green),
      ("shop-web-1", "up now", TEXT),
      ("failed    ", "○", Color::Red),
      ("failed    ", "exited now", TEXT),
      ("old", "○", DIM),
      ("old", "exited now", TEXT),
      ("made", "○", DIM),
      ("frozen", "●", Color::Yellow),
      ("frozen", "paused", TEXT),
      ("● restarting", "●", Color::Yellow),
      (" healthy", "●", Color::Green),
      ("shop-web-1", "shop", TEXT),
      ("shop-web-1", "nginx:alpine", TEXT),
      ("shop-web-1", "8080→80", TEXT),
      ("shop-web-1", "–", DIM),
      ("failed    ", "–", DIM),
      ("STATE", "STATE", DIM),
      ("STATE", "NAME", DIM),
      ("STATE", "PROJECT ↑", TEXT),
    ] {
      assert_eq!(color_of(&mut a, mark, text), want, "{mark} {text}");
    }

    assert!(cell_of(&mut a, "STATE", "STATE").modifier.contains(Modifier::BOLD));

    // unhealthy, under the selection: the bar's text color
    assert_eq!(color_of(&mut a, "sick", "●"), TEXT);
    press(&mut a, &[KeyCode::Up]);
    assert_eq!(color_of(&mut a, "sick", "●"), Color::Yellow);
  }

  #[test]
  fn shows_cpu_and_memory_of_what_runs() {
    let mut a = app();
    let now = Instant::now();
    let [web, db, old] = [&["shop-web-1"], &["shop-db-1"], &["old"]].map(|x| ids(&a, x)[0].clone());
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
    assert_eq!(
      row(&screen(&mut a, 100), "shop-web-1").trim_end(),
      " shop-web-1  ● up now            –     11M  shop       nginx:alpine  8080→80"
    );
    a.take(Msg::Stats(vec![(web.clone(), then(2_000, 8_000)), (db.clone(), at(1, 3 << 30))]), now);
    let rows = screen(&mut a, 100);
    assert_eq!(
      row(&rows, "shop-web-1").trim_end(),
      " shop-web-1  ● up now           50     12M  shop       nginx:alpine  8080→80"
    );
    assert_eq!(
      row(&rows, "shop-db-1").trim_end(),
      " shop-db-1   ● up now            –    3.0G  shop       redis:alpine  –"
    );
    assert!(!row(&rows, " old ").contains('5'));

    // colored as a load of the VM's 2 cores; a sample without a change keeps the last load
    assert_eq!(color_of(&mut a, "shop-web-1", "50"), Color::Green);
    a.take(Msg::Stats(vec![(web.clone(), then(2_000, 8_000))]), now);
    row(&screen(&mut a, 100), "shop-web-1  ● up now           50     12M");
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
    assert!(row(&screen(&mut a, 100), "shop-web-1").contains("–       –  shop"));
  }

  #[test]
  fn starts_stops_and_restarts() {
    let mut a = app();

    // one that runs stops once asked; a stop shows no size, so Docker is not asked to measure
    // its disk for it
    assert_eq!(press(&mut a, &[KeyCode::Char(' ')]), Action::None);
    assert_eq!(said(&a), "Stop container? shop-api-1 will be stopped.");
    assert!(!a.sized());
    let rows = screen(&mut a, 100);
    row(&rows, "╭─ Stop container? ─");
    row(&rows, "[ Stop ]   [ No ]");
    let (what, name, rows) = job(&mut a, &[KeyCode::Enter]);
    assert_eq!((what, name.as_str()), (What::Stop(vec![ids(&a, &["shop-api-1"])]), "shop-api-1"));
    assert_eq!(rows, ["shop-api-1"]);
    assert!(screen(&mut a, 100)[23].contains("| space stop |"));

    // Esc, q or the other button leave it running
    for no in [&[KeyCode::Esc][..], &[KeyCode::Char('q')], &[KeyCode::Right, KeyCode::Enter]] {
      assert_eq!(press(&mut a, &[&[KeyCode::Char(' ')][..], no].concat()), Action::None);
      assert!(a.window.is_none() && a.jobs == 0, "{no:?}");
    }

    // the buttons: the first one selected, the arrows move between them, no further
    press(&mut a, &[KeyCode::Char(' '), KeyCode::Right, KeyCode::Right, KeyCode::Left]);
    assert_eq!(a.window.as_ref().map(|x| x.button), Some(0));
    assert_eq!(
      job(&mut a, &[KeyCode::Left, KeyCode::Enter]).0,
      What::Stop(vec![ids(&a, &["shop-api-1"])])
    );

    // restarts once asked
    press(&mut a, &[KeyCode::Char('r')]);
    assert_eq!(said(&a), "Restart container? shop-api-1 will be restarted.");
    row(&screen(&mut a, 100), "[ Restart ]   [ No ]");
    let (what, ..) = job(&mut a, &[KeyCode::Enter]);
    assert_eq!(what, What::Restart(ids(&a, &["shop-api-1"])));

    // one stopped starts without asking
    press(&mut a, &[KeyCode::Char('G'), KeyCode::Up]);
    assert!(screen(&mut a, 100)[23].contains("| space start |"));
    assert_eq!(job(&mut a, &[KeyCode::Char(' ')]).0, What::Start(ids(&a, &["old"])));
    assert_eq!(
      job(&mut a, &[KeyCode::Char('к'), KeyCode::Enter]).0,
      What::Restart(ids(&a, &["old"]))
    );

    // unhealthy, paused or restarting, it is stopped
    for (name, ups) in [("sick", 0), ("loop", 4), ("frozen", 6)] {
      press(&mut a, &[KeyCode::Char('G')]);
      press(&mut a, &vec![KeyCode::Up; ups]);
      let stop = job(&mut a, &[KeyCode::Char(' '), KeyCode::Enter]).0;
      assert_eq!(stop, What::Stop(vec![ids(&a, &[name])]), "{name}");
    }
  }

  #[test]
  fn deletes_only_after_a_confirmation() {
    let mut a = app();
    press(&mut a, &[KeyCode::Char('G'), KeyCode::Up]);
    press(&mut a, &[KeyCode::Char('d')]);
    assert!(a.sized());
    assert_eq!(
      said(&a),
      "Delete container? old will be deleted with the 8K it wrote. With volumes, fbffef0b363d \
       goes too, freeing 0B."
    );
    let rows = screen(&mut a, 100);
    for x in [
      "╭─ Delete container? ─",
      "│  old will be deleted with the 8K it wrote. With ",
      "│  volumes, fbffef0b363d goes too, freeing 0B. ",
      "│          [ Delete ]   [ With volumes ]   [ No ]          │",
    ] {
      row(&rows, x);
    }

    assert!(!rows.concat().contains("undone") && !rows.concat().contains("enter"));

    // the title bold, the size lit; the selected button a bar, the other faint in dim brackets
    assert!(cell_of(&mut a, "Delete container?", "Delete").modifier.contains(Modifier::BOLD));
    assert_eq!(color_of(&mut a, "it wrote", "old"), TEXT);
    let size = cell_of(&mut a, "it wrote", "8K");
    assert!(size.fg == Color::Green && size.modifier.contains(Modifier::BOLD));
    assert_eq!(cell_of(&mut a, "[ Delete ]", "[ Delete ]").bg, Color::DarkGray);
    assert_eq!(color_of(&mut a, "[ Delete ]", "[ No"), DIM);
    assert!(cell_of(&mut a, "[ Delete ]", "No").modifier.contains(Modifier::DIM));

    // no other key answers, or reaches the list under the window
    for key in ['y', 'n', 'н', 'h', 'l', 'j', 'd', ' ', 'r', 'G', '2', '?'] {
      assert_eq!(press(&mut a, &[KeyCode::Char(key)]), Action::None, "{key}");
    }

    assert_eq!(press(&mut a, &[KeyCode::Down, KeyCode::Up, KeyCode::Tab]), Action::None);
    assert!(a.window.is_some() && !a.help && a.picked().unwrap().0 == "old");

    // yes: Enter on the first button; its volume stays
    let old = a.picked().unwrap().1[0].id.clone();
    let (what, name, rows) = job(&mut a, &[KeyCode::Enter]);
    assert_eq!(
      (what, name.as_str(), rows),
      (What::Remove(vec![vec![old.clone()]], None, vec![]), "old", vec!["old".to_string()])
    );
    assert!(a.window.is_none());

    // the second deletes the volume too, the third nothing
    let volume = a.volumes.iter().find(|x| x.name.starts_with("fbffef")).unwrap().name.clone();
    press(&mut a, &[KeyCode::Char('d'), KeyCode::Right]);
    let (what, _, rows) = job(&mut a, &[KeyCode::Enter]);
    let with = What::Remove(vec![vec![old]], None, vec![volume.clone()]);
    assert_eq!((&what, rows), (&with, vec!["old".to_string(), volume]));
    press(&mut a, &[KeyCode::Char('d')]);
    screen(&mut a, 100);
    let at = a.hits.answers[1].as_position();
    assert!(matches!(click(&mut a, LEFT, at), Action::Job(x) if x.what == with));
    press(&mut a, &[KeyCode::Char('d'), KeyCode::Right, KeyCode::Right, KeyCode::Right]);
    assert_eq!(press(&mut a, &[KeyCode::Enter]), Action::None);
    assert!(a.window.is_none());

    // one that runs is stopped first, which the window says; with no volume, two buttons
    press(&mut a, &[KeyCode::Down, KeyCode::Char('d')]);
    assert_eq!(
      said(&a),
      "Delete container? sick will be stopped and deleted with the 4K it wrote."
    );
    row(&screen(&mut a, 100), "[ Delete ]   [ No ]");
  }

  #[test]
  fn a_click_presses_a_button_of_the_window() {
    let mut a = app();
    press(&mut a, &[KeyCode::Char('G'), KeyCode::Char('d')]);
    let rows = screen(&mut a, 100);
    let [yes, no] = [0, 1].map(|i| a.hits.answers[i].as_position());
    let at = |x: Position, n: usize| -> String {
      rows[usize::from(x.y)].chars().skip(usize::from(x.x)).take(n).collect()
    };
    assert_eq!((at(yes, 10).as_str(), at(no, 6).as_str()), ("[ Delete ]", "[ No ]"));

    // inside the window but on no button nothing, the wheel nothing
    let inside = a.hits.window.as_position();
    assert_eq!(click(&mut a, LEFT, Position::new(inside.x + 3, inside.y + 2)), Action::None);
    assert_eq!(click(&mut a, MouseEventKind::ScrollDown, yes), Action::None);
    assert!(a.window.is_some() && a.picked().unwrap().0 == "sick");

    // on No, or outside the window: no
    assert_eq!(click(&mut a, LEFT, no), Action::None);
    assert!(a.window.is_none());
    press(&mut a, &[KeyCode::Char('d')]);
    screen(&mut a, 100);
    assert_eq!(click(&mut a, LEFT, Position::new(1, 3)), Action::None);
    assert!(a.window.is_none() && a.picked().unwrap().0 == "sick");

    // on Delete: yes
    press(&mut a, &[KeyCode::Char('d')]);
    screen(&mut a, 100);
    assert!(matches!(click(&mut a, LEFT, Position::new(yes.x + 9, yes.y)), Action::Job(_)));
    assert!(a.window.is_none());
  }

  #[test]
  fn the_panel_follows_the_selection() {
    let mut a = app();
    press(&mut a, &[KeyCode::Down, KeyCode::Down]);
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

    // a volume by its name; one that failed, its exit code
    press(&mut a, &[KeyCode::Char('g'), KeyCode::Down]);
    row(&screen(&mut a, 100), " Mounts    shop_dbdata → /data");
    press(&mut a, &[KeyCode::Down, KeyCode::Down]);
    row(&screen(&mut a, 100), "State     exited with code 3");

    // narrow, one column; on a short screen the list keeps its rows and the panel waits
    let rows = screen(&mut a, 60);
    assert!(
      rows[14].starts_with("── failed ──") && rows[17].trim_end() == " Image     alpine",
      "{rows:#?}"
    );
    assert!(!screen_of(&mut a, 100, 14).concat().contains("Command"));
    assert!(screen_of(&mut a, 100, 15).concat().contains("Command"));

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
    for c in a.containers.iter_mut().filter(|x| x.project().is_some()) {
      c.labels.insert(WORKDIR.into(), dir.join("gone").to_string_lossy().into_owned());
    }

    assert_eq!(press(&mut a, &[KeyCode::Char('e')]), Action::None);
    let gone = tilde(&dir.join("gone"));
    assert_eq!(said(&a), format!("Cannot show {gone} is not on this Mac."));
    let rows = screen(&mut a, 100);
    row(&rows, "╭─ Cannot show ─");
    row(&rows, "[ OK ]");
    press(&mut a, &[KeyCode::Enter]);
    assert!(a.window.is_none());
    for c in a.containers.iter_mut().filter(|x| x.project().is_some()) {
      c.labels.insert(WORKDIR.into(), dir.to_string_lossy().into_owned());
    }

    assert_eq!(press(&mut a, &[KeyCode::Char('e')]), Action::Reveal(dir.clone()));
    assert_eq!(press(&mut a, &[KeyCode::Down, KeyCode::Char('у')]), Action::Reveal(dir.clone()));

    // of no project: its first folder from the Mac's shared ones, not the VM's own
    press(&mut a, &[KeyCode::Char('G')]);
    assert_eq!(press(&mut a, &[KeyCode::Char('e')]), Action::None);
    assert_eq!(said(&a), "Cannot show sick has no folder on the Mac.");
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

    // the first published TCP port in the browser
    press(&mut a, &[KeyCode::Char('g'), KeyCode::Down, KeyCode::Down]);
    assert_eq!(press(&mut a, &[KeyCode::Char('o')]), Action::Browse(8080));
    assert_eq!(press(&mut a, &[KeyCode::Up, KeyCode::Char('щ')]), Action::None);
    assert_eq!(said(&a), "Cannot open shop-db-1 publishes no TCP port.");
    press(&mut a, &[KeyCode::Esc]);

    // the name to the clipboard
    assert_eq!(press(&mut a, &[KeyCode::Char('c')]), Action::Copy("shop-db-1".into()));
    assert_eq!(
      press(&mut a, &[KeyCode::Up, KeyCode::Char('с')]),
      Action::Copy("shop-api-1".into())
    );
    assert_eq!(a.msg, faint("Copied"));

    // a shell in one that runs, which the hints offer only then
    let id = a.picked().unwrap().1[0].id.clone();
    assert!(screen(&mut a, 120)[23].contains("| x shell |"));
    assert_eq!(press(&mut a, &[KeyCode::Char('x')]), Action::Shell(id, None, "shop-api-1".into()));
    press(&mut a, &[KeyCode::Char('G'), KeyCode::Up]);
    assert!(!screen(&mut a, 120)[23].contains("shell"));
    assert_eq!(press(&mut a, &[KeyCode::Char('ч')]), Action::None);
    assert_eq!(said(&a), "No shell old is not running.");
    std::fs::remove_dir_all(&dir).unwrap();
  }
}
