// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! The Images tab: a row a tag, with its size, age and how many containers use the image.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, Row};

use super::theme::{DASH, dim, faint, text};
use super::widgets::{fmt_age, fmt_size};
use super::{App, Confirm, Job, NAME, Sort, What};

/// Cells of USED, AGE and SIZE, each with room for the mark of its order.
const WIDTHS: [u16; 3] = [4, 5, 6];
/// What an image without a tag is called.
const NONE: &str = "<none>";

/// A row of the tab: a tag of an image, or an image without one.
pub struct Tag {
  /// The tag, or the image's id.
  pub key: String,
  /// What removes it, and what `c` copies: the tag, or the id.
  pub target: String,
  /// The image's id, short.
  id: String,
  tagged: bool,
  size: u64,
  created: i64,
  /// The containers of the image, by name.
  used: Vec<String>,
  /// The image's other tags.
  others: Vec<String>,
}

impl App {
  /// The rows in the chosen order: by size the biggest first, by age the newest.
  pub fn image_rows(&self) -> Vec<Tag> {
    let mut out = Vec::new();
    for x in &self.images {
      let of = self.containers.iter().filter(|c| c.image_id == x.id);
      let used: Vec<String> = of.map(|c| c.name().to_string()).collect();
      let row = |key: &str, tagged: bool| Tag {
        key: key.into(),
        target: key.into(),
        id: x.short().into(),
        tagged,
        size: x.size.max(0) as u64,
        created: x.created,
        used: used.clone(),
        others: x.tags().filter(|t| *t != key).map(String::from).collect(),
      };

      match x.tags().next() {
        Some(_) => out.extend(x.tags().map(|t| row(t, true))),
        None => out.push(row(&x.id, false)),
      }
    }

    let name = |x: &Tag| (!x.tagged, x.key.to_lowercase());
    match self.sort {
      Sort::Size => out.sort_by(|a, b| b.size.cmp(&a.size).then_with(|| name(a).cmp(&name(b)))),
      Sort::Name => out.sort_by_cached_key(name),
      Sort::Age => {
        out.sort_by(|a, b| b.created.cmp(&a.created).then_with(|| name(a).cmp(&name(b))))
      }
    }

    out
  }

  /// The dialog before an image goes; one a container uses says which instead.
  pub fn ask_image(&self) -> Result<Confirm, Span<'static>> {
    let all = self.image_rows();
    let x = all.iter().find(|x| x.key == self.sel()).ok_or_else(Span::default)?;
    let name = if x.tagged { x.key.clone() } else { format!("{NONE} {}", x.id) };
    if let Some(first) = x.used.first() {
      let more = match x.used.len() - 1 {
        0 => String::new(),
        n => format!(" and {n} more"),
      };

      return Err(faint(format!("{name} is used by {first}{more}: delete the container first")));
    }

    let (what, note) = match x.others.first() {
      Some(other) => (format!("A tag of image {}", x.id), format!("The image stays as {other}")),
      None => (format!("Image {}", x.id), String::new()),
    };

    let rows = vec![x.key.clone()];
    let job = Job { what: What::RemoveImage(x.target.clone()), name: name.clone(), rows };
    Ok(Confirm { ask: "Remove", name, size: fmt_size(x.size), what, note, yes: "Delete", job })
  }

  pub fn draw_images(&mut self, f: &mut Frame, inner: Rect) {
    let now = self.at;
    let age = WIDTHS.iter().map(|w| w + 1).sum::<u16>() + NAME <= inner.width;
    let only = |cells: [Cell<'static>; 4]| -> Vec<Cell<'static>> {
      cells.into_iter().enumerate().filter(|x| age || x.0 != 1).map(|x| x.1).collect()
    };

    let sort = self.sort;
    let header = only([
      Cell::from(Line::from(sort.head(None, "USED")).right_aligned()),
      Cell::from(Line::from(sort.head(Some(Sort::Age), "AGE")).right_aligned()),
      Cell::from(Line::from(sort.head(Some(Sort::Size), "SIZE")).right_aligned()),
      Cell::from(sort.head(Some(Sort::Name), "NAME")),
    ]);

    let rows = self.image_rows().into_iter().map(|x| {
      let used = match x.used.len() {
        0 => dim(DASH),
        n => text(n.to_string()),
      };

      let name = match (self.busy.get(&x.key), x.tagged) {
        (Some(doing), _) => vec![text(x.key.clone()), faint(format!("  {doing}"))],
        (None, true) => vec![text(x.key.clone())],
        (None, false) => vec![dim(format!("{NONE}  {}", x.id))],
      };

      Row::new(only([
        Cell::from(Line::from(used).right_aligned()),
        Cell::from(Line::from(dim(fmt_age(x.created, now))).right_aligned()),
        Cell::from(Line::from(text(fmt_size(x.size))).right_aligned()),
        Cell::from(Line::from(name)),
      ]))
    });

    let rows: Vec<Row> = rows.collect();
    let widths: Vec<u16> =
      WIDTHS.into_iter().enumerate().filter(|x| age || x.0 != 1).map(|x| x.1).collect();
    let cols = self.draw_rows(f, inner, &widths, header, rows);
    let sorts = [None, Some(Sort::Age), Some(Sort::Size), Some(Sort::Name)];
    let sorts = sorts.into_iter().enumerate().filter(|x| age || x.0 != 1).map(|x| x.1);
    self.hits.heads = sorts.zip(cols).filter_map(|(x, r)| Some((x?, r))).collect();
  }
}

