// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! The Cleanup tab: what takes the VM's disk and what can go, a row a kind, cleaned after a
//! confirmation; the VM's disk file above them.

use std::collections::HashSet;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, Row};

use super::docker::{Container, Prune};
use super::theme::{DASH, DIM, dim, faint, text};
use super::widgets::{fmt_size, plural};
use super::{App, Confirm, Job, What};

/// Cells of SIZE and FREES.
const WIDTHS: [u16; 2] = [6, 6];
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
  frees: u64,
  /// What goes, by name; none: nothing to clean.
  goes: Vec<String>,
  /// What those are, after their number: `stopped`, `no container uses`.
  which: &'static str,
  /// What one of them is called.
  unit: &'static str,
  kinds: Vec<Prune>,
}

impl Clean {
  /// What goes, as its row says it: `2 stopped`, `3 records no build uses`.
  fn going(&self) -> String {
    let n = self.goes.len();
    match self.label {
      "Build cache" => format!("{n} {} {}", plural(n, self.unit), self.which),
      _ => format!("{n} {}", self.which),
    }
  }
}

impl App {
  /// The rows: the build cache, the containers, the images, the volumes, then all at once.
  pub fn cleans(&self) -> Vec<Clean> {
    let Some(df) = &self.df else { return vec![] };
    let size = |x: i64| x.max(0) as u64;
    let short = |x: &str| x[..x.len().min(12)].to_string();

    // as `docker system df`: a record shared with an image counts as the image's
    let own = || df.build_cache.iter().filter(|x| !x.shared);
    let idle = df.build_cache.iter().filter(|x| !x.in_use).count();
    let build = Clean {
      label: "Build cache",
      name: "the build cache",
      size: own().map(|x| size(x.size)).sum(),
      frees: own().filter(|x| !x.in_use).map(|x| size(x.size)).sum(),
      goes: vec![String::new(); idle],
      which: "no build uses",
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

    vec![build, containers, images(&|_| true), volumes(&|_| true), all]
  }

  /// The dialog before a clean: what goes and how much it frees.
  pub fn ask_clean(&self) -> Result<Confirm, Span<'static>> {
    if self.df.is_none() || !self.settled() {
      return Err(faint(MEASURING));
    }

    let all = self.cleans();
    let x = all.iter().find(|x| x.label == self.sel()).ok_or_else(Span::default)?;
    if x.goes.is_empty() {
      return Err(faint(format!("Nothing to clean: no {}", x.name.trim_start_matches("the "))));
    }

    let n = x.goes.len();
    let goes = match x.label {
      ALL => x.goes.join(", ").replace("record", "cache record"),
      "Build cache" => x.going(),
      _ => format!("{n} {}: {}", plural(n, x.unit), x.goes.join(", ")),
    };

    let note = match x.label {
      "Volumes" => "Their data goes with them",
      ALL if goes.contains("volume") => "Volumes go with their data",
      _ => "",
    };

    let what = What::Clean(x.kinds.clone(), all[0].frees);
    let job = Job { what, name: x.name.into(), rows: vec![x.label.into()] };
    let size = format!("frees {}", fmt_size(x.frees));
    Ok(Confirm {
      ask: "Clean",
      name: x.name.into(),
      size,
      what: goes,
      note: note.into(),
      yes: "Clean",
      job,
    })
  }

  pub fn draw_cleanup(&mut self, f: &mut Frame, inner: Rect) {
    // above the rows: the disk's file on the Mac, which only grows, of the most it grows to
    let disk = vec![
      faint("VM disk  "),
      text(fmt_size(self.info.used)),
      dim(format!(" on the Mac of {}G at most", self.info.conf.disk)),
    ];
    f.render_widget(Line::from(disk), Rect { height: 1.min(inner.height), ..inner });

    let head =
      |name: &'static str| Span::styled(name, Style::new().fg(DIM).add_modifier(Modifier::BOLD));
    let header = vec![
      Cell::from(Line::from(head("SIZE")).right_aligned()),
      Cell::from(Line::from(head("FREES")).right_aligned()),
      Cell::from(head("WHAT")),
    ];

    let rows = self.cleans().into_iter().map(|x| {
      let n = x.goes.len();
      let tail = match (self.busy.get(x.label), n) {
        (Some(doing), _) => faint(format!("  {doing}")),
        (None, 0) => dim("  nothing to clean"),
        (None, _) if x.label == ALL => Span::default(),
        (None, _) => dim(format!("  {}", x.going())),
      };

      let frees = if n == 0 { dim(DASH) } else { text(fmt_size(x.frees)) };
      Row::new(vec![
        Cell::from(Line::from(text(fmt_size(x.size))).right_aligned()),
        Cell::from(Line::from(frees).right_aligned()),
        Cell::from(Line::from(vec![text(x.label), tail])),
      ])
    });

    let rows: Vec<Row> = rows.collect();
    if rows.is_empty() {
      let mid = Rect { y: inner.y + inner.height / 2, height: 1.min(inner.height), ..inner };
      f.render_widget(Line::from(dim("measuring the disk…")).centered(), mid);
      return;
    }

    let below = Rect { y: inner.y + 2, height: inner.height.saturating_sub(2), ..inner };
    self.draw_rows(f, below, &WIDTHS, header, rows);
  }
}

