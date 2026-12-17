// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! What takes the VM's disk and what can go, a row a kind under the VM tab's fields, cleaned
//! after a confirmation.

use std::collections::HashSet;

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, Row};

use super::docker::{Container, Prune};
use super::vm::Vm;
use super::widgets::{DASH, DIM, dim, faint, fmt_size, plural, text};
use super::{App, Job, What, Window};

/// Cells of SIZE and FREES, the gap after each.
const SIZE: usize = 6;
const GAP: &str = "  ";
const BUILD: &str = "Build cache";
const ALL: &str = "All of these";
/// Said instead of a dialog whose numbers Docker has not given yet.
pub const MEASURING: &str = "Docker is still measuring the disk";

/// A row of the tab: a kind of what Docker keeps on the disk.
pub struct Clean {
  pub label: &'static str,
  /// What the dialog and a message call what goes.
  name: &'static str,
  /// Bytes the kind takes, and those a clean frees, as far as Docker tells before it.
  size: u64,
  pub frees: u64,
  /// What goes, by name; none: nothing to clean.
  goes: Vec<String>,
  /// What those are, after their number: `stopped`, `no container uses`.
  which: &'static str,
  /// What one of them is called.
  unit: &'static str,
  kinds: Vec<Prune>,
}

impl Clean {
  /// What goes, as its row says it: `2 stopped`, `3 unused records of docker build`.
  fn going(&self) -> String {
    let n = self.goes.len();
    match self.label {
      BUILD => format!("{n} unused {} of {}", plural(n, self.unit), self.which),
      _ => format!("{n} {}", self.which),
    }
  }
}

impl App {
  /// The rows: the containers, the images and the volumes, as their tabs, the build cache, then
  /// all at once.
  pub fn cleans(&self) -> Vec<Clean> {
    let Some(df) = &self.df else { return vec![] };
    let size = |x: i64| x.max(0) as u64;
    let short = |x: &str| x[..x.len().min(12)].to_string();

    // as `docker system df`: a record shared with an image counts as the image's
    let own = || df.build_cache.iter().filter(|x| !x.shared);
    let idle = df.build_cache.iter().filter(|x| !x.in_use).count();
    let build = Clean {
      label: BUILD,
      name: "the build cache",
      size: own().map(|x| size(x.size)).sum(),
      frees: own().filter(|x| !x.in_use).map(|x| size(x.size)).sum(),
      goes: vec![String::new(); idle],
      which: "docker build",
      unit: "record",
      kinds: vec![Prune::Build],
    };

    let written = |c: &Container| df.containers.iter().find(|x| x.id == c.id).map(|x| x.size_rw);
    let stopped: Vec<&Container> = self.containers.iter().filter(|x| !x.up()).collect();
    let containers = Clean {
      label: "Containers",
      name: "stopped containers",
      size: df.containers.iter().map(|x| size(x.size_rw)).sum(),
      frees: stopped.iter().filter_map(|x| written(x)).map(size).sum(),
      goes: stopped.iter().map(|x| x.name().to_string()).collect(),
      which: "stopped",
      unit: "container",
      kinds: vec![Prune::Containers],
    };

    // what no container of `keep` uses: of all of them, or of those a clean of all leaves
    let images = |keep: &dyn Fn(&Container) -> bool| {
      let used: HashSet<&str> =
        self.containers.iter().filter(|x| keep(x)).map(|x| x.image_id.as_str()).collect();
      let unused: Vec<_> = df.images.iter().filter(|x| !used.contains(x.id.as_str())).collect();
      let name = |x: &&super::docker::Image| match x.tags().next() {
        Some(tag) => tag.to_string(),
        None => x.short().to_string(),
      };

      Clean {
        label: "Images",
        name: "unused images",
        size: size(df.layers_size),
        // the layers an image shares with another stay while the other does
        frees: unused.iter().map(|x| size(x.size - x.shared_size.max(0))).sum(),
        goes: unused.iter().map(name).collect(),
        which: "no container uses",
        unit: "image",
        kinds: vec![Prune::Images],
      }
    };

    let volumes = |keep: &dyn Fn(&Container) -> bool| {
      let mounts = self.containers.iter().filter(|x| keep(x)).flat_map(|x| &x.mounts);
      let used: HashSet<&str> =
        mounts.filter(|x| x.kind == "volume").map(|x| x.name.as_str()).collect();
      let unused = df.volumes.iter().filter(|x| x.anonymous() && !used.contains(x.name.as_str()));
      let unused: Vec<_> = unused.collect();
      Clean {
        label: "Volumes",
        name: "anonymous volumes",
        size: df.volumes.iter().map(|x| size(x.usage_data.size)).sum(),
        frees: unused.iter().map(|x| size(x.usage_data.size)).sum(),
        goes: unused.iter().map(|x| short(&x.name)).collect(),
        which: "anonymous no container uses",
        unit: "volume",
        kinds: vec![Prune::Volumes],
      }
    };

    // all at once: what the stopped containers used goes after them
    let (rest_images, rest_volumes) = (images(&|x| x.up()), volumes(&|x| x.up()));
    let parts = [&containers, &rest_images, &rest_volumes, &build];
    let count = |x: &Clean| format!("{} {}", x.goes.len(), plural(x.goes.len(), x.unit));
    let all = Clean {
      label: ALL,
      name: "all of these",
      size: build.size + containers.size + rest_images.size + rest_volumes.size,
      frees: parts.iter().map(|x| x.frees).sum(),
      goes: parts.iter().filter(|x| !x.goes.is_empty()).map(|x| count(x)).collect(),
      which: "",
      unit: "",
      kinds: vec![Prune::Containers, Prune::Images, Prune::Volumes, Prune::Build],
    };

    vec![containers, images(&|_| true), volumes(&|_| true), build, all]
  }

