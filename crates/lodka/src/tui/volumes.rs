// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! The Volumes tab: each volume with its size, age, the containers that use it and where it is
//! mounted in them.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::widgets::{Cell, Row};

use super::docker::{Container, PROJECT, Volume};
use super::images::{AGE, LONG, SIZE, USED, in_use};
use super::projects::VOLUME;
use super::widgets::{
  DASH, GAP, dim, faint, fmt_age, fmt_size, several, shorten, shorten_end, text,
};
use super::{App, Job, Sort, Tab, What, Window};

/// The cells MOUNTED AT needs to show; last, it takes what is left.
const AT: u16 = 12;

/// A row of the tab.
pub struct VolumeRow {
  pub name: String,
  /// Made without a name: a long id, shown short.
  anonymous: bool,
  /// None until dockerd has measured it.
  pub size: Option<u64>,
  created: Option<i64>,
  /// The containers that mount it, by name.
  pub used: Vec<String>,
  /// Where the first of them has it.
  pub at: String,
  /// A running container that has it, by id, and where: a shell opens there.
  pub open: Option<(String, String)>,
}

impl VolumeRow {
  /// The name as the list shows it: the start of an anonymous one's id.
  pub fn label(&self) -> &str {
    if self.anonymous { &self.name[..self.name.len().min(12)] } else { &self.name }
  }
}

impl App {
  /// The rows `/` finds by name, in the chosen order.
  pub fn volume_rows(&self) -> Vec<VolumeRow> {
    let mut out = self.all_volume_rows();
    out.retain(|x| self.finds(Tab::Volumes, &[&x.name]));
    out
  }

  /// All the rows in the chosen order: by size the biggest first, by age the newest.
  pub fn all_volume_rows(&self) -> Vec<VolumeRow> {
    let sized = |name: &str| self.df.as_ref()?.volumes.iter().find(|x| x.name == name);
    let row = |x: &Volume| {
      // each container that mounts it, and where
      let at = |c: &Container| {
        let mount = c.mounts.iter().find(|m| m.kind == "volume" && m.name == x.name)?;
        Some(mount.destination.clone())
      };

      let users: Vec<(&Container, String)> =
        self.containers.iter().filter_map(|c| Some((c, at(c)?))).collect();
      let running = users.iter().find(|x| x.0.state == "running");
      VolumeRow {
        name: x.name.clone(),
        anonymous: x.anonymous()
          || x.name.len() == 64 && x.name.bytes().all(|b| b.is_ascii_hexdigit()),
        size: sized(&x.name).map(|v| v.usage_data.size).filter(|n| *n >= 0).map(|n| n as u64),
        created: x.created(),
        used: users.iter().map(|x| x.0.name().to_string()).collect(),
        at: users.first().map(|x| x.1.clone()).unwrap_or_default(),
        open: running.map(|x| (x.0.id.clone(), x.1.clone())),
      }
    };

    let mut out: Vec<VolumeRow> = self.volumes.iter().map(row).collect();
    let name = |x: &VolumeRow| (x.anonymous, x.name.to_lowercase());
    let (by, rev) = self.chosen.orders[Tab::Volumes as usize];
    match by {
      Sort::Size => out.sort_by(|a, b| b.size.cmp(&a.size).then_with(|| name(a).cmp(&name(b)))),
      Sort::Name => out.sort_by_cached_key(name),
      Sort::Age => {
        out.sort_by(|a, b| b.created.cmp(&a.created).then_with(|| name(a).cmp(&name(b))))
      }
      Sort::Used => out.sort_by_cached_key(|x| (x.used.is_empty(), x.used.join(" "), name(x))),
      _ => {}
    }

    if rev {
      out.reverse();
    }

    out
  }