#[cfg(test)]
mod tests {
  use ratatui::crossterm::event::KeyCode;

  use super::super::Action;
  use super::super::tests::{app, color_of, press, row, screen};
  use super::super::theme::TEXT;
  use super::*;

  #[test]
  fn shows_what_takes_the_disk_and_what_can_go() {
    let mut a = app();
    press(&mut a, &[KeyCode::Char('4')]);
    let rows = screen(&mut a, 100);
    let want = [
      " VM disk  3.2G on the Mac of 64G at most",
      "",
      "   SIZE  FREES WHAT",
      "    12K    12K Build cache  5 records no build uses",
      "   124K    16K Containers  3 stopped",
      "   295M    11M Images  2 no container uses",
      "    89B      – Volumes  nothing to clean",
      "   295M    11M All of these",
    ];
    for (i, x) in want.iter().enumerate() {
      assert_eq!(rows[1 + i].trim_end(), *x);
    }

    assert!(rows[23].ends_with("── ? | quit | d clean ──"));
    for (mark, text, want) in [
      ("VM disk", "3.2G", TEXT),
      ("VM disk", "on the Mac", DIM),
      ("Containers  3", "3 stopped", DIM),
      ("nothing to clean", "–", DIM),
    ] {
      assert_eq!(color_of(&mut a, mark, text), want, "{mark} {text}");
    }

    // a volume its container left is anonymous and unused: it can go
    a.containers.retain(|x| x.name() != "old");
    row(&screen(&mut a, 100), "    89B     0B Volumes  1 anonymous no container uses");

    // until Docker has measured the disk
    a.df = None;
    let rows = screen(&mut a, 100);
    assert!(rows[1].starts_with(" VM disk  3.2G") && rows.concat().contains("measuring the disk…"));
    press(&mut a, &[KeyCode::Char('d')]);
    assert!(a.confirm.is_none() && a.msg == faint(MEASURING));
  }

  #[test]
  fn a_clean_is_asked_of_what_docker_has_now() {
    use super::super::Msg;
    use super::super::docker::tests::lists;

    let now = std::time::Instant::now();
    let stopped = |a: &App| a.containers.iter().filter(|x| !x.up()).count();
    let said = |a: &App| a.confirm.as_ref().map(|x| x.what.clone()).unwrap_or_default();

    // the UI let go of Docker a while ago: its lists may be old, `d` only has them read
    let mut a = app();
    a.link.linked = false;
    press(&mut a, &[KeyCode::Char('4'), KeyCode::Down, KeyCode::Char('d')]);
    assert!(a.confirm.is_none() && a.msg == faint(MEASURING));
    a.link.linked = true;
    press(&mut a, &[KeyCode::Char('d')]);
    assert_eq!(said(&a), "3 containers: made, old, failed");

    // a container stops while the dialog is open: yes waits for the disk usage read after it,
    // and the dialog names it too
    let n = stopped(&a);
    a.containers.iter_mut().find(|x| x.name() == "notes").unwrap().state = "exited".into();
    a.unmeasured = true;
    assert_eq!((stopped(&a), press(&mut a, &[KeyCode::Char('y')])), (n + 1, Action::None));
    assert!(a.confirm.is_some() && a.msg == faint(MEASURING));
    a.unmeasured = false;
    a.take(Msg::Df(Ok(lists().3)), now);
    assert_eq!(said(&a), "4 containers: made, old, failed, notes");
    assert!(matches!(press(&mut a, &[KeyCode::Char('y')]), Action::Job(_)));

    // with nothing left to clean it closes
    press(&mut a, &[KeyCode::Char('d')]);
    a.containers.clear();
    a.take(Msg::Df(Ok(lists().3)), now);
    assert!(a.confirm.is_none() && a.msg == faint("Nothing to clean: no stopped containers"));
  }

