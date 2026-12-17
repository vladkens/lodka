// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! The Projects tab: a Compose project a row, put together from its containers' labels, with
//! how many of them run, what they take, its volumes' size and its folder; what a key does to a
//! project it does to all its containers, in the order Compose would. Enter opens its page: its
//! containers as the Containers tab shows them, then its volumes and its networks.

use std::path::Path;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, Paragraph, Row};

use super::docker::{self, Container, PROJECT, WORKDIR};
use super::volumes::VolumeRow;
use super::widgets::{
  DASH, DIM, GAP, dim, faint, fmt_size, heading, plural, shorten, shorten_end, text, tilde,
};
use super::{App, Sort, Tab, What, Window, containers, fmt_load, load_color};

/// Cells of STATE (`● 10 of 12 up`), of CPU% and MEM each, and of VOLUMES.
const STATE: u16 = 13;
const LOAD: u16 = 6;
const SIZE: u16 = 7;
/// The most cells NAME takes: a longer one ends in `…`.
const NAME: u16 = 24;
/// The cells FOLDER needs to show; last, it takes what is left.
const FOLDER: u16 = 12;

/// A project, by its name, and its containers.
pub struct Project<'a> {
  pub name: &'a str,
  pub all: Vec<&'a Container>,
}

impl Project<'_> {
  fn up(&self) -> usize {
    self.all.iter().filter(|x| x.up()).count()
  }

  /// The folder Compose ran in, as the first of its containers says.
  fn folder(&self) -> Option<&str> {
    self.all.iter().find_map(|x| x.labels.get(WORKDIR).map(String::as_str))
  }
}

/// A project's mark, its color and its state in a word: green when all its containers run and
/// none is unhealthy, yellow when some run, red when none does after a failure.
pub fn kind(p: &Project) -> (&'static str, Color, &'static str) {
  let (n, up) = (p.all.len(), p.up());
  let sick =
    p.all.iter().any(|x| x.unhealthy() || matches!(x.state.as_str(), "restarting" | "paused"));
  let failed = p.all.iter().any(|x| matches!(x.state.as_str(), "exited" | "dead") && x.code != 0);
  match up {
    0 if failed => ("○", Color::Red, "failed"),
    0 => ("○", DIM, "stopped"),
    _ if up == n && !sick => ("●", Color::Green, "up"),
    _ if up == n => ("●", Color::Yellow, "up"),
    _ => ("●", Color::Yellow, "partly up"),
  }
}

/// A project's state as its row shows it: how many of its containers run.
pub fn state(p: &Project) -> Vec<Span<'static>> {
  let (mark, color, _) = kind(p);
  let (n, up) = (p.all.len(), p.up());
  let said = match up {
    0 => "stopped".to_string(),
    _ if up == n => format!("{n} up"),
    _ => format!("{up} of {n} up"),
  };

  vec![Span::styled(mark, color), text(format!(" {said}"))]
}

/// A header over what is not a table's column: a section of a project's page.
fn head(x: &str) -> Span<'static> {
  Span::styled(x.to_string(), Style::new().fg(DIM).add_modifier(Modifier::BOLD))
}

impl App {
  /// The projects `/` finds by name or folder, in the tab's order: by name; by CPU or memory,
  /// the most first. Ties go by name.
  pub fn projects(&self) -> Vec<Project<'_>> {
    let mut out: Vec<Project> = vec![];
    for c in &self.containers {
      let Some(name) = c.project() else { continue };
      match out.iter_mut().find(|x| x.name == name) {
        Some(x) => x.all.push(c),
        None => out.push(Project { name, all: vec![c] }),
      }
    }

    out.retain(|p| self.finds(Tab::Projects, &[p.name, p.folder().unwrap_or("")]));
    let (by, rev) = self.orders[Tab::Projects as usize];
    let cpu = |p: &Project| self.project_load(p).1.unwrap_or(-1.0);
    let mem = |p: &Project| self.project_load(p).0;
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
  fn project_load(&self, p: &Project) -> (Option<u64>, Option<f64>) {
    let stats: Vec<_> =
      p.all.iter().filter(|c| c.up()).filter_map(|c| self.stats.get(&c.id)).collect();
    if stats.is_empty() {
      return (None, None);
    }

    let cpu = stats.iter().filter_map(|x| x.1).reduce(|a, b| a + b);
    (Some(stats.iter().map(|x| x.0.mem).sum()), cpu)
  }