  /// The window before a clean of the selected row: what goes and how much it frees.
  pub fn ask_clean(&self) -> Option<Window> {
    let all = self.cleans();
    let x = all.iter().find(|x| x.label == self.sel())?;
    if !self.settled() {
      return Some(Window::notice("Cannot clean yet", format!("{MEASURING}.")));
    }

    if x.goes.is_empty() {
      let why = match x.label {
        ALL => "Docker keeps nothing that can go.".into(),
        BUILD => "The build cache is empty.".into(),
        _ => format!("There are no {}.", x.name),
      };

      return Some(Window::notice("Nothing to clean", why));
    }

    // what goes in words, with the names of the first few: nobody reads them all
    let n = x.goes.len();
    let text = match x.label {
      ALL => {
        let goes = x.goes.join(", ").replace("record", "cache record");
        let data = if goes.contains("volume") { ", volumes with their data" } else { "" };
        format!("{goes} will be deleted{data}, freeing {{size}}.")
      }
      BUILD => format!("{} will be deleted, freeing {{size}}.", x.going()),
      _ => {
        let data = if x.label == "Volumes" { " with their data" } else { "" };
        let mut names = x.goes.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
        if n > 3 {
          names += &format!(" and {} more", n - 3);
        }

        let goes = format!("{n} {}", plural(n, x.unit));
        format!("{goes} will be deleted{data}, freeing {{size}}: {names}.")
      }
    };

    let cache = all.iter().find(|x| x.label == BUILD).map_or(0, |x| x.frees);
    let what = What::Clean(x.kinds.clone(), cache);
    let job = Job { what, name: x.name.into(), rows: vec![x.label.into()] };
    let title = format!("Clean {}?", x.label.to_lowercase());
    Some(Window::ask(&title, text, fmt_size(x.frees), "clean", job))
  }

