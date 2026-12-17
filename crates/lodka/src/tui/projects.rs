// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! A Compose project's row on the Containers tab, above its containers while they go by
//! project, put together from their labels: how many of them run, their CPU and memory
//! together. What a key does to it, it does to all its containers, in the order Compose would.

use ratatui::style::Color;
use ratatui::text::Span;

use super::containers::{self, Fields};
use super::docker::{self, Container, SERVICE, WORKDIR};
use super::widgets::{DASH, DIM, fmt_time, text, tilde};
use super::{App, Tab, What, Window};

/// What starts the key of a project's row: no container's id has it.
pub const KEY: &str = "project:";

/// A project, by its name, and its containers.
pub struct Project<'a> {
  pub name: &'a str,
  pub all: Vec<&'a Container>,
}

impl Project<'_> {
  fn up(&self) -> usize {
    self.all.iter().filter(|x| x.up()).count()
  }

  /// What the info panel says of it: its folder and services, its state, networks and age.
  pub fn fields(&self) -> (Fields, Fields) {
    let each_once = |mut x: Vec<&str>| {
      x.sort_unstable();
      x.dedup();
      x.join(", ")
    };
    let services = self.all.iter().filter_map(|x| x.labels.get(SERVICE).map(String::as_str));
    let networks = self.all.iter().flat_map(|x| x.network_settings.networks.keys());

    let folder = self.all.iter().find_map(|x| x.labels.get(WORKDIR));
    let folder = folder.map_or(DASH.to_string(), |x| tilde(std::path::Path::new(x)));
    let created = self.all.iter().map(|x| x.created).min().unwrap_or_default();
    let said = state(self).into_iter().skip(1).map(|x| x.content.trim().to_string()).collect();
    let long = vec![("Folder", folder), ("Services", each_once(services.collect()))];
    let fields = vec![
      ("State", said),
      ("Networks", each_once(networks.map(String::as_str).collect())),
      ("Created", fmt_time(created, false)),
    ];
    (long, fields)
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
  /// The project of the selected row, when it is a project's.
  pub fn on_project(&self) -> Option<&str> {
    self.sel().strip_prefix(KEY).filter(|_| self.tab == Tab::Containers)
  }

  /// Enter on a project's row: its containers fold under it, or show again.
  pub fn fold(&mut self, name: String) {
    if !self.folded.remove(&name) {
      self.folded.insert(name);
    }
  }

  /// The memory and CPU its running containers take together, as last sampled; none for CPU
  /// until a container of it has two samples.
  pub fn load(&self, p: &Project) -> (Option<u64>, Option<f64>) {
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
  fn a_project_a_row_above_its_containers() {
    let mut a = app();
    let rows = screen(&mut a, 100);
    assert!(rows[0].starts_with("── 1 Containers  2 Images  3 Volumes  4 VM ──"), "{}", rows[0]);
    assert_eq!(words(&rows[2]), "▾ shop ● 3 up – –");
    assert!(rows[3].starts_with("            ● up now"), "{}", rows[3]);
    assert!(rows[23].ends_with("── ? | space stop | restart | delete ──"), "{}", rows[23]);
    let names = |a: &App| -> Vec<String> { a.container_rows().iter().map(|x| x.key()).collect() };
    assert_eq!(names(&a).len(), 12);

    // some up: yellow; none after a failure: red; none: dim
    let shop = |a: &App| match &a.container_rows()[0] {
      containers::Row::Project(p) => state(p),
      containers::Row::Container(..) => panic!(),
    };
    fn all(a: &mut App) -> Vec<&mut Container> {
      a.containers.iter_mut().filter(|x| x.project().is_some()).collect()
    }

    all(&mut a)[0].state = "exited".into();
    let said = |x: Vec<Span>| x.into_iter().map(|x| x.content.to_string()).collect::<String>();
    assert_eq!(said(shop(&a)), "● 2 of 3 up");
    assert_eq!(shop(&a)[0].style.fg, Some(Color::Yellow));
    for c in all(&mut a) {
      (c.state, c.code) = ("exited".into(), 1);
    }

    assert_eq!(said(shop(&a)), "○ stopped");
    assert_eq!(shop(&a)[0].style.fg, Some(Color::Red));
    assert!(screen(&mut a, 100)[23].ends_with("── ? | space start | restart | delete ──"));

    // Enter folds its containers under it, and shows them again
    press(&mut a, &[KeyCode::Enter]);
    assert_eq!(names(&a).len(), 9);
    assert_eq!(words(&screen(&mut a, 100)[2]), "▸ shop ○ stopped – –");
    press(&mut a, &[KeyCode::Enter]);
    assert_eq!(names(&a).len(), 12);

    // its details: its folder and services
    press(&mut a, &[KeyCode::Char('i')]);
    row(&screen(&mut a, 100), " Services  api, db, web");

    // by another column, no project has a row: each container says its own
    press(&mut a, &[KeyCode::Esc, KeyCode::Char('s')]);
    assert!(names(&a).iter().all(|x| !x.starts_with(KEY)));
    row(&screen(&mut a, 100), " shop ");
  }

  #[test]
  fn its_keys_act_on_all_its_containers() {
    let mut a = app();
    let all = ids(&a, &["shop-api-1", "shop-db-1", "shop-web-1"]);
    let mut rows = all.clone();
    rows.push(format!("{KEY}shop"));

    // space stops them, what depends on a service first, as Compose does
    press(&mut a, &[KeyCode::Char(' ')]);
    assert_eq!(said(&a), "Stop project? The containers of shop will be stopped.");
    let x = job(&mut a, &[KeyCode::Enter]);
    let waves = vec![ids(&a, &["shop-web-1"]), ids(&a, &["shop-api-1", "shop-db-1"])];
    assert_eq!((x.what, x.name.as_str(), x.rows), (What::Stop(waves.clone()), "shop", rows));

    // `r` restarts them in the order they start in
    press(&mut a, &[KeyCode::Char('r')]);
    assert_eq!(said(&a), "Restart project? The containers of shop will be restarted.");
    let order = ids(&a, &["shop-api-1", "shop-db-1", "shop-web-1"]);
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
    assert!(x.rows.ends_with(&[format!("{KEY}shop"), "shop_dbdata".into()]));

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
