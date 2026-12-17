// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! The Images tab: a row a tag, with its size, age and the containers that use the image; Enter
//! opens the image's page.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::widgets::{Cell, Row};

use super::widgets::{DASH, GAP, dim, faint, fmt_age, fmt_size, several, shorten_end, text};
use super::{App, Job, Sort, Tab, What, Window};

/// Cells of AGE and SIZE, each with room for the mark of its order.
pub const AGE: u16 = 5;
pub const SIZE: u16 = 6;
/// The most cells of a name: a longer one ends in `…`.
pub const LONG: u16 = 48;
/// The cells USED BY needs to show; last, it takes what is left.
pub const USED: u16 = 9;
/// What an image without a tag is called.
const NONE: &str = "<none>";

/// A row of the tab: a tag of an image, or an image without one.
pub struct Tag {
  /// The tag, or the image's id.
  pub key: String,
  /// What removes it, and what `c` copies: the tag, or the id.
  pub target: String,
  /// The image's id, short, and in full.
  id: String,
  image: String,
  tagged: bool,
  size: u64,
  created: i64,
  /// The containers of the image, by name.
  pub used: Vec<String>,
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
        image: x.id.clone(),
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

    out.retain(|x| self.finds(Tab::Images, &[&x.key, &x.id]));
    let name = |x: &Tag| (!x.tagged, x.key.to_lowercase());
    let (by, rev) = self.chosen.orders[Tab::Images as usize];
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

  /// The selected row's image: its id, and what the row calls it, its tag or its short id.
  pub fn picked_image(&self) -> Option<(String, String)> {
    let x = self.image_rows().into_iter().find(|x| x.key == self.sel())?;
    Some((x.image, if x.tagged { x.key } else { x.id }))
  }

  /// The window before an image goes; one a container uses says which instead.
  pub fn ask_image(&self) -> Option<Window> {
    let all = self.image_rows();
    let x = all.iter().find(|x| x.key == self.sel())?;
    let name = if x.tagged { x.key.clone() } else { format!("{NONE} {}", x.id) };
    if !x.used.is_empty() {
      return Some(Window::notice("Cannot delete", in_use(&name, &x.used)));
    }

    let text = match x.others.first() {
      Some(other) => format!("Only the tag {name} will be deleted: the image stays as {other}."),
      None => format!("{name} will be deleted, freeing {{size}}."),
    };

    let rows = vec![x.key.clone()];
    let job = Job { what: What::RemoveImage(x.target.clone()), name: name.clone(), rows };
    Some(Window::ask("Delete image?", text, fmt_size(x.size), "delete", job))
  }

  pub fn draw_images(&mut self, f: &mut Frame, inner: Rect) {
    let now = self.at;
    let all = self.image_rows();
    let label = |x: &Tag| if x.tagged { x.key.clone() } else { format!("{NONE}  {}", x.id) };
    let w_name = all.iter().map(|x| label(x).chars().count()).max().unwrap_or(0) as u16;
    let w_name = w_name.clamp(6, LONG);

    // narrow, the age gives way first, then what uses the image; the name always shows
    let used = SIZE + w_name + USED + 2 * GAP <= inner.width;
    let age = used && AGE + SIZE + w_name + USED + 3 * GAP <= inner.width;
    let shown = [age, true, true, used];
    let only = |cells: [Cell<'static>; 4]| -> Vec<Cell<'static>> {
      cells.into_iter().zip(shown).filter(|x| x.1).map(|x| x.0).collect()
    };

    let mut widths: Vec<u16> =
      [AGE, SIZE, w_name, USED].into_iter().zip(shown).filter(|x| x.1).map(|x| x.0).collect();
    widths.pop();
    let room = usize::from(inner.width.saturating_sub(widths.iter().map(|w| w + GAP).sum()));

    let (sort, rev) = self.chosen.orders[Tab::Images as usize];
    let header = only([
      Cell::from(Line::from(sort.head(rev, Some(Sort::Age), "AGE")).right_aligned()),
      Cell::from(Line::from(sort.head(rev, Some(Sort::Size), "SIZE")).right_aligned()),
      Cell::from(sort.head(rev, Some(Sort::Name), "NAME")),
      Cell::from(sort.head(rev, Some(Sort::Used), "USED BY")),
    ]);

    let rows = all.into_iter().map(|x| {
      let name = shorten_end(&label(&x), usize::from(w_name));
      let by = match (self.busy.get(&x.key), x.used.is_empty()) {
        (Some(doing), _) => faint(*doing),
        (None, true) => dim(DASH),
        (None, false) => text(several(&x.used, ", ", room)),
      };

      Row::new(only([
        Cell::from(Line::from(text(fmt_age(x.created, now))).right_aligned()),
        Cell::from(Line::from(text(fmt_size(x.size))).right_aligned()),
        Cell::from(if x.tagged { text(name) } else { dim(name) }),
        Cell::from(by),
      ]))
    });

    let rows: Vec<Row> = rows.collect();
    let cols = self.draw_rows(f, inner, &widths, header, rows);
    let sorts = [Sort::Age, Sort::Size, Sort::Name, Sort::Used];
    let sorts = sorts.into_iter().zip(shown).filter(|x| x.1).map(|x| x.0);
    self.hits.heads = sorts.zip(cols).collect();
  }
}

/// What a window says of an image or a volume that the containers `used` keep.
pub fn in_use(name: &str, used: &[String]) -> String {
  let it = if used.len() == 1 { "it" } else { "them" };
  format!("{name} is used by {}. Delete {it} first.", used.join(", "))
}

#[cfg(test)]
mod tests {
  use ratatui::crossterm::event::{KeyCode, MouseButton, MouseEventKind};
  use ratatui::layout::Position;

