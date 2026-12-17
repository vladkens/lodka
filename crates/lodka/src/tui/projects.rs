// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! The Projects tab: a Compose project a row, put together from its containers' labels, with
//! how many of them run, their CPU and memory together, its services and its folder. What a
//! key does to a project it does to all its containers, in the order Compose would.

use std::path::Path;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, Row};

use super::docker::{self, Container, SERVICE, WORKDIR};
use super::widgets::{DASH, DIM, GAP, dim, faint, fmt_size, shorten, shorten_end, text, tilde};
use super::{App, Sort, Tab, What, Window, containers, fmt_load, load_color};

/// Cells of STATE (`● 10 of 12 up`), and of CPU% and MEM each.
const STATE: u16 = 13;
const LOAD: u16 = 6;
/// The most cells PROJECT and SERVICES take: a longer value ends in `…`.
const NAME: u16 = 24;
const SERVICES: u16 = 40;
/// The cells FOLDER needs to show; last, it takes what is left.
const FOLDER: u16 = 12;
/// The fewest cells SERVICES gets.
const MIN: u16 = 8;

/// A project, by its name, and its containers.
pub struct Project<'a> {
  pub name: &'a str,
  pub all: Vec<&'a Container>,
}

impl Project<'_> {
  fn up(&self) -> usize {
    self.all.iter().filter(|x| x.up()).count()
  }

  /// Its services by name, each once.
  fn services(&self) -> Vec<&str> {
    let mut out: Vec<&str> =
      self.all.iter().filter_map(|x| x.labels.get(SERVICE).map(String::as_str)).collect();
    out.sort_unstable();
    out.dedup();
    out
  }

  /// The folder Compose ran in, as the first of its containers says.
  fn folder(&self) -> Option<&str> {
    self.all.iter().find_map(|x| x.labels.get(WORKDIR).map(String::as_str))
  }
}

/// A project's state as its row shows it: how many of its containers run, the mark green when
/// all do and none is unhealthy, yellow when some do, red when none does after a failure.
pub fn state(p: &Project) -> Vec<Span<'static>> {
  let (n, up) = (p.all.len(), p.up());
  let sick =
    p.all.iter().any(|x| x.unhealthy() || matches!(x.state.as_str(), "restarting" | "paused"));
  let failed = p.all.iter().any(|x| matches!(x.state.as_str(), "exited" | "dead") && x.code != 0);
  let (mark, color) = match up {
    0 if failed => ("○", Color::Red),
    0 => ("○", DIM),
    _ if up == n && !sick => ("●", Color::Green),
    _ => ("●", Color::Yellow),
  };

  let said = match up {
    0 => "stopped".to_string(),
    _ if up == n => format!("{n} up"),
    _ => format!("{up} of {n} up"),
  };

  vec![Span::styled(mark, color), text(format!(" {said}"))]
}

impl App {
  /// The projects in the tab's order: by name; by CPU or memory, the most first, what is
  /// stopped last. Ties go by name.
  pub fn projects(&self) -> Vec<Project<'_>> {
    let mut out: Vec<Project> = vec![];
    for c in &self.containers {
      let Some(name) = c.project() else { continue };
      match out.iter_mut().find(|x| x.name == name) {
        Some(x) => x.all.push(c),
        None => out.push(Project { name, all: vec![c] }),
      }
    }

    let (by, rev) = self.orders[Tab::Projects as usize];
    let (cpu, mem) = (|p: &Project| self.load(p).1.unwrap_or(-1.0), |p: &Project| self.load(p).0);
    out.sort_by(|a, b| {
      let first = match by {
        Sort::Cpu => cpu(b).total_cmp(&cpu(a)),
        Sort::Mem => mem(b).cmp(&mem(a)),
        _ => std::cmp::Ordering::Equal,
      };

      first.then_with(|| a.name.cmp(b.name))
    });

    if rev {
      out.reverse();
    }