  /// The selected project's name and its containers.
  pub fn picked_project(&self) -> Option<(String, Vec<&Container>)> {
    let p = self.projects().into_iter().find(|x| x.name == self.sel())?;
    Some((p.name.to_string(), p.all))
  }

  /// The volumes of project `name`: those its containers mount, and those Compose made for it.
  pub fn project_volumes(&self, name: &str, all: &[&Container]) -> Vec<VolumeRow> {
    let made = |v: &str| {
      let of = |x: &&docker::Volume| x.labels.get(PROJECT).map(String::as_str) == Some(name);
      self.volumes.iter().filter(of).any(|x| x.name == v)
    };
    let theirs = |user: &String| all.iter().any(|c| c.name() == user);

    let mut out = self.all_volume_rows();
    out.retain(|x| made(&x.name) || x.used.iter().any(theirs));
    out.sort_by_cached_key(|x| x.label().to_lowercase());
    out
  }

  /// The size its volumes take together: none without volumes, or until dockerd measured them.
  fn volumes_of(&self, p: &Project) -> Option<u64> {
    let all = self.project_volumes(p.name, &p.all);
    all.iter().map(|x| x.size).sum::<Option<u64>>().filter(|_| !all.is_empty())
  }

  /// Delete on a project: the window before its containers and network go, and its volumes if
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

  /// Enter on a project: its page, over the Containers tab, which is put back as it was when
  /// the page closes.
  pub fn open_project(&mut self) {
    let Some((name, _)) = self.picked_project() else { return };
    let back = std::mem::take(&mut self.lists[Tab::Containers as usize]);
    (self.project, self.tab, self.panel) = (Some((name, back)), Tab::Containers, false);
  }

  /// Back from a project's page to the Projects tab.
  pub fn close_project(&mut self) {
    if let Some((_, back)) = self.project.take() {
      (self.lists[Tab::Containers as usize], self.tab, self.panel) = (back, Tab::Projects, false);
    }
  }

  /// The containers of the project whose page is open.
  fn on_page(&self) -> Vec<&Container> {
    let name = self.project.as_ref().map(|x| x.0.as_str());
    self.containers.iter().filter(|c| c.project().is_some() && c.project() == name).collect()
  }

  /// The top line of a project's page: its name and state left, its folder right.
  pub fn project_title(&self) -> (Vec<Span<'static>>, String) {
    let Some((name, _)) = &self.project else { return (vec![], String::new()) };
    let p = Project { name, all: self.on_page() };
    let mut l = vec![heading(name.clone()), dim(" · ")];
    l.extend(state(&p));
    (l, p.folder().map(|x| tilde(Path::new(x))).unwrap_or_default())
  }

  /// The keys used most on the selected project; the rest are in the help.
  pub fn project_hints(&self) -> Vec<(&'static str, &'static str)> {
    let Some((_, all)) = self.picked() else { return vec![] };
    let up = all.iter().any(|c| c.up());
    vec![("enter", "open"), ("space", if up { "stop" } else { "start" }), ("d", "delete")]
  }

  /// `5 projects   ● 4 up   ○ 1 stopped`.
  pub fn project_sums(&self) -> Vec<Vec<Span<'static>>> {
    let all = self.projects();
    if all.is_empty() {
      return vec![];
    }

    let rank = |x: &str| ["up", "partly up", "failed", "stopped"].iter().position(|y| *y == x);
    let mut states: Vec<(&'static str, Color, &'static str, usize)> = vec![];
    for p in &all {
      let (mark, color, word) = kind(p);
      match states.iter_mut().find(|x| x.2 == word) {
        Some(x) => x.3 += 1,
        None => states.push((mark, color, word, 1)),
      }
    }

    states.sort_by_key(|x| rank(x.2));
    let n = all.len();
    let mut parts = vec![vec![faint(format!("{n} {}", plural(n, "project")))]];
    for (mark, color, word, n) in states {
      parts.push(vec![Span::styled(mark, color), faint(format!(" {n} {word}"))]);
    }