  #[test]
  fn a_double_click_cleans_nothing() {
    use ratatui::crossterm::event::{MouseButton, MouseEventKind};
    use ratatui::layout::Position;

    use super::super::tests::{click, screen_of};

    // on a low terminal the dialog comes up over the rows, its Clean under the pointer
    let left = MouseEventKind::Down(MouseButton::Left);
    let mut a = app();
    press(&mut a, &[KeyCode::Char('4'), KeyCode::Char('G'), KeyCode::Char('d')]);
    screen_of(&mut a, 100, 13);
    let yes = a.hits.buttons[0].as_position();
    press(&mut a, &[KeyCode::Char('n')]);
    screen_of(&mut a, 100, 13);
    assert!(a.hits.rows.contains(yes), "{yes:?} {:?}", a.hits.rows);

    // a click on the selected row opens the dialog; one more there is no answer
    assert_eq!(a.sel(), "All of these");
    for _ in 0..2 {
      assert_eq!(click(&mut a, left, yes), Action::None);
      screen_of(&mut a, 100, 13);
      assert!(a.confirm.as_ref().is_some_and(|x| x.name == "all of these"));
    }

    // a click beside it on the button is one
    assert!(matches!(click(&mut a, left, Position::new(yes.x + 1, yes.y)), Action::Job(_)));
  }

  #[test]
  fn cleans_after_a_confirmation() {
    let mut a = app();
    press(&mut a, &[KeyCode::Char('4'), KeyCode::Char('d')]);
    let rows = screen(&mut a, 100);
    for x in [
      "╭─ Clean the build cache? ─",
      " frees 12K ─╮",
      "│  5 records no build uses ",
      "│  This cannot be undone ",
      "[ Clean ]   [ No ]",
    ] {
      row(&rows, x);
    }

    assert_eq!(press(&mut a, &[KeyCode::Char('n')]), Action::None);
    let job = |a: &mut App, keys: &[KeyCode]| match press(a, keys) {
      Action::Job(x) => (x.what, x.name, x.rows),
      x => panic!("{x:?}"),
    };

    // Enter opens it too, on No: held or hit twice, the key that opened it cleans nothing
    press(&mut a, &[KeyCode::Down, KeyCode::Enter]);
    let rows = screen(&mut a, 100);
    row(&rows, "╭─ Clean stopped containers? ─");
    row(&rows, " frees 16K ─╮");
    row(&rows, "│  3 containers: made, old, failed ");
    assert_eq!(press(&mut a, &[KeyCode::Enter]), Action::None);
    assert!(a.confirm.is_none());
    let (what, name, on) = job(&mut a, &[KeyCode::Enter, KeyCode::Left, KeyCode::Enter]);
    assert_eq!(
      (what, name.as_str(), on),
      (
        What::Clean(vec![Prune::Containers], 12_288),
        "stopped containers",
        vec!["Containers".into()]
      )
    );

    press(&mut a, &[KeyCode::Down, KeyCode::Char('в')]);
    let rows = screen(&mut a, 100);
    row(&rows, "╭─ Clean unused images? ─");
    row(&rows, "│  2 images: demo/built:1, busybox:musl ");
    assert_eq!(job(&mut a, &[KeyCode::Char('y')]).0, What::Clean(vec![Prune::Images], 12_288));

    // nothing to clean: said, not asked
    press(&mut a, &[KeyCode::Down, KeyCode::Char('d')]);
    assert!(a.confirm.is_none() && a.msg == faint("Nothing to clean: no anonymous volumes"));

    // all at once: the containers first, so what only they used goes too
    press(&mut a, &[KeyCode::Char('G'), KeyCode::Right]);
    let rows = screen(&mut a, 100);
    for x in [
      "╭─ Clean all of these? ─",
      " frees 11M ─╮",
      "│  3 containers, 2 images, 1 volume, 5 cache records ",
      "│  Volumes go with their data ",
    ] {
      row(&rows, x);
    }

    let (what, name, _) = job(&mut a, &[KeyCode::Char('y')]);
    let all = vec![Prune::Containers, Prune::Images, Prune::Volumes, Prune::Build];
    assert_eq!((what, name.as_str()), (What::Clean(all, 12_288), "all of these"));

    // a named volume never goes from here
    a.containers.clear();
    let rows = a.cleans();
    assert_eq!((rows[3].goes.len(), rows[4].goes.len()), (1, 3));
    assert!(!rows[3].goes.concat().contains("backups") && rows[2].goes.len() == 5);

    // nothing at all
    let df = a.df.as_mut().unwrap();
    (df.build_cache, df.images, df.volumes, df.containers) = (vec![], vec![], vec![], vec![]);
    press(&mut a, &[KeyCode::Char('d')]);
    assert!(a.confirm.is_none() && a.msg == faint("Nothing to clean: no all of these"));
  }
}