  /// The VM tab's rows under its fields, by their keys: a head, then a row a kind with its
  /// size, what a clean frees and what goes. Before Docker measured the disk, a row says so.
  pub fn clean_rows(&self) -> Vec<(String, Row<'static>)> {
    let head = Style::new().fg(DIM).add_modifier(Modifier::BOLD);
    let cols = |size: Span<'static>, frees: Span<'static>, goes: Span<'static>| {
      let right = |x: Span<'static>| Span::styled(format!("{:>w$}", x.content, w = SIZE), x.style);
      Line::from(vec![right(size), text(GAP), right(frees), text(GAP), goes])
    };

    // a stopped VM's disk is not measured: nothing to say of it
    let mut out = vec![(String::new(), Row::new([Cell::default()]))];
    let all = self.cleans();
    if all.is_empty() && self.vm == Vm::Stopped {
      return vec![];
    }

    if all.is_empty() {
      let row = Row::new([Cell::from(Span::styled("DISK", head)), Cell::from(dim("measuring…"))]);
      out.push((String::new(), row));
      return out;
    }

    let names =
      cols(Span::styled("SIZE", head), Span::styled("FREES", head), Span::styled("CAN GO", head));
    out
      .push((String::new(), Row::new([Cell::from(Span::styled("DISK", head)), Cell::from(names)])));
    out.extend(all.into_iter().map(|x| {
      let n = x.goes.len();
      let goes = match (self.busy.get(x.label), n) {
        (Some(doing), _) => faint(*doing),
        (None, _) if x.label == ALL => Span::default(),
        (None, 0) => dim(DASH),
        (None, _) => text(x.going()),
      };

      let frees = if n == 0 { dim(DASH) } else { text(fmt_size(x.frees)) };
      let line = cols(text(fmt_size(x.size)), frees, goes);
      (x.label.to_string(), Row::new([Cell::from(faint(x.label)), Cell::from(line)]))
    }));

    out
  }
}

#[cfg(test)]
mod tests {
  use std::time::Duration;

  use ratatui::crossterm::event::KeyCode;

  use super::super::Action;
  use super::super::tests::{app, color_of, press, row, said, screen};
  use super::super::widgets::TEXT;
  use super::*;

  /// The keys from the VM tab's top to the disk's first row, under the VM's fields.
  const FIRST: [KeyCode; 5] =
    [KeyCode::Char('G'), KeyCode::Up, KeyCode::Up, KeyCode::Up, KeyCode::Up];

  #[test]
  fn shows_what_takes_the_disk_and_what_can_go() {
    // under the VM's fields, after a blank row
    let mut a = app();
    press(&mut a, &[KeyCode::Char('5')]);
    press(&mut a, &FIRST);
    let rows = screen(&mut a, 100);
    let at = rows.iter().position(|x| x.contains("DISK")).unwrap();
    let want = [
      "",
      " DISK            SIZE   FREES  CAN GO",
      " Containers      124K     16K  3 stopped",
      " Images          295M     11M  2 no container uses",
      " Volumes          89B       –  –",
      " Build cache      12K     12K  5 unused records of docker build",
      " All of these    295M     11M",
    ];
    for (i, x) in want.iter().enumerate() {
      assert_eq!(rows[at - 1 + i].trim_end(), *x);
    }

    assert!(rows[at - 2].starts_with(" Logs "));
    assert!(rows[23].ends_with("── ? | enter clean ──"));
    for (mark, text, want) in [
      ("2 no container uses", "2 no container uses", TEXT),
      ("    89B", "–", DIM),
      ("CAN GO", "CAN GO", DIM),
    ] {
      assert_eq!(color_of(&mut a, mark, text), want, "{mark} {text}");
    }

    // a volume its container left is anonymous and unused: it can go
    a.containers.retain(|x| x.name() != "old");
    row(&screen(&mut a, 100), " Volumes          89B      0B  1 anonymous no container uses");

    // until Docker has measured the disk; Enter on the VM's rows cleans nothing
    a.df = None;
    let rows = screen(&mut a, 100);
    row(&rows, " DISK          measuring…");
    press(&mut a, &[KeyCode::Enter]);
    assert!(a.window.is_none());
  }