#[cfg(test)]
mod tests {
  use ratatui::crossterm::event::{KeyCode, MouseButton, MouseEventKind};
  use ratatui::layout::Position;

  use super::super::docker::Image;
  use super::super::tests::{app, click, color_of, press, row, screen};
  use super::super::theme::{DIM, TEXT};
  use super::super::{Action, Tab};
  use super::*;

  fn names(a: &App) -> Vec<String> {
    a.image_rows().into_iter().map(|x| x.key).collect()
  }

  /// The app on the Images tab, with an image no tag names.
  fn images() -> App {
    let mut a = app();
    let id = format!("sha256:{}", "0123456789abcdef".repeat(4));
    a.images.push(Image { id, created: a.at - 400 * 86_400, size: 50 << 20, ..Image::default() });
    press(&mut a, &[KeyCode::Char('2')]);
    a
  }

  #[test]
  fn lists_a_row_a_tag() {
    let mut a = images();
    assert_eq!(a.tab, Tab::Images);
    let rows = screen(&mut a, 100);
    assert_eq!(rows[1].trim_end(), " USED   AGE SIZE ↓ NAME");
    let want = [
      "    1    6d   173M redis:alpine",
      "    1    5d    98M nginx:alpine",
      "    –  13mo    50M <none>  0123456789ab",
      "    –   now    21M demo/built:1",
      "    –   now    21M demo/built:latest",
      "    9   11d    13M alpine:latest",
      "    –   7mo     3M busybox:musl",
    ];
    for (i, x) in want.iter().enumerate() {
      assert_eq!(rows[2 + i].trim_end(), *x);
    }

    // an image no tag names is dim, as what no container uses and the ages
    press(&mut a, &[KeyCode::Char('G')]);
    for (mark, text, want) in [
      ("0123456789ab", "<none>", DIM),
      ("0123456789ab", "–", DIM),
      ("redis:alpine", "6d", DIM),
      ("redis:alpine", "redis", TEXT),
      ("redis:alpine", "173M", TEXT),
      ("SIZE ↓", "SIZE ↓", TEXT),
      ("SIZE ↓", "USED", DIM),
    ] {
      assert_eq!(color_of(&mut a, mark, text), want, "{mark} {text}");
    }

    // narrow, the age gives way
    assert_eq!(screen(&mut a, 50)[1].trim_end(), " USED   AGE SIZE ↓ NAME");
    assert_eq!(screen(&mut a, 49)[1].trim_end(), " USED SIZE ↓ NAME");
    assert_eq!(screen(&mut a, 49)[2].trim_end(), "    1   173M redis:alpine");
  }