  use super::super::docker::Image;
  use super::super::tests::{app, click, color_of, press, row, said, screen};
  use super::super::widgets::{DIM, TEXT};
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
    press(&mut a, &[KeyCode::Char('3')]);
    a
  }

  #[test]
  fn lists_a_row_a_tag() {
    let mut a = images();
    assert_eq!(a.tab, Tab::Images);
    let rows = screen(&mut a, 100);
    let want = [
      "   AGE  SIZE ↓  NAME                  USED BY",
      "    6d    173M  redis:alpine          shop-db-1",
      "    5d     98M  nginx:alpine          shop-web-1",
      "  13mo     50M  <none>  0123456789ab  –",
      "   now     21M  demo/built:1          –",
      "   now     21M  demo/built:latest     –",
      "   11d     13M  alpine:latest         made, frozen, loop, sick, healthy, old, failed, notes +1",
      "   7mo      3M  busybox:musl          –",
    ];
    for (i, x) in want.iter().enumerate() {
      assert_eq!(rows[2 + i].trim_end(), *x);
    }

    // an image no tag names is dim, as a dash for no container
    press(&mut a, &[KeyCode::Char('G')]);
    for (mark, text, want) in [
      ("0123456789ab", "<none>", DIM),
      ("0123456789ab", "–", DIM),
      ("redis:alpine", "6d", TEXT),
      ("redis:alpine", "redis", TEXT),
      ("redis:alpine", "173M", TEXT),
      ("redis:alpine", "shop-db-1", TEXT),
      ("SIZE ↓", "SIZE ↓", TEXT),
      ("SIZE ↓", "USED BY", DIM),
    ] {
      assert_eq!(color_of(&mut a, mark, text), want, "{mark} {text}");
    }

    // narrow, the containers that don't fit are counted; then the age gives way, then who
    // uses the image
    assert!(
      row(&screen(&mut a, 60), "alpine:latest").trim_end().ends_with("  made, frozen, loop +6")
    );
    let head =
      |a: &mut App, w: u16| screen(a, w)[2].split_whitespace().collect::<Vec<_>>().join(" ");
    for (w, want) in [
      (48, "AGE SIZE ↓ NAME USED BY"),
      (47, "SIZE ↓ NAME USED BY"),
      (41, "SIZE ↓ NAME USED BY"),
      (40, "SIZE ↓ NAME"),
    ] {
      assert_eq!(head(&mut a, w), want, "{w}");
    }

    assert_eq!(screen(&mut a, 40)[3].trim_end(), "   173M  redis:alpine");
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
      (a.chosen.orders[Tab::Images as usize].0, &names(&a)[..6], names(&a)[6].len()),
      (Sort::Name, &by_name.map(String::from)[..], 71)
    );
    let head = |a: &mut App| screen(a, 100)[2].split_whitespace().collect::<Vec<_>>().join(" ");
    assert_eq!(head(&mut a), "AGE SIZE NAME ↑ USED BY");

    // by who uses it: what a container uses first, by the container; past the last column the
    // first, the age
    press(&mut a, &[KeyCode::Char('ы')]);
    assert_eq!(
      (a.chosen.orders[Tab::Images as usize].0, &names(&a)[..4]),
      (
        Sort::Used,
        &["alpine:latest", "redis:alpine", "nginx:alpine", "busybox:musl"].map(String::from)[..]
      )
    );
    assert_eq!(head(&mut a), "AGE SIZE NAME USED BY ↑");
    press(&mut a, &[KeyCode::Char('s')]);
    assert_eq!(
      (a.chosen.orders[Tab::Images as usize].0, names(&a)[0].as_str(), names(&a)[5].as_str()),
      (Sort::Age, "demo/built:1", "busybox:musl")
    );
    assert_eq!(head(&mut a), "AGE ↑ SIZE NAME USED BY");
    press(&mut a, &[KeyCode::Char('s')]);
    assert_eq!((a.chosen.orders[Tab::Images as usize].0, names(&a)), (Sort::Size, by_size.clone()));