  /// The volumes that can go with `all`, as no other container uses them: those they mount, and
  /// those Compose made for `project`. By name.
  pub fn their_volumes(&self, all: &[&Container], project: Option<&str>) -> Vec<VolumeRow> {
    let theirs = |name: &String| all.iter().any(|c| c.name() == name);
    let made = |name: &str| {
      let made_for = |x: &Volume| x.labels.get(PROJECT).map(String::as_str) == project;
      project.is_some() && self.volumes.iter().any(|x| x.name == name && made_for(x))
    };

    let mut out: Vec<VolumeRow> = self.all_volume_rows();
    out.retain(|x| (made(&x.name) || x.used.iter().any(theirs)) && x.used.iter().all(theirs));
    out.sort_by_cached_key(|x| (x.anonymous, x.name.to_lowercase()));
    out
  }

  /// The size of the volumes of these names together; empty until dockerd measured them all.
  pub fn volumes_size(&self, names: &[String]) -> String {
    let rows = self.all_volume_rows();
    let size = |name: &String| rows.iter().find(|x| x.name == *name).and_then(|x| x.size);
    names.iter().map(size).sum::<Option<u64>>().map(fmt_size).unwrap_or_default()
  }

  /// A delete's window with a second button that deletes the volumes of `all` too, when they
  /// have some no other container uses.
  pub fn with_volumes(&self, x: Window, all: &[&Container], project: Option<&str>) -> Window {
    let volumes = self.their_volumes(all, project);
    let Some((_, job)) = x.jobs.first().filter(|_| !volumes.is_empty()) else { return x };

    let names: Vec<String> = volumes.iter().map(|x| x.name.clone()).collect();
    let mut job = job.clone();
    if let What::Remove(_, _, x) = &mut job.what {
      x.clone_from(&names);
    }

    job.rows.extend(names.iter().cloned());
    let labels: Vec<&str> = volumes.iter().map(VolumeRow::label).collect();
    let text = format!("{} {}", x.text, going(&labels));
    let data = self.volumes_size(&names);
    Window { text, data, ..x }.or("with volumes", job)
  }

  /// The selected volume: a row of the tab, or of a project's page.
  pub fn sel_volume(&self) -> Option<VolumeRow> {
    match (self.tab, self.item()) {
      (Tab::Volumes, _) => self.volume_rows().into_iter().find(|x| x.name == self.sel()),
      (_, Some((VOLUME, name))) => self.all_volume_rows().into_iter().find(|x| x.name == name),
      _ => None,
    }
  }

  /// The window before a volume goes with its data; one a container uses says which instead.
  pub fn ask_volume(&self) -> Option<Window> {
    let x = self.sel_volume()?;
    let name = x.label().to_string();
    if !x.used.is_empty() {
      return Some(Window::notice("Cannot delete", in_use(&name, &x.used)));
    }

    let size = x.size.map(fmt_size).unwrap_or_default();
    let job = Job {
      what: What::RemoveVolume(x.name.clone()),
      name: name.clone(),
      rows: vec![x.name.clone()],
    };
    let text = format!("{name} will be deleted with its data, freeing {{size}}.");
    Some(Window::ask("Delete volume?", text, size, "delete", job))
  }