  #[test]
  fn a_clean_is_asked_of_what_docker_has_now() {
    use super::super::Msg;
    use super::super::docker::tests::lists;

    let now = std::time::Instant::now();
    let stopped = |a: &App| a.containers.iter().filter(|x| !x.up()).count();

    // the UI let go of Docker a while ago: its lists may be old, Enter only has them read
    let mut a = app();
    a.link.linked = false;
    press(&mut a, &[KeyCode::Char('5')]);
    press(&mut a, &FIRST);
    press(&mut a, &[KeyCode::Enter]);
    assert_eq!(said(&a), "Cannot clean yet Docker is still measuring the disk.");
    a.link.linked = true;
    press(&mut a, &[KeyCode::Esc, KeyCode::Enter]);
    assert_eq!(
      said(&a),
      "Clean containers? 3 containers will be deleted, freeing 16K: made, old, failed."
    );

    // a container stops while the window is open: Enter waits for the disk usage read after
    // it, and the window names it too
    let n = stopped(&a);
    a.containers.iter_mut().find(|x| x.name() == "notes").unwrap().state = "exited".into();
    a.unmeasured = true;
    a.entered = None;
    assert_eq!((stopped(&a), press(&mut a, &[KeyCode::Enter])), (n + 1, Action::None));
    assert!(a.window.is_some() && a.msg == faint(MEASURING));

    // the window named anew keeps the button chosen
    a.unmeasured = false;
    press(&mut a, &[KeyCode::Right]);
    a.take(Msg::Df(Ok(lists().3)), now);
    assert_eq!(a.window.as_ref().map(|x| x.button), Some(1));
    press(&mut a, &[KeyCode::Left]);
    assert_eq!(
      said(&a),
      "Clean containers? 4 containers will be deleted, freeing 20K: made, old, failed and 1 more."
    );
    assert!(matches!(press(&mut a, &[KeyCode::Enter]), Action::Job(_)));

    // with nothing left to clean it says so
    press(&mut a, &[KeyCode::Enter]);
    a.containers.clear();
    a.take(Msg::Df(Ok(lists().3)), now);
    assert_eq!(said(&a), "Nothing to clean There are no stopped containers.");
    a.entered = None;
    assert_eq!(press(&mut a, &[KeyCode::Enter]), Action::None);
    assert!(a.window.is_none());
  }

  #[test]
  fn a_double_click_cleans_nothing() {
    use ratatui::crossterm::event::{MouseButton, MouseEventKind};
    use ratatui::layout::{Position, Rect};

    use super::super::tests::click;

    // a click on the selected row opens the window
    let left = MouseEventKind::Down(MouseButton::Left);
    let mut a = app();
    press(&mut a, &[KeyCode::Char('5'), KeyCode::Char('G')]);
    let rows = screen(&mut a, 100);
    let at =
      Position::new(30, rows.iter().position(|x| x.contains("All of these")).unwrap() as u16);
    assert_eq!(a.sel(), "All of these");
    assert_eq!(click(&mut a, left, at), Action::None);
    assert!(said(&a).starts_with("Clean all of these?"));

    // were its first button to come up under the pointer, one more click there is no answer
    screen(&mut a, 100);
    let yes = a.hits.answers[0];
    a.hits.answers[0] = Rect::new(at.x, at.y, 1, 1);
    assert_eq!(click(&mut a, left, at), Action::None);
    assert!(a.window.is_some());

    // a click on the button where it is cleans
    screen(&mut a, 100);
    assert!(matches!(click(&mut a, left, Position::new(yes.x + 1, yes.y)), Action::Job(_)));
  }

