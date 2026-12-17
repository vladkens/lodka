// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! A Compose project, put together from its containers' labels: after `p` the Containers tab
//! shows only its containers, and `a` asks what to do to all of them, in the order Compose
//! would.

use super::docker::{self, Container};
use super::widgets::faint;
use super::{App, Job, Tab, What, Window, containers};

impl App {
  /// The Compose project of the selected container, and all its containers.
  pub fn project(&self) -> Option<(String, Vec<&Container>)> {
    let c = self
      .containers
      .iter()
      .find(|x| x.id == self.sel())
      .filter(|_| self.tab == Tab::Containers)?;
    let name = c.project()?;
    let all = self.containers.iter().filter(|x| x.project() == Some(name)).collect();
    Some((name.to_string(), all))
  }

  /// `p`: only the containers of the selected one's project show, or all of them again.
  pub fn only_project(&mut self) {
    if self.only.take().is_some() || self.tab != Tab::Containers {
      return;
    }

    match self.project() {
      Some((name, _)) => self.only = Some(name),
      None => self.msg = faint("Not of a Compose project"),
    }
  }

  /// `a`: what to do to all the containers of the selected one's project: start or stop them,
  /// restart them, or delete them, which asks again.
  pub fn ask_all(&mut self) {
    let Some((name, all)) = self.project() else {
      self.msg = faint("Not of a Compose project");
      return;
    };

    let ids: Vec<String> = all.iter().map(|x| x.id.clone()).collect();
    let job = |what| Job { what, name: name.clone(), rows: ids.clone() };
    let (up, down): (Vec<&Container>, Vec<&Container>) = all.iter().partition(|x| x.up());
    let (verb, first) = match up.is_empty() {
      true => ("start", job(What::Start(docker::ordered(&down)))),
      false => ("stop", job(What::Stop(docker::waves(&up).into_iter().rev().collect()))),
    };

    let text =
      format!("{name}: {} of {} containers up. What to do to all of them?", up.len(), all.len());
    let x = Window::ask("Project", text, String::new(), verb, first)
      .or("restart", job(What::Restart(docker::ordered(&all))))
      .then("delete", App::ask_project);
    self.open_window(Some(x));
  }

  /// Delete in a project's window: the window before its containers and network go, and its
  /// volumes if asked.
  fn ask_project(&self) -> Option<Window> {
    let (name, all) = self.project()?;
    let ids: Vec<String> = all.iter().map(|x| x.id.clone()).collect();
    let size = containers::written(self.df.as_ref(), &ids);
    let n = all.len();
    let them = if n == 1 { "its container".to_string() } else { format!("its {n} containers") };
    let stopped = if all.iter().any(|x| x.up()) { "stopped and " } else { "" };
    let text = format!(
      "{name}: {them} will be {stopped}deleted with the {{size}} they wrote, and its network."
    );

    let waves = docker::waves(&all).into_iter().rev().collect();
    let job =
      Job { what: What::Remove(waves, Some(name.clone()), vec![]), name: name.clone(), rows: ids };
    let x = Window::ask("Delete project?", text, size, "delete", job);
    Some(self.with_volumes(x, &all, Some(&name)))
  }
}

#[cfg(test)]
mod tests {
  use std::time::Instant;

  use ratatui::crossterm::event::KeyCode;

  use super::super::tests::{app, press, row, said, screen};
  use super::super::{Action, Msg};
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

  fn names(a: &App) -> Vec<String> {
    a.keys()
      .iter()
      .map(|id| a.containers.iter().find(|x| x.id == *id).unwrap().name().into())
      .collect()
  }