  pub fn draw_volumes(&mut self, f: &mut Frame, inner: Rect) {
    let now = self.at;
    let all = self.volume_rows();
    let widest = |of: &dyn Fn(&VolumeRow) -> usize| all.iter().map(of).max().unwrap_or(0) as u16;
    let w_name = widest(&|x| x.label().chars().count()).clamp(6, LONG);
    let w_used = widest(&|x| x.used.join(", ").chars().count()).clamp(USED, LONG);

    // narrow, where it is mounted gives way first, then the age, then what uses the volume; the
    // name always shows
    let used = SIZE + w_name + USED + 2 * GAP <= inner.width;
    let age = used && AGE + SIZE + w_name + USED + 3 * GAP <= inner.width;
    let at = age && AGE + SIZE + w_name + w_used + AT + 4 * GAP <= inner.width;
    let shown = [age, true, true, used, at];
    let only = |cells: [Cell<'static>; 5]| -> Vec<Cell<'static>> {
      cells.into_iter().zip(shown).filter(|x| x.1).map(|x| x.0).collect()
    };

    let widths = [AGE, SIZE, w_name, w_used, AT];
    let mut widths: Vec<u16> = widths.into_iter().zip(shown).filter(|x| x.1).map(|x| x.0).collect();
    widths.pop();
    let room = usize::from(inner.width.saturating_sub(widths.iter().map(|w| w + GAP).sum()));
    let by = if at { usize::from(w_used) } else { room };

    let (sort, rev) = self.chosen.orders[Tab::Volumes as usize];
    let header = only([
      Cell::from(Line::from(sort.head(rev, Some(Sort::Age), "AGE")).right_aligned()),
      Cell::from(Line::from(sort.head(rev, Some(Sort::Size), "SIZE")).right_aligned()),
      Cell::from(sort.head(rev, Some(Sort::Name), "NAME")),
      Cell::from(sort.head(rev, Some(Sort::Used), "USED BY")),
      Cell::from(sort.head(rev, None, "MOUNTED AT")),
    ]);

    let rows = all.into_iter().map(|x| {
      let size = match x.size {
        Some(n) => text(fmt_size(n)),
        None => dim(DASH),
      };

      let created = match x.created {
        Some(t) => text(fmt_age(t, now)),
        None => dim(DASH),
      };

      let name = shorten_end(x.label(), usize::from(w_name));
      let used = match (self.busy.get(&x.name), x.used.is_empty()) {
        (Some(doing), _) => faint(*doing),
        (None, true) => dim(DASH),
        (None, false) => text(several(&x.used, ", ", by)),
      };

      let path = if x.at.is_empty() { dim(DASH) } else { text(shorten(&x.at, room)) };
      Row::new(only([
        Cell::from(Line::from(created).right_aligned()),
        Cell::from(Line::from(size).right_aligned()),
        Cell::from(if x.anonymous { dim(name) } else { text(name) }),
        Cell::from(used),
        Cell::from(path),
      ]))
    });

    let rows: Vec<Row> = rows.collect();
    let cols = self.draw_rows(f, inner, &widths, header, rows);
    let sorts = [Some(Sort::Age), Some(Sort::Size), Some(Sort::Name), Some(Sort::Used), None];
    let sorts = sorts.into_iter().zip(shown).filter(|x| x.1).map(|x| x.0);
    self.hits.heads = sorts.zip(cols).filter_map(|(x, r)| Some((x?, r))).collect();
  }
}

/// What a delete's second button deletes besides: `With volumes, shop_dbdata goes too, freeing
/// {data}.`
fn going(names: &[&str]) -> String {
  let list = match names {
    [] => String::new(),
    [one] => one.to_string(),
    [rest @ .., last] if rest.len() < 3 => format!("{} and {last}", rest.join(", ")),
    [a, b, rest @ ..] => format!("{a}, {b} and {} more", rest.len()),
  };

  let go = if names.len() == 1 { "goes" } else { "go" };
  format!("With volumes, {list} {go} too, freeing {{data}}.")
}

#[cfg(test)]
mod tests {
  use std::time::Instant;

  use ratatui::crossterm::event::KeyCode;

  use super::super::tests::{app, color_of, press, row, said, screen};
  use super::super::widgets::{DIM, TEXT};
  use super::super::{Action, Msg};
  use super::*;