    out
  }

  /// The memory and CPU its running containers take together, as last sampled; none for CPU
  /// until a container of it has two samples.
  fn load(&self, p: &Project) -> (Option<u64>, Option<f64>) {
    let stats: Vec<_> =
      p.all.iter().filter(|c| c.up()).filter_map(|c| self.stats.get(&c.id)).collect();
    if stats.is_empty() {
      return (None, None);
    }

    let cpu = stats.iter().filter_map(|x| x.1).reduce(|a, b| a + b);
    (Some(stats.iter().map(|x| x.0.mem).sum()), cpu)
  }

  /// The window before the selected project's containers and network go, and its volumes if
  /// asked.
  pub fn ask_project(&self) -> Option<Window> {
    let (name, all) = self.picked()?;
    let ids: Vec<String> = all.iter().map(|x| x.id.clone()).collect();
    let size = containers::written(self.df.as_ref(), &ids);
    let n = all.len();
    let them = if n == 1 { "its container".to_string() } else { format!("its {n} containers") };
    let stopped = if all.iter().any(|x| x.up()) { "stopped and " } else { "" };
    let text = format!(
      "{name}: {them} will be {stopped}deleted with the {{size}} they wrote, and its network."
    );

    let waves = docker::waves(&all).into_iter().rev().collect();
    let job = self.job(What::Remove(waves, Some(name.clone()), vec![]), &name)?;
    let x = Window::ask("Delete project?", text, size, "delete", job);
    Some(self.with_volumes(x, &all, Some(&name)))
  }

  pub fn draw_projects(&mut self, f: &mut Frame, inner: Rect) {
    let all = self.projects();
    let widest = |of: &dyn Fn(&Project) -> usize| all.iter().map(of).max().unwrap_or(0) as u16;
    let w_name = widest(&|x| x.name.chars().count()).clamp(9, NAME);
    let w_services = widest(&|x| x.services().join(", ").chars().count()).clamp(MIN, SERVICES);

    // narrow, the folder gives way first, then memory and CPU; the services, cut to the rest,
    // and the name always show
    let base = w_name + GAP + STATE + GAP;
    let has_load = base + 2 * (LOAD + GAP) + MIN <= inner.width;
    let load = if has_load { 2 * (LOAD + GAP) } else { 0 };
    let has_folder = base + load + w_services + GAP + FOLDER <= inner.width;
    let shown = [true, true, has_load, has_load, true, has_folder];
    let only = |cells: [Cell<'static>; 6]| -> Vec<Cell<'static>> {
      cells.into_iter().zip(shown).filter(|x| x.1).map(|x| x.0).collect()
    };

    let widths = [w_name, STATE, LOAD, LOAD, w_services, FOLDER];
    let mut widths: Vec<u16> = widths.into_iter().zip(shown).filter(|x| x.1).map(|x| x.0).collect();
    widths.pop();
    // the cells of the last column shown
    let room = usize::from(inner.width.saturating_sub(widths.iter().map(|w| w + GAP).sum()));
    let w_services = if has_folder { usize::from(w_services) } else { room };

    let (sort, rev) = self.orders[Tab::Projects as usize];
    let head = |of: Option<Sort>, name: &str| sort.head(rev, of, name);
    let header = only([
      Cell::from(head(Some(Sort::Name), "PROJECT")),
      Cell::from(head(None, "STATE")),
      Cell::from(Line::from(head(Some(Sort::Cpu), "CPU%")).right_aligned()),
      Cell::from(Line::from(head(Some(Sort::Mem), "MEM")).right_aligned()),
      Cell::from(head(None, "SERVICES")),
      Cell::from(head(None, "FOLDER")),
    ]);

    let rows: Vec<Row> = all
      .iter()
      .map(|p| {
        let doing = self.busy.get(p.name).map(|x| vec![faint(*x)]);
        let (mem, cpu) = self.load(p);
        let cpu = match cpu {
          Some(x) => Span::styled(fmt_load(x), load_color(x, self.info.conf.cpus)),
          None => dim(DASH),
        };

        let folder = match p.folder() {
          Some(x) => text(shorten(&tilde(Path::new(x)), room)),
          None => dim(DASH),
        };

        Row::new(only([
          Cell::from(text(shorten_end(p.name, usize::from(w_name)))),
          Cell::from(Line::from(doing.unwrap_or_else(|| state(p)))),
          Cell::from(Line::from(cpu).right_aligned()),
          Cell::from(Line::from(mem.map_or(dim(DASH), |x| text(fmt_size(x)))).right_aligned()),
          Cell::from(text(shorten_end(&p.services().join(", "), w_services))),
          Cell::from(folder),
        ]))
      })
      .collect();

    drop(all);
    let cols = self.draw_rows(f, inner, &widths, header, rows);
    let sorts = [Some(Sort::Name), None, Some(Sort::Cpu), Some(Sort::Mem), None, None];
    let sorts = sorts.into_iter().zip(shown).filter(|x| x.1).map(|x| x.0);
    self.hits.heads = sorts.zip(cols).filter_map(|(x, r)| Some((x?, r))).collect();
  }
}

#[cfg(test)]
mod tests {
  use ratatui::crossterm::event::KeyCode;

  use super::super::tests::{app, press, row, said, screen};
  use super::super::{Action, Job};
  use super::*;

  fn job(a: &mut App, keys: &[KeyCode]) -> Job {
    match press(a, keys) {
      Action::Job(x) => x,
      x => panic!("{x:?}"),
    }
  }

  fn ids(a: &App, names: &[&str]) -> Vec<String> {
    let id = |name: &&str| a.containers.iter().find(|x| x.name() == *name).unwrap().id.clone();
    names.iter().map(id).collect()
  }