    parts
  }

  pub fn draw_projects(&mut self, f: &mut Frame, inner: Rect) {
    let all = self.projects();
    let widest = |of: &dyn Fn(&Project) -> usize| all.iter().map(of).max().unwrap_or(0) as u16;
    let w_name = widest(&|x| x.name.chars().count()).clamp(6, NAME);

    // narrow, the folder gives way first, then the volumes, memory and CPU; the name and the
    // state always show
    let mut need = w_name + GAP + STATE;
    let mut fits = |w: u16, there: bool| {
      let fits = there && need + w + GAP <= inner.width;
      need += if fits { w + GAP } else { 0 };
      fits
    };

    let has_load = fits(2 * LOAD + GAP, true);
    let has_size = fits(SIZE, has_load);
    let has_folder = fits(FOLDER, has_size);
    let shown = [true, true, has_load, has_load, has_size, has_folder];
    let only = |cells: [Cell<'static>; 6]| -> Vec<Cell<'static>> {
      cells.into_iter().zip(shown).filter(|x| x.1).map(|x| x.0).collect()
    };

    let widths = [w_name, STATE, LOAD, LOAD, SIZE, FOLDER];
    let mut widths: Vec<u16> = widths.into_iter().zip(shown).filter(|x| x.1).map(|x| x.0).collect();
    widths.pop();
    // the cells of the folder, which is last when it shows
    let room = usize::from(inner.width.saturating_sub(widths.iter().map(|w| w + GAP).sum()));

    let (sort, rev) = self.orders[Tab::Projects as usize];
    let head = |of: Option<Sort>, name: &str| sort.head(rev, of, name);
    let header = only([
      Cell::from(head(Some(Sort::Name), "NAME")),
      Cell::from(head(None, "STATE")),
      Cell::from(Line::from(head(Some(Sort::Cpu), "CPU%")).right_aligned()),
      Cell::from(Line::from(head(Some(Sort::Mem), "MEM")).right_aligned()),
      Cell::from(Line::from(head(None, "VOLUMES")).right_aligned()),
      Cell::from(head(None, "FOLDER")),
    ]);

    let rows: Vec<Row> = all
      .iter()
      .map(|p| {
        let doing = self.busy.get(p.name).map(|x| vec![faint(*x)]);
        let (mem, cpu) = self.project_load(p);
        let cpu = match cpu {
          Some(x) => Span::styled(fmt_load(x), load_color(x, self.info.conf.cpus)),
          None => dim(DASH),
        };

        let size = self.volumes_of(p).map_or(dim(DASH), |x| text(fmt_size(x)));
        let folder = match p.folder() {
          Some(x) => text(shorten(&tilde(Path::new(x)), room)),
          None => dim(DASH),
        };

        Row::new(only([
          Cell::from(text(shorten_end(p.name, usize::from(w_name)))),
          Cell::from(Line::from(doing.unwrap_or_else(|| state(p)))),
          Cell::from(Line::from(cpu).right_aligned()),
          Cell::from(Line::from(mem.map_or(dim(DASH), |x| text(fmt_size(x)))).right_aligned()),
          Cell::from(Line::from(size).right_aligned()),
          Cell::from(folder),
        ]))
      })
      .collect();

    let cols = self.draw_rows(f, inner, &widths, header, rows);
    let sorts = [Some(Sort::Name), None, Some(Sort::Cpu), Some(Sort::Mem), None, None];
    let sorts = sorts.into_iter().zip(shown).filter(|x| x.1).map(|x| x.0);
    self.hits.heads = sorts.zip(cols).filter_map(|(x, r)| Some((x?, r))).collect();
  }

  /// A project's page in `inner`: its containers, as the Containers tab shows them, then its
  /// volumes and its networks, which give way on a short screen.
  pub fn draw_project(&mut self, f: &mut Frame, inner: Rect) {
    let Some(name) = self.project.as_ref().map(|x| x.0.clone()) else { return };
    let theirs = self.on_page();
    let at = |id: &String| theirs.iter().find(|c| c.id == *id).copied();
    let all: Vec<&Container> = docker::ordered(&theirs).iter().filter_map(at).collect();
    let w = usize::from(inner.width);
    let mut below: Vec<Line> = vec![];

    // a name, a size and where it is mounted: the columns line up with those of the containers
    let volumes = self.project_volumes(&name, &all);
    let wide = |x: &[usize]| x.iter().copied().max().unwrap_or(0).clamp(10, 32);
    if !volumes.is_empty() {
      let at = wide(&volumes.iter().map(|x| x.label().chars().count()).collect::<Vec<_>>());
      let gap = " ".repeat(usize::from(GAP));
      below.push(Line::default());
      below.push(Line::from(vec![
        head(&format!("{:<at$}{gap}", "VOLUMES")),
        head(&format!("{:>6}{gap}", "SIZE")),
        head("MOUNTED AT"),
      ]));
      for x in &volumes {
        let size = x.size.map_or(DASH.to_string(), fmt_size);
        let mounted = match x.used.first() {
          Some(user) => format!("{user} → {}", x.at),
          None => DASH.to_string(),
        };

        let room = w.saturating_sub(at + 8 + 2 * usize::from(GAP));
        below.push(Line::from(vec![
          text(format!("{:<at$}{gap}", shorten_end(x.label(), at))),
          text(format!("{size:>6}{gap}")),
          text(shorten_end(&mounted, room)),
        ]));
      }
    }

    // each network with the containers in it
    let mut networks: Vec<&str> =
      all.iter().flat_map(|c| c.network_settings.networks.keys().map(String::as_str)).collect();
    networks.sort_unstable();
    networks.dedup();

    if !networks.is_empty() {
      let at = wide(&networks.iter().map(|x| x.chars().count()).collect::<Vec<_>>());
      let gap = " ".repeat(usize::from(GAP));
      below.push(Line::default());
      below.push(Line::from(vec![head(&format!("{:<at$}{gap}", "NETWORKS")), head("CONTAINERS")]));
      for x in networks {
        let inside = all.iter().filter(|c| c.network_settings.networks.contains_key(x));
        let inside: Vec<&str> = inside.map(|c| c.name()).collect();
        let room = w.saturating_sub(at + usize::from(GAP));
        below.push(Line::from(vec![
          text(format!("{:<at$}{gap}", shorten_end(x, at))),
          faint(shorten_end(&inside.join(", "), room)),
        ]));
      }
    }

    // the containers keep their header and a row at least
    let rows = self.container_rows().len() as u16;
    let room = inner.height.saturating_sub(below.len() as u16);
    let (table, below) = match room >= 2 {
      true => ((rows + 1).min(room), below),
      false => (inner.height, vec![]),
    };

    self.draw_containers(f, Rect { height: table, ..inner });
    let rest = Rect { y: inner.y + table, height: inner.height - table, ..inner };
    f.render_widget(Paragraph::new(below), rest);
  }
}