  #[test]
  fn lists_volumes_with_who_uses_them() {
    let mut a = app();
    press(&mut a, &[KeyCode::Char('4')]);
    let rows = screen(&mut a, 100);
    assert_eq!(rows[2].trim_end(), "   AGE  SIZE ↓  NAME          USED BY    MOUNTED AT");
    assert_eq!(rows[3].trim_end(), "   now     89B  shop_dbdata   shop-db-1  /data");
    assert_eq!(rows[4].trim_end(), "   now      0B  backups       –          –");
    assert_eq!(rows[5].trim_end(), "   now      0B  fbffef0b363d  old        /cache");

    // an anonymous one is short and dim
    press(&mut a, &[KeyCode::Char('g')]);
    for (mark, text, want) in [
      ("fbffef0b363d", "fbffef0b363d", DIM),
      ("fbffef0b363d", "old", TEXT),
      ("fbffef0b363d", "/cache", TEXT),
      ("backups", "backups", TEXT),
      ("backups", "0B", TEXT),
      ("backups", "now", TEXT),
      ("backups", "–", DIM),
      ("MOUNTED AT", "MOUNTED AT", DIM),
    ] {
      assert_eq!(color_of(&mut a, mark, text), want, "{mark} {text}");
    }

    // until Docker has measured them, a dash for the size; by name, the named ones first
    a.df = None;
    press(&mut a, &[KeyCode::Char('s')]);
    let rows = screen(&mut a, 100);
    assert_eq!(rows[3].trim_end(), "   now       –  backups       –          –");
    assert_eq!(rows[4].trim_end(), "   now       –  shop_dbdata   shop-db-1  /data");
    assert_eq!(rows[5].trim_end(), "   now       –  fbffef0b363d  old        /cache");

    // by who uses it: those in use first
    press(&mut a, &[KeyCode::Char('s')]);
    let names: Vec<String> = a.volume_rows().iter().map(|x| x.label().to_string()).collect();
    assert_eq!(
      (a.chosen.orders[Tab::Volumes as usize].0, names),
      (Sort::Used, ["fbffef0b363d", "shop_dbdata", "backups"].map(String::from).to_vec())
    );

    // narrow, where it is mounted gives way first, then the age, then who uses it
    let head =
      |a: &mut App, w: u16| screen(a, w)[2].split_whitespace().collect::<Vec<_>>().join(" ");
    for (w, want) in [
      (54, "AGE SIZE NAME USED BY ↑ MOUNTED AT"),
      (53, "AGE SIZE NAME USED BY ↑"),
      (40, "AGE SIZE NAME USED BY ↑"),
      (39, "SIZE NAME USED BY ↑"),
      (33, "SIZE NAME USED BY ↑"),
      (32, "SIZE NAME"),
    ] {
      assert_eq!(head(&mut a, w), want, "{w}");
    }
  }

  #[test]
  fn opens_a_shell_where_a_container_has_the_volume() {
    let mut a = app();
    press(&mut a, &[KeyCode::Char('4')]);
    let db = a.containers.iter().find(|x| x.name() == "shop-db-1").unwrap().id.clone();
    assert!(screen(&mut a, 100)[23].ends_with("──── ? | x shell ──"));
    assert_eq!(
      press(&mut a, &[KeyCode::Char('x')]),
      Action::Shell(db, Some("/data".into()), "shop_dbdata".into())
    );

    // no running container has it: a window says so, and the hints don't offer it
    press(&mut a, &[KeyCode::Down]);
    assert!(screen(&mut a, 100)[23].ends_with("──── ? | delete ──"));
    assert_eq!(press(&mut a, &[KeyCode::Char('x')]), Action::None);
    assert_eq!(said(&a), "No shell No running container has backups mounted.");
    press(&mut a, &[KeyCode::Esc, KeyCode::Down, KeyCode::Char('x')]);
    assert_eq!(said(&a), "No shell No running container has fbffef0b363d mounted.");

    // a volume is on the VM's disk, in no folder of the Mac: `e` does nothing
    assert_eq!(press(&mut a, &[KeyCode::Esc, KeyCode::Char('e')]), Action::None);
    assert!(a.window.is_none());
  }