  #[test]
  fn sorts_by_size_name_and_age() {
    let mut a = images();
    let by_size = names(&a);
    assert_eq!(by_size[..2], ["redis:alpine", "nginx:alpine"]);
    press(&mut a, &[KeyCode::Char('s')]);
    let by_name = [
      "alpine:latest",
      "busybox:musl",
      "demo/built:1",
      "demo/built:latest",
      "nginx:alpine",
      "redis:alpine",
    ];
    assert_eq!(
      (a.sort, &names(&a)[..6], names(&a)[6].len()),
      (Sort::Name, &by_name.map(String::from)[..], 71)
    );
    assert_eq!(screen(&mut a, 100)[1].trim_end(), " USED   AGE   SIZE NAME ↑");
    press(&mut a, &[KeyCode::Char('ы')]);
    assert_eq!(
      (a.sort, names(&a)[0].as_str(), names(&a)[5].as_str()),
      (Sort::Age, "demo/built:1", "busybox:musl")
    );
    assert_eq!(screen(&mut a, 100)[1].trim_end(), " USED AGE ↑   SIZE NAME");
    press(&mut a, &[KeyCode::Char('s')]);
    assert_eq!((a.sort, names(&a)), (Sort::Size, by_size.clone()));

    // a click on a header sorts by it; USED is no order
    let left = MouseEventKind::Down(MouseButton::Left);
    screen(&mut a, 100);
    for (x, want) in
      [(22, Sort::Name), (8, Sort::Age), (3, Sort::Age), (15, Sort::Size), (40, Sort::Name)]
    {
      click(&mut a, left, Position::new(x, 1));
      assert_eq!(a.sort, want, "{x}");
      screen(&mut a, 100);
    }

    // the order is of the Volumes tab too; the other tabs have none
    press(&mut a, &[KeyCode::Char('3')]);
    assert_eq!(screen(&mut a, 100)[1].trim_end(), "   AGE   SIZE NAME ↑");
    press(
      &mut a,
      &[KeyCode::Char('1'), KeyCode::Char('s'), KeyCode::Char('4'), KeyCode::Char('s')],
    );
    assert_eq!(a.sort, Sort::Name);
  }

  #[test]
  fn deletes_a_tag_no_container_uses() {
    let mut a = images();

    // in use, it says by which container, and asks nothing
    press(&mut a, &[KeyCode::Char('d')]);
    assert!(a.confirm.is_none());
    assert_eq!(a.msg, faint("redis:alpine is used by shop-db-1: delete the container first"));
    press(&mut a, &[KeyCode::Char('s'), KeyCode::Char('g'), KeyCode::Char('d')]);
    assert_eq!(
      a.msg,
      faint("alpine:latest is used by made and 8 more: delete the container first")
    );

    // one of two tags: the image stays
    press(&mut a, &[KeyCode::Down, KeyCode::Down, KeyCode::Char('d')]);
    let rows = screen(&mut a, 100);
    for x in [
      "╭─ Remove demo/built:1? ─",
      " 21M ─╮",
      "│  A tag of image 508cddbb8ee2 ",
      "│  The image stays as demo/built:latest ",
      "[ Delete ]   [ No ]",
    ] {
      row(&rows, x);
    }

    let Action::Job(job) = press(&mut a, &[KeyCode::Enter]) else { panic!() };
    assert_eq!(
      (job.what, job.name.as_str()),
      (What::RemoveImage("demo/built:1".into()), "demo/built:1")
    );
    assert_eq!(job.rows, ["demo/built:1"]);

    // its only tag, or none: the image goes, by its tag or its id
    press(&mut a, &[KeyCode::Up, KeyCode::Char('d')]);
    row(&screen(&mut a, 100), "│  Image 85e6d0ef3fa6 ");
    assert_eq!(
      press(&mut a, &[KeyCode::Char('n'), KeyCode::Char('G'), KeyCode::Char('c')]),
      Action::Copy(names(&a)[6].clone())
    );
    press(&mut a, &[KeyCode::Char('d')]);
    row(&screen(&mut a, 100), "╭─ Remove <none> 0123456789ab? ─");
    let Action::Job(job) = press(&mut a, &[KeyCode::Char('y')]) else { panic!() };
    assert_eq!(job.what, What::RemoveImage(format!("sha256:{}", "0123456789abcdef".repeat(4))));
    assert_eq!(job.name, "<none> 0123456789ab");

    // while it goes its row says so; the keys of containers do nothing here
    a.busy.insert("busybox:musl".into(), "deleting…");
    row(&screen(&mut a, 100), "busybox:musl  deleting…");
    press(&mut a, &[KeyCode::Char('g'), KeyCode::Down, KeyCode::Char('d')]);
    assert!(a.confirm.is_none());
    for key in [' ', 'r', 'i', 'e', 'o', 'x'] {
      assert_eq!(
        press(&mut a, &[KeyCode::Char(key), KeyCode::Enter, KeyCode::Right]),
        Action::None,
        "{key}"
      );
      assert!(a.logs.is_none() && !a.panel);
    }
  }
}
