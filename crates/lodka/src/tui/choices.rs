// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! What the person chose in the UI that its next run keeps: the logs' wrap and times, each
//! tab's sorted column and order. Kept in a file of the state folder, `key = value` lines as
//! lodka.conf has, of what differs from the defaults.

use std::path::Path;
use std::{fs, io};

use super::{Sort, Tab};
use crate::dirs;

/// The tabs whose order is kept, as the file names them.
const SORTED: [(Tab, &str); 4] = [
  (Tab::Containers, "containers"),
  (Tab::Projects, "projects"),
  (Tab::Images, "images"),
  (Tab::Volumes, "volumes"),
];

#[derive(Clone, Debug, PartialEq)]
pub struct Choices {
  /// The logs' long lines go on in the rows under them.
  pub wraps: bool,
  /// The logs' lines start with their times.
  pub times: bool,
  /// Each tab's sorted column, and whether its order is turned from the column's own.
  pub orders: [(Sort, bool); 5],
}

impl Default for Choices {
  /// The logs a line a row with no times; containers and projects by name, the rest the
  /// biggest first.
  fn default() -> Choices {
    let orders = [
      (Sort::Name, false),
      (Sort::Name, false),
      (Sort::Size, false),
      (Sort::Size, false),
      (Sort::Size, false),
    ];
    Choices { wraps: false, times: false, orders }
  }
}

impl Choices {
  /// The choices kept in `file`; the defaults when it is missing or can't be read.
  pub fn load(file: &Path) -> Choices {
    fs::read_to_string(file).map(|x| Choices::parse(&x)).unwrap_or_default()
  }

  /// Writes the choices to `file` whole, through a rename from a file of this process's own: two
  /// UIs may write it at once.
  pub fn save(&self, file: &Path) -> io::Result<()> {
    dirs::mkdir(file.parent().unwrap_or(Path::new("/")))?;
    let tmp = file.with_extension(format!("new{}", std::process::id()));
    let done = fs::write(&tmp, self.text()).and_then(|()| fs::rename(&tmp, file));
    if done.is_err() {
      let _ = fs::remove_file(&tmp);
    }

    done
  }

  /// `on` with what changed here since `before`: another UI's choices kept in between stay.
  pub fn over(&self, before: &Choices, mut on: Choices) -> Choices {
    if self.wraps != before.wraps {
      on.wraps = self.wraps;
    }

    if self.times != before.times {
      on.times = self.times;
    }

    for (i, x) in self.orders.iter().enumerate() {
      if *x != before.orders[i] {
        on.orders[i] = *x;
      }
    }

    on
  }

  /// The choices a file's text has, the defaults for the rest: a line of another key, or with a
  /// value its key can't have, such as a column its tab has no more, counts for nothing.
  fn parse(text: &str) -> Choices {
    let mut x = Choices::default();
    for (key, value) in text.lines().filter_map(dirs::entry) {
      let flag = match value {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
      };

      let sorted = key.strip_prefix("sort.").and_then(|k| SORTED.iter().find(|x| x.1 == k));
      match (key, sorted) {
        ("logs.wrap", _) => x.wraps = flag.unwrap_or(x.wraps),
        ("logs.time", _) => x.times = flag.unwrap_or(x.times),
        (_, Some(&(tab, _))) => {
          if let Some(order) = order(tab, value) {
            x.orders[tab as usize] = order;
          }
        }
        _ => {}
      }
    }

    x
  }

  /// The file's text: the choices that differ from the defaults, a line each, so that a default
  /// a new lodka changes reaches what the person never chose.
  fn text(&self) -> String {
    let all = Choices::default();
    let mut out = String::new();
    if self.wraps != all.wraps {
      out += &format!("logs.wrap = {}\n", self.wraps);
    }

    if self.times != all.times {
      out += &format!("logs.time = {}\n", self.times);
    }

    for (tab, name) in SORTED {
      let (sort, turned) = self.orders[tab as usize];
      if (sort, turned) != all.orders[tab as usize] {
        let turned = if turned { " turned" } else { "" };
        out += &format!("sort.{name} = {}{turned}\n", word(sort));
      }
    }

    out
  }
}