  #[test]
  fn cleans_after_a_confirmation() {
    let mut a = app();
    press(&mut a, &[KeyCode::Char('5'), KeyCode::Char('G'), KeyCode::Up, KeyCode::Enter]);
    assert_eq!(
      said(&a),
      "Clean build cache? 5 unused records of docker build will be deleted, freeing 12K."
    );
    let rows = screen(&mut a, 100);
    for x in ["╭─ Clean build cache? ─", "[ Clean ]   [ No ]"] {
      row(&rows, x);
    }

    assert!(!rows.concat().contains("undone"));
    assert_eq!(press(&mut a, &[KeyCode::Esc]), Action::None);
    let job = |a: &mut App, keys: &[KeyCode]| match press(a, keys) {
      Action::Job(x) => (x.what, x.name, x.rows),
      x => panic!("{x:?}"),
    };

    // Enter asks; the same Enter held answers nothing, a next one on the first button cleans
    press(&mut a, &FIRST);
    press(&mut a, &[KeyCode::Enter]);
    row(&screen(&mut a, 100), "╭─ Clean containers? ─");
    assert_eq!(press(&mut a, &[KeyCode::Enter]), Action::None);
    assert!(a.window.is_some());

    // held longer, each repeat holds the window again
    for _ in 0..3 {
      a.entered = a.entered.map(|t| t - Duration::from_millis(400));
      assert_eq!(press(&mut a, &[KeyCode::Enter]), Action::None);
    }

    a.entered = None;
    let (what, name, on) = job(&mut a, &[KeyCode::Enter]);
    assert_eq!(
      (what, name.as_str(), on),
      (
        What::Clean(vec![Prune::Containers], 12_288),
        "stopped containers",
        vec!["Containers".into()]
      )
    );

    // `d` too
    press(&mut a, &[KeyCode::Down, KeyCode::Char('в')]);
    assert_eq!(
      said(&a),
      "Clean images? 2 images will be deleted, freeing 11M: demo/built:1, busybox:musl."
    );
    assert_eq!(job(&mut a, &[KeyCode::Enter]).0, What::Clean(vec![Prune::Images], 12_288));

    // nothing to clean: said, not asked
    press(&mut a, &[KeyCode::Down, KeyCode::Enter]);
    assert_eq!(said(&a), "Nothing to clean There are no anonymous volumes.");
    row(&screen(&mut a, 100), "[ OK ]");

    // all at once: the containers first, so what only they used goes too
    press(&mut a, &[KeyCode::Esc, KeyCode::Char('G'), KeyCode::Enter]);
    assert_eq!(
      said(&a),
      "Clean all of these? 3 containers, 2 images, 1 volume, 5 cache records will be deleted, \
       volumes with their data, freeing 11M."
    );

    a.entered = None;
    let (what, name, _) = job(&mut a, &[KeyCode::Enter]);
    let all = vec![Prune::Containers, Prune::Images, Prune::Volumes, Prune::Build];
    assert_eq!((what, name.as_str()), (What::Clean(all, 12_288), "all of these"));

    // a named volume never goes from here
    a.containers.clear();
    let rows = a.cleans();
    assert_eq!((rows[2].goes.len(), rows[4].goes.len()), (1, 3));
    assert!(!rows[2].goes.concat().contains("backups") && rows[1].goes.len() == 5);

    // more than 3 are named by the first 3
    press(&mut a, &FIRST);
    press(&mut a, &[KeyCode::Down, KeyCode::Enter]);
    assert_eq!(
      said(&a),
      "Clean images? 5 images will be deleted, freeing 282M: demo/built:1, nginx:alpine, \
       redis:alpine and 2 more."
    );
    press(&mut a, &[KeyCode::Esc, KeyCode::Char('G')]);

    // nothing at all
    let df = a.df.as_mut().unwrap();
    (df.build_cache, df.images, df.volumes, df.containers) = (vec![], vec![], vec![], vec![]);
    press(&mut a, &[KeyCode::Enter]);
    assert_eq!(said(&a), "Nothing to clean Docker keeps nothing that can go.");
  }
}