  #[test]
  fn p_shows_its_project_alone() {
    let mut a = app();
    press(&mut a, &[KeyCode::Char('p')]);
    assert_eq!(names(&a), ["shop-api-1", "shop-db-1", "shop-web-1"]);

    // the top line says which, the column of projects goes, the keys of all of it show
    let rows = screen(&mut a, 100);
    assert!(rows[0].ends_with("── shop | esc ──"), "{}", rows[0]);
    assert!(rows[1].starts_with(" STATE "), "{}", rows[1]);
    assert!(rows[23].ends_with("── ? | space stop | all | delete ──"), "{}", rows[23]);

    // Esc, q or `p` again show all; q quits no more
    for back in [KeyCode::Esc, KeyCode::Char('q'), KeyCode::Char('p')] {
      press(&mut a, &[KeyCode::Char('p')]);
      assert_eq!(press(&mut a, &[back]), Action::None, "{back:?}");
      assert!(a.only.is_none() && names(&a).len() == 11, "{back:?}");
    }

    // of no project: said; its last container gone, the project shows no more
    press(&mut a, &[KeyCode::Char('G'), KeyCode::Char('p')]);
    assert!(a.only.is_none());
    row(&screen(&mut a, 100), "Not of a Compose project");
    press(&mut a, &[KeyCode::Char('g'), KeyCode::Char('p')]);
    let others = a.containers.iter().filter(|x| x.project().is_none()).cloned().collect();
    a.take(Msg::Lists(Ok((others, a.images.clone(), a.volumes.clone()))), Instant::now());
    assert!(a.only.is_none() && names(&a).len() == 8);
  }

  #[test]
  fn a_asks_what_to_do_to_all_of_it() {
    let mut a = app();
    let mut all: Vec<String> =
      a.containers.iter().filter(|x| x.project().is_some()).map(|x| x.id.clone()).collect();

    // the first button stops them, what depends on a service first, as Compose does
    press(&mut a, &[KeyCode::Char('a')]);
    assert_eq!(said(&a), "Project shop: 3 of 3 containers up. What to do to all of them?");
    row(&screen(&mut a, 100), "[ Stop ]   [ Restart ]   [ Delete ]   [ No ]");
    let x = job(&mut a, &[KeyCode::Enter]);
    let waves = vec![ids(&a, &["shop-web-1"]), ids(&a, &["shop-db-1", "shop-api-1"])];
    assert_eq!((x.what, x.name.as_str(), &x.rows), (What::Stop(waves.clone()), "shop", &all));

    // the second restarts them in the order they start in
    let order = ids(&a, &["shop-db-1", "shop-api-1", "shop-web-1"]);
    let x = job(&mut a, &[KeyCode::Char('a'), KeyCode::Right, KeyCode::Enter]);
    assert_eq!(x.what, What::Restart(order.clone()));

    // the third asks again: them and the project's network go, its volumes too on the second
    // button
    press(&mut a, &[KeyCode::Char('a'), KeyCode::Right, KeyCode::Right, KeyCode::Enter]);
    let asked = said(&a);
    let them = "Delete project? shop: its 3 containers will be stopped and deleted with the ";
    assert!(asked.starts_with(them), "{asked}");
    let volumes = " they wrote, and its network. With volumes, shop_dbdata goes too, freeing ";
    assert!(asked.contains(volumes), "{asked}");
    let x = job(&mut a, &[KeyCode::Enter]);
    assert_eq!(x.what, What::Remove(waves.clone(), Some("shop".into()), vec![]));

    press(&mut a, &[KeyCode::Char('a'), KeyCode::Right, KeyCode::Right, KeyCode::Enter]);
    let x = job(&mut a, &[KeyCode::Right, KeyCode::Enter]);
    let dbdata = vec!["shop_dbdata".to_string()];
    assert_eq!(x.what, What::Remove(waves, Some("shop".into()), dbdata));
    all.push("shop_dbdata".into());
    assert_eq!(x.rows, all);

    // No leaves them; stopped, the first button starts them
    press(&mut a, &[KeyCode::Char('a'), KeyCode::Right, KeyCode::Right, KeyCode::Right]);
    assert_eq!(press(&mut a, &[KeyCode::Enter]), Action::None);
    assert!(a.window.is_none() && a.jobs == 0);
    for c in a.containers.iter_mut() {
      c.state = "exited".into();
    }

    press(&mut a, &[KeyCode::Char('a')]);
    assert!(said(&a).starts_with("Project shop: 0 of 3 containers up."));
    assert_eq!(job(&mut a, &[KeyCode::Enter]).what, What::Start(order));

    // of no project: said, nothing asked
    press(&mut a, &[KeyCode::Char('G'), KeyCode::Char('a')]);
    assert!(a.window.is_none());
    row(&screen(&mut a, 100), "Not of a Compose project");
  }
}