    // a click on a header sorts by it
    let left = MouseEventKind::Down(MouseButton::Left);
    let top = screen(&mut a, 100).remove(2);
    let x = |text: &str| top[..top.find(text).unwrap()].chars().count() as u16;
    for (x, want) in [
      (x("NAME"), (Sort::Name, false)),
      (x("AGE"), (Sort::Age, false)),
      (x("USED BY") + 6, (Sort::Used, false)),
      (x("SIZE") + 3, (Sort::Size, false)),
      (x("NAME") + 12, (Sort::Name, false)),
      (x("NAME"), (Sort::Name, true)),
      (x("NAME"), (Sort::Name, false)),
      (97, (Sort::Used, false)),
    ] {
      click(&mut a, left, Position::new(x, 2));
      assert_eq!(a.chosen.orders[Tab::Images as usize], want, "{x}");
      screen(&mut a, 100);
    }

    // `S` turns the order
    press(
      &mut a,
      &[KeyCode::Char('s'), KeyCode::Char('s'), KeyCode::Char('s'), KeyCode::Char('S')],
    );
    assert_eq!(names(&a)[1..3], ["redis:alpine", "nginx:alpine"]);
    assert_eq!(head(&mut a), "AGE SIZE NAME ↓ USED BY");

    // each tab has its own order; the VM none
    press(&mut a, &[KeyCode::Char('4')]);
    assert_eq!(head(&mut a), "AGE SIZE ↓ NAME USED BY MOUNTED AT");
    press(&mut a, &[KeyCode::Char('5'), KeyCode::Char('s'), KeyCode::Char('S')]);
    assert_eq!(a.chosen.orders[Tab::Images as usize], (Sort::Name, true));
    assert_eq!(a.chosen.orders[Tab::Vm as usize], (Sort::Size, false));
  }

  #[test]
  fn deletes_a_tag_no_container_uses() {
    let mut a = images();

    // in use, a window says by which container, and asks nothing; no hint offers it
    assert!(screen(&mut a, 100)[23].ends_with("──── ? ──"));
    press(&mut a, &[KeyCode::Char('d')]);
    assert_eq!(said(&a), "Cannot delete redis:alpine is used by shop-db-1. Delete it first.");
    let rows = screen(&mut a, 100);
    for x in
      ["╭─ Cannot delete ─", "│  redis:alpine is used by shop-db-1. Delete it first. ", "[ OK ]"]
    {
      row(&rows, x);
    }

    assert_eq!(press(&mut a, &[KeyCode::Enter]), Action::None);
    assert!(a.window.is_none() && a.jobs == 0);
    press(&mut a, &[KeyCode::Char('s'), KeyCode::Char('g'), KeyCode::Char('d')]);
    assert_eq!(
      said(&a),
      "Cannot delete alpine:latest is used by made, frozen, loop, sick, healthy, old, failed, \
       notes, shop-api-1. Delete them first."
    );

    // one of two tags: the image stays
    press(&mut a, &[KeyCode::Esc, KeyCode::Down, KeyCode::Down]);
    assert!(screen(&mut a, 100)[23].ends_with("── ? | delete ──"));
    press(&mut a, &[KeyCode::Char('d')]);
    assert_eq!(
      said(&a),
      "Delete image? Only the tag demo/built:1 will be deleted: the image stays as \
       demo/built:latest."
    );
    let rows = screen(&mut a, 100);
    for x in ["╭─ Delete image? ─", "[ Delete ]   [ No ]"] {
      row(&rows, x);
    }

    assert!(!rows.concat().contains("undone"));

    let Action::Job(job) = press(&mut a, &[KeyCode::Enter]) else { panic!() };
    assert_eq!(
      (job.what, job.name.as_str()),
      (What::RemoveImage("demo/built:1".into()), "demo/built:1")
    );
    assert_eq!(job.rows, ["demo/built:1"]);

    // its only tag, or none: the image goes, by its tag or its id
    press(&mut a, &[KeyCode::Up, KeyCode::Char('d')]);
    assert_eq!(said(&a), "Delete image? busybox:musl will be deleted, freeing 3M.");
    assert_eq!(
      press(&mut a, &[KeyCode::Esc, KeyCode::Char('G'), KeyCode::Char('c')]),
      Action::Copy(names(&a)[6].clone())
    );
    press(&mut a, &[KeyCode::Char('d')]);
    assert_eq!(said(&a), "Delete image? <none> 0123456789ab will be deleted, freeing 50M.");
    let Action::Job(job) = press(&mut a, &[KeyCode::Enter]) else { panic!() };
    assert_eq!(job.what, What::RemoveImage(format!("sha256:{}", "0123456789abcdef".repeat(4))));
    assert_eq!(job.name, "<none> 0123456789ab");

    // while it goes its row says so; the keys of containers do nothing here
    a.busy.insert("busybox:musl".into(), "deleting…");
    assert!(row(&screen(&mut a, 100), "busybox:musl").trim_end().ends_with("  deleting…"));
    press(&mut a, &[KeyCode::Char('g'), KeyCode::Down, KeyCode::Char('d')]);
    assert!(a.window.is_none());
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