#[cfg(test)]
mod tests {
  use ratatui::crossterm::event::KeyCode;

  use super::super::tests::{app, press, row, said, screen};
  use super::super::{Action, Job, Msg};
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

  #[test]
  fn lists_the_projects() {
    let mut a = app();
    press(&mut a, &[KeyCode::Char('2')]);
    let rows = screen(&mut a, 100);
    assert!(rows[0].starts_with("── 1 Containers  2 Projects  3 Images  4 Volumes  5 VM ──"));
    assert!(rows[1].starts_with(" / search ") && rows[1].ends_with("1 project   ● 1 up   "));
    assert!(rows[2].starts_with(" NAME ↑  STATE            CPU%     MEM  VOLUMES  FOLDER"));
    let folder = "/private/tmp/lodka-tui/demo/shop";
    let want = format!(" shop    ● 3 up              –       –      89B  {folder}");
    assert!(rows[3].starts_with(&want), "{}", rows[3]);
    assert!(rows[23].ends_with("── ? | enter open | space stop | delete ──"), "{}", rows[23]);

    // what its containers take together
    let web = a.containers.iter().find(|x| x.name() == "shop-web-1").unwrap().id.clone();
    let at = |cpu, system| super::super::docker::Sample { cpu, system, cpus: 2, mem: 12 << 20 };
    let now = std::time::Instant::now();
    a.take(Msg::Stats(vec![(web.clone(), at(1_000, 4_000))]), now);
    a.take(Msg::Stats(vec![(web, at(2_000, 8_000))]), now);
    let rows = screen(&mut a, 100);
    assert!(rows[3].starts_with(" shop    ● 3 up             50     12M      89B"), "{}", rows[3]);

    // stopped, one after a failure: red
    for c in a.containers.iter_mut().filter(|x| x.project().is_some()) {
      (c.state, c.code) = ("exited".into(), 1);
    }

    let rows = screen(&mut a, 100);
    assert!(rows[3].starts_with(" shop    ○ stopped"), "{}", rows[3]);
    assert!(rows[1].ends_with("1 project   ○ 1 failed   "), "{}", rows[1]);
  }