  #[test]
  fn deletes_a_volume_no_container_uses() {
    let mut a = app();
    press(&mut a, &[KeyCode::Char('4'), KeyCode::Char('d')]);
    assert_eq!(said(&a), "Cannot delete shop_dbdata is used by shop-db-1. Delete it first.");
    let keys = [KeyCode::Esc, KeyCode::Char('c')];
    assert_eq!(press(&mut a, &keys), Action::Copy("shop_dbdata".into()));

    // its data goes with it, which the window says
    press(&mut a, &[KeyCode::Down, KeyCode::Char('d')]);
    assert_eq!(said(&a), "Delete volume? backups will be deleted with its data, freeing 0B.");
    let rows = screen(&mut a, 100);
    for x in ["╭─ Delete volume? ─", "[ Delete ]   [ No ]"] {
      row(&rows, x);
    }

    // a size Docker has not measured yet
    let df = a.df.take();
    assert_eq!(said(&a), "Delete volume? backups will be deleted with its data, freeing 0B.");
    press(&mut a, &[KeyCode::Esc, KeyCode::Char('d')]);
    assert_eq!(said(&a), "Delete volume? backups will be deleted with its data, freeing ….");
    a.take(Msg::Df(Ok(df.unwrap())), Instant::now());
    assert_eq!(said(&a), "Delete volume? backups will be deleted with its data, freeing 0B.");

    assert_eq!(press(&mut a, &[KeyCode::Esc]), Action::None);
    let Action::Job(job) = press(&mut a, &[KeyCode::Char('d'), KeyCode::Enter]) else { panic!() };
    assert_eq!(
      (job.what, job.name.as_str(), job.rows.len()),
      (What::RemoveVolume("backups".into()), "backups", 1)
    );

    // an anonymous one by its whole name, shown short
    a.containers.retain(|x| x.name() != "old");
    press(&mut a, &[KeyCode::Down, KeyCode::Char('d')]);
    assert_eq!(said(&a), "Delete volume? fbffef0b363d will be deleted with its data, freeing 0B.");
    let Action::Job(job) = press(&mut a, &[KeyCode::Enter]) else { panic!() };
    let What::RemoveVolume(name) = job.what else { panic!() };
    assert!(name.len() == 64 && name.starts_with("fbffef0b363d") && job.name == "fbffef0b363d");
    assert_eq!(press(&mut a, &[KeyCode::Char('c')]), Action::Copy(name));
  }

  #[test]
  fn a_delete_takes_the_volumes_no_one_else_uses() {
    let mut a = app();
    let mut spare = a.volumes.iter().find(|x| x.name == "shop_dbdata").unwrap().clone();
    spare.name = "shop_spare".into();
    a.volumes.push(spare);
    let names = |a: &App, of: &[&str], project| {
      let all: Vec<&Container> = a.containers.iter().filter(|c| of.contains(&c.name())).collect();
      a.their_volumes(&all, project).into_iter().map(|x| x.name).collect::<Vec<_>>()
    };

    // those it mounts, a folder not; a project's own Compose made even if none mounts them
    let shop = ["shop-web-1", "shop-db-1", "shop-api-1"];
    assert_eq!(names(&a, &["shop-db-1"], None), ["shop_dbdata"]);
    assert!(names(&a, &["shop-web-1"], None).is_empty());
    assert_eq!(names(&a, &shop, Some("shop")), ["shop_dbdata", "shop_spare"]);
    assert_eq!(names(&a, &shop, Some("other")), ["shop_dbdata"]);

    // not one another container uses too
    let mounts = a.containers.iter().find(|c| c.name() == "shop-db-1").unwrap().mounts.clone();
    a.containers.iter_mut().find(|c| c.name() == "notes").unwrap().mounts = mounts;
    assert!(names(&a, &["shop-db-1"], None).is_empty());
    assert_eq!(names(&a, &shop, Some("shop")), ["shop_spare"]);

    // the text names a few, then counts
    let all = ["a", "b", "c", "d", "e"];
    let said: Vec<String> = [1, 2, 3, 5].map(|n| going(&all[..n])).into();
    assert_eq!(
      said,
      [
        "With volumes, a goes too, freeing {data}.",
        "With volumes, a and b go too, freeing {data}.",
        "With volumes, a, b and c go too, freeing {data}.",
        "With volumes, a, b and 3 more go too, freeing {data}.",
      ]
    );
  }
}