  fn words(row: &str) -> String {
    row.split_whitespace().collect::<Vec<_>>().join(" ")
  }

  #[test]
  fn a_project_a_row_from_its_containers() {
    let mut a = app();
    press(&mut a, &[KeyCode::Char('1')]);
    let rows = screen(&mut a, 100);
    assert!(rows[0].starts_with("── 1 Projects  2 Containers  3 Images"), "{}", rows[0]);
    assert_eq!(words(&rows[1]), "PROJECT ↑ STATE CPU% MEM SERVICES FOLDER");
    assert_eq!(words(&rows[2]), "shop ● 3 up – – api, db, web /private/tmp/lodka-tui/demo/shop");
    assert_eq!(rows[3].trim(), "");
    assert!(rows[23].ends_with("── ? | space stop | restart | delete ──"), "{}", rows[23]);

    // some up: yellow; none after a failure: red; none: dim
    let colors = |a: &App| state(&a.projects()[0]).into_iter().map(|x| x.content.to_string());
    fn shop(a: &mut App) -> Vec<&mut Container> {
      a.containers.iter_mut().filter(|x| x.project().is_some()).collect()
    }

    shop(&mut a)[0].state = "exited".into();
    assert_eq!(colors(&a).collect::<String>(), "● 2 of 3 up");
    assert_eq!(state(&a.projects()[0])[0].style.fg, Some(Color::Yellow));
    for c in shop(&mut a) {
      (c.state, c.code) = ("exited".into(), 1);
    }

    assert_eq!(colors(&a).collect::<String>(), "○ stopped");
    assert_eq!(state(&a.projects()[0])[0].style.fg, Some(Color::Red));
    assert!(screen(&mut a, 100)[23].ends_with("── ? | space start | restart | delete ──"));

    // none of a project: the tab says so
    a.containers.retain(|x| x.project().is_none());
    row(&screen(&mut a, 100), "no Compose projects");
  }

  #[test]
  fn its_keys_act_on_all_its_containers() {
    let mut a = app();
    press(&mut a, &[KeyCode::Char('1')]);
    let all = ids(&a, &["shop-web-1", "shop-db-1", "shop-api-1"]);
    let mut rows = all.clone();
    rows.push("shop".into());

    // space stops them, what depends on a service first, as Compose does
    press(&mut a, &[KeyCode::Char(' ')]);
    assert_eq!(said(&a), "Stop project? The containers of shop will be stopped.");
    let x = job(&mut a, &[KeyCode::Enter]);
    let waves = vec![ids(&a, &["shop-web-1"]), ids(&a, &["shop-db-1", "shop-api-1"])];
    assert_eq!((x.what, x.name.as_str(), x.rows), (What::Stop(waves.clone()), "shop", rows));

    // `r` restarts them in the order they start in
    press(&mut a, &[KeyCode::Char('r')]);
    assert_eq!(said(&a), "Restart project? The containers of shop will be restarted.");
    let order = ids(&a, &["shop-db-1", "shop-api-1", "shop-web-1"]);
    assert_eq!(job(&mut a, &[KeyCode::Enter]).what, What::Restart(order.clone()));

    // `d` deletes them and the project's network; its volumes too on the second button
    press(&mut a, &[KeyCode::Char('d')]);
    let asked = said(&a);
    assert!(
      asked.starts_with(
        "Delete project? shop: its 3 containers will be stopped and deleted with the "
      ),
      "{asked}"
    );
    let volumes = " they wrote, and its network. With volumes, shop_dbdata goes too, freeing ";
    assert!(asked.contains(volumes), "{asked}");
    let x = job(&mut a, &[KeyCode::Enter]);
    assert_eq!(x.what, What::Remove(waves.clone(), Some("shop".into()), vec![]));
    let x = job(&mut a, &[KeyCode::Char('d'), KeyCode::Right, KeyCode::Enter]);
    let dbdata = vec!["shop_dbdata".to_string()];
    assert_eq!(x.what, What::Remove(waves, Some("shop".into()), dbdata));
    assert!(x.rows.ends_with(&["shop".into(), "shop_dbdata".into()]));

    // stopped, space starts them without asking; `c` copies the name
    for c in a.containers.iter_mut() {
      c.state = "exited".into();
    }

    assert_eq!(job(&mut a, &[KeyCode::Char(' ')]).what, What::Start(order));
    assert_eq!(press(&mut a, &[KeyCode::Char('c')]), Action::Copy("shop".into()));

    // its folder is not on this Mac: said, not opened
    assert_eq!(press(&mut a, &[KeyCode::Char('e')]), Action::None);
    assert_eq!(said(&a), "Cannot show /private/tmp/lodka-tui/demo/shop is not on this Mac.");
  }
}