  #[test]
  fn keys_act_on_all_of_it() {
    let mut a = app();
    let mut all: Vec<String> =
      a.containers.iter().filter(|x| x.project().is_some()).map(|x| x.id.clone()).collect();
    all.push("shop".into());

    // space asks, then stops them, what depends on a service first, as Compose does
    press(&mut a, &[KeyCode::Char('2'), KeyCode::Char(' ')]);
    assert_eq!(said(&a), "Stop project? The containers of shop will be stopped.");
    let x = job(&mut a, &[KeyCode::Enter]);
    let waves = vec![ids(&a, &["shop-web-1"]), ids(&a, &["shop-db-1", "shop-api-1"])];
    assert_eq!((x.what, x.name.as_str(), &x.rows), (What::Stop(waves.clone()), "shop", &all));

    // r restarts them in the order they start in
    let order = ids(&a, &["shop-db-1", "shop-api-1", "shop-web-1"]);
    press(&mut a, &[KeyCode::Char('r')]);
    assert_eq!(said(&a), "Restart project? The containers of shop will be restarted.");
    assert_eq!(job(&mut a, &[KeyCode::Enter]).what, What::Restart(order.clone()));

    // d deletes them and the project's network, its volumes too on the second button
    press(&mut a, &[KeyCode::Char('d')]);
    let asked = said(&a);
    let them = "Delete project? shop: its 3 containers will be stopped and deleted with the ";
    assert!(asked.starts_with(them), "{asked}");
    let volumes = " they wrote, and its network. With volumes, shop_dbdata goes too, freeing ";
    assert!(asked.contains(volumes), "{asked}");
    let x = job(&mut a, &[KeyCode::Enter]);
    assert_eq!(x.what, What::Remove(waves.clone(), Some("shop".into()), vec![]));

    press(&mut a, &[KeyCode::Char('d')]);
    let x = job(&mut a, &[KeyCode::Right, KeyCode::Enter]);
    let dbdata = vec!["shop_dbdata".to_string()];
    assert_eq!(x.what, What::Remove(waves, Some("shop".into()), dbdata));
    all.push("shop_dbdata".into());
    assert_eq!(x.rows, all);

    // stopped, space starts them at once
    for c in a.containers.iter_mut() {
      c.state = "exited".into();
    }

    assert_eq!(job(&mut a, &[KeyCode::Char(' ')]).what, What::Start(order));
  }

  #[test]
  fn enter_opens_its_page() {
    let mut a = app();
    press(&mut a, &[KeyCode::Down, KeyCode::Char('2'), KeyCode::Enter]);
    let rows = screen(&mut a, 100);
    assert!(rows[0].starts_with("── shop · ● 3 up ──"), "{}", rows[0]);
    assert!(rows[0].ends_with("── /private/tmp/lodka-tui/demo/shop ──"), "{}", rows[0]);

    // its containers in the order they start, then its volumes and its network
    let want = [
      " CONTAINERS  STATE            CPU%     MEM  IMAGE",
      " shop-db-1   ● up",
      " shop-api-1  ● up",
      " shop-web-1  ● up",
      "",
      " VOLUMES        SIZE  MOUNTED AT",
      " shop_dbdata     89B  shop-db-1 → /data",
      "",
      " NETWORKS      CONTAINERS",
      " shop_default  shop-db-1, shop-api-1, shop-web-1",
    ];
    for (i, x) in want.iter().enumerate() {
      assert!(rows[1 + i].starts_with(x), "{i}: {}", rows[1 + i]);
    }

    assert!(rows[23].ends_with("| esc close ──"), "{}", rows[23]);

    // the keys of a container on its rows: Enter its logs, d deletes it alone
    press(&mut a, &[KeyCode::Down, KeyCode::Char('d')]);
    assert!(said(&a).starts_with("Delete container? shop-api-1 "), "{}", said(&a));
    press(&mut a, &[KeyCode::Esc]);

    // Esc back to the projects; the Containers tab as it was
    press(&mut a, &[KeyCode::Esc]);
    assert_eq!(a.tab, Tab::Projects);
    assert!(a.project.is_none());
    press(&mut a, &[KeyCode::Char('1')]);
    assert_eq!(a.sel(), a.container_rows()[1].key());

    // a tab's key leaves it too; and it closes once the project is gone
    press(&mut a, &[KeyCode::Char('2'), KeyCode::Enter, KeyCode::Char('4')]);
    assert_eq!((a.tab, a.project.is_none()), (Tab::Volumes, true));
    press(&mut a, &[KeyCode::Char('2'), KeyCode::Enter]);
    let rest = a.containers.iter().filter(|x| x.project().is_none()).cloned().collect();
    a.take(Msg::Lists(Ok((rest, a.images.clone(), a.volumes.clone()))), std::time::Instant::now());
    assert_eq!((a.tab, a.project.is_none()), (Tab::Projects, true));
    row(&screen(&mut a, 100), "no Compose projects");
  }
}