/// A tab's order as the file says it, its column then `turned` when the order is; None for a
/// column the tab doesn't have.
fn order(tab: Tab, value: &str) -> Option<(Sort, bool)> {
  let words: Vec<&str> = value.split_whitespace().collect();
  let (name, turned) = match words[..] {
    [name] => (name, false),
    [name, "turned"] => (name, true),
    _ => return None,
  };

  let sort = tab.columns().iter().copied().find(|&x| word(x) == name)?;
  Some((sort, turned))
}

/// A column as the file names it.
fn word(x: Sort) -> &'static str {
  match x {
    Sort::Size => "size",
    Sort::Name => "name",
    Sort::Age => "age",
    Sort::Used => "used",
    Sort::Project => "project",
    Sort::Cpu => "cpu",
    Sort::Mem => "mem",
  }
}

#[cfg(test)]
mod tests {
  use std::env;
  use std::path::PathBuf;
  use std::time::Instant;

  use ratatui::crossterm::event::KeyCode;

  use super::super::docker::tests::recorded;
  use super::super::tests::{app, linked, press, row, screen};
  use super::*;

  /// An empty folder of the test's own, not made yet.
  fn folder(name: &str) -> PathBuf {
    let dir = env::temp_dir().join(format!("lodka-choices-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    dir
  }

  fn with(f: impl FnOnce(&mut Choices)) -> Choices {
    let mut x = Choices::default();
    f(&mut x);
    x
  }

  #[test]
  fn reads_what_it_knows_and_skips_the_rest() {
    let text = "logs.wrap = true\n# mine\nlogs.time=true\n sort.volumes =  age \n\
      sort.projects = mem turned\nsort.images = name\nsort.images = used turned\n";
    let want = with(|x| {
      (x.wraps, x.times) = (true, true);
      x.orders[Tab::Volumes as usize] = (Sort::Age, false);
      x.orders[Tab::Projects as usize] = (Sort::Mem, true);
      // the last line of a key counts
      x.orders[Tab::Images as usize] = (Sort::Used, true);
    });
    assert_eq!(Choices::parse(text), want);

    // unknown keys, values a key can't have, a column the tab doesn't have (any more): defaults
    for x in [
      "logs.wrap = yes",
      "logs.wrap = 1",
      "logs.wrap =",
      "logs.wrap",
      "wrap = true",
      "Logs.Wrap = true",
      "sort.images = cpu",
      "sort.projects = size",
      "sort.containers = disk",
      "sort.vm = size",
      "sort.images = size up",
      "sort.images = turned",
      "sort.images = name turned twice",
      "sort.images =",
      "sort = name",
      "= true",
      "",
    ] {
      assert_eq!(Choices::parse(x), Choices::default(), "{x}");
    }

    // a bad line spoils only itself
    let text = "logs.wrap = true\nlogs.time = maybe\nsort.images = big\nsort.containers = cpu";
    let want = with(|x| (x.wraps, x.orders[0]) = (true, (Sort::Cpu, false)));
    assert_eq!(Choices::parse(text), want);
  }

  #[test]
  fn writes_what_differs_from_the_defaults() {
    assert_eq!(Choices::default().text(), "");
    let x = with(|x| {
      x.times = true;
      x.orders[Tab::Containers as usize] = (Sort::Project, true);
      x.orders[Tab::Volumes as usize] = (Sort::Size, true);
      x.orders[Tab::Images as usize] = (Sort::Name, false);
    });
    let want = "logs.time = true\nsort.containers = project turned\nsort.images = name\n\
      sort.volumes = size turned\n";
    assert_eq!(x.text(), want);

    // every column of every tab, in either order, reads back as it was
    for (tab, _) in SORTED {
      for &sort in tab.columns() {
        for turned in [false, true] {
          let x = with(|x| (x.wraps, x.orders[tab as usize]) = (turned, (sort, turned)));
          assert_eq!(Choices::parse(&x.text()), x, "{tab:?} {sort:?} {turned}");
        }
      }
    }
  }

  #[test]
  fn a_file_missing_or_unreadable_is_the_defaults() {
    let dir = folder("file");
    let file = dir.join("lodka").join("ui");
    assert_eq!(Choices::load(&file), Choices::default());

    let x = with(|x| (x.wraps, x.orders[Tab::Projects as usize]) = (true, (Sort::Cpu, false)));
    x.save(&file).unwrap();
    assert_eq!(Choices::load(&file), x);
    assert_eq!(fs::read_dir(file.parent().unwrap()).unwrap().count(), 1);
    Choices::default().save(&file).unwrap();
    assert_eq!(fs::read_to_string(&file).unwrap(), "");

    fs::remove_file(&file).unwrap();
    fs::create_dir(&file).unwrap();
    assert_eq!(Choices::load(&file), Choices::default());
    assert!(x.save(&file).is_err());
    assert_eq!(fs::read_dir(file.parent().unwrap()).unwrap().count(), 1);

    // a folder that can't be made
    assert!(x.save(Path::new("/dev/null/lodka/ui")).is_err());
    fs::remove_dir_all(&dir).unwrap();
  }

  #[test]
  fn the_ui_starts_with_what_was_chosen_and_keeps_a_change() {
    let dir = folder("app");
    let file = dir.join("ui");
    fs::create_dir_all(&dir).unwrap();
    fs::write(&file, "logs.wrap = true\nsort.images = name turned\nsort.vm = size\n").unwrap();

    let t = Instant::now();
    let (mut a, _f) = linked(recorded(), t);
    a.keep_in(file.clone());
    assert_eq!(a.chosen.orders[Tab::Images as usize], (Sort::Name, true));
    assert_eq!(a.chosen.orders[Tab::Containers as usize], (Sort::Name, false));
    press(&mut a, &[KeyCode::Char('3')]);
    row(&screen(&mut a, 120), "NAME ↓");

    // the logs open wrapped; their times, shown, are kept for the next ones
    press(&mut a, &[KeyCode::Char('1'), KeyCode::Enter]);
    assert!(a.logs.as_ref().is_some_and(|x| x.wraps && !x.times));
    press(&mut a, &[KeyCode::Char('t'), KeyCode::Esc, KeyCode::Down, KeyCode::Enter]);
    assert!(a.logs.as_ref().is_some_and(|x| x.wraps && x.times));

    // nothing written until a choice changes, then all of them; a key that changes none, nothing
    assert_eq!(fs::read_to_string(&file).unwrap().lines().count(), 3);
    a.keep();
    let want = "logs.wrap = true\nlogs.time = true\nsort.images = name turned\n";
    assert_eq!(fs::read_to_string(&file).unwrap(), want);
    press(&mut a, &[KeyCode::Esc, KeyCode::Char('3'), KeyCode::Char('s')]);
    a.keep();
    let want = "logs.wrap = true\nlogs.time = true\nsort.images = used\n";
    assert_eq!(fs::read_to_string(&file).unwrap(), want);
    fs::remove_file(&file).unwrap();
    press(&mut a, &[KeyCode::Down]);
    a.keep();
    assert!(!file.exists());

    // the next run starts with them, the file removed meanwhile only with what changed since;
    // without the file, with the defaults
    a.chosen.orders[Tab::Containers as usize] = (Sort::Cpu, false);
    a.keep();
    let mut b = app();
    b.keep_in(file.clone());
    assert_eq!(b.chosen, with(|x| x.orders[Tab::Containers as usize] = (Sort::Cpu, false)));
    fs::remove_file(&file).unwrap();
    b.keep_in(file.clone());
    assert_eq!(b.chosen, Choices::default());

    // two UIs at once: a choice of one stays through the other's next
    a.keep_in(file.clone());
    press(&mut a, &[KeyCode::Char('1'), KeyCode::Enter, KeyCode::Char('w'), KeyCode::Esc]);
    a.keep();
    press(&mut b, &[KeyCode::Char('3'), KeyCode::Char('s')]);
    b.keep();
    assert_eq!(fs::read_to_string(&file).unwrap(), "logs.wrap = true\nsort.images = name\n");
    fs::remove_file(&file).unwrap();

    // a folder it can't be written to: the choice stays for the run
    b.keep_in(PathBuf::from("/dev/null/ui"));
    press(&mut b, &[KeyCode::Char('3'), KeyCode::Char('S')]);
    b.keep();
    assert_eq!(b.chosen.orders[Tab::Images as usize], (Sort::Size, true));
    fs::remove_dir_all(&dir).unwrap();
  }
}
