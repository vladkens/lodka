// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! The Volumes tab: each volume with its size, age and the containers that use it.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, Row};

use super::theme::{DASH, dim, faint, text};
use super::widgets::{fmt_age, fmt_size};
use super::{App, Confirm, Job, NAME, Sort, What};

/// Cells of AGE and SIZE, each with room for the mark of its order.
const WIDTHS: [u16; 2] = [5, 6];

/// A row of the tab.
pub struct Row0 {
  pub name: String,
  /// Made without a name: a long id, shown short.
  anonymous: bool,
  /// None until dockerd has measured it.
  size: Option<u64>,
  created: Option<i64>,
  /// The containers that mount it, by name.
  used: Vec<String>,
}

impl Row0 {
  /// The name as the list shows it: the start of an anonymous one's id.
  fn label(&self) -> &str {
    if self.anonymous { &self.name[..self.name.len().min(12)] } else { &self.name }
  }
}

impl App {
  /// The rows in the chosen order: by size the biggest first, by age the newest.
  pub fn volume_rows(&self) -> Vec<Row0> {
    let sized = |name: &str| self.df.as_ref()?.volumes.iter().find(|x| x.name == name);
    let row = |x: &super::docker::Volume| {
      let mounts = |c: &&super::docker::Container| {
        c.mounts.iter().any(|m| m.kind == "volume" && m.name == x.name)
      };

      Row0 {
        name: x.name.clone(),
        anonymous: x.anonymous()
          || x.name.len() == 64 && x.name.bytes().all(|b| b.is_ascii_hexdigit()),
        size: sized(&x.name).map(|v| v.usage_data.size).filter(|n| *n >= 0).map(|n| n as u64),
        created: x.created(),
        used: self.containers.iter().filter(mounts).map(|c| c.name().to_string()).collect(),
      }
    };

    let mut out: Vec<Row0> = self.volumes.iter().map(row).collect();
    let name = |x: &Row0| (x.anonymous, x.name.to_lowercase());
    match self.sort {
      Sort::Size => out.sort_by(|a, b| b.size.cmp(&a.size).then_with(|| name(a).cmp(&name(b)))),
      Sort::Name => out.sort_by_cached_key(name),
      Sort::Age => {
        out.sort_by(|a, b| b.created.cmp(&a.created).then_with(|| name(a).cmp(&name(b))))
      }
    }

    out
  }

  /// The dialog before a volume goes with its data; one a container uses says which instead.
  pub fn ask_volume(&self) -> Result<Confirm, Span<'static>> {
    let all = self.volume_rows();
    let x = all.iter().find(|x| x.name == self.sel()).ok_or_else(Span::default)?;
    let name = x.label().to_string();
    if let Some(first) = x.used.first() {
      let more = match x.used.len() - 1 {
        0 => String::new(),
        n => format!(" and {n} more"),
      };

      return Err(faint(format!("{name} is used by {first}{more}: delete the container first")));
    }

    let size = x.size.map(fmt_size).unwrap_or_default();
    let what =
      if x.anonymous { format!("Anonymous volume {name}") } else { format!("Volume {name}") };
    let job = Job {
      what: What::RemoveVolume(x.name.clone()),
      name: name.clone(),
      rows: vec![x.name.clone()],
    };
    let note = "Its data goes with it".into();
    Ok(Confirm { ask: "Remove", name, size, what, note, yes: "Delete", job })
  }

  pub fn draw_volumes(&mut self, f: &mut Frame, inner: Rect) {
    let now = self.at;
    let age = WIDTHS.iter().map(|w| w + 1).sum::<u16>() + NAME <= inner.width;
    let only = |cells: [Cell<'static>; 3]| -> Vec<Cell<'static>> {
      cells.into_iter().enumerate().filter(|x| age || x.0 != 0).map(|x| x.1).collect()
    };

    let sort = self.sort;
    let header = only([
      Cell::from(Line::from(sort.head(Some(Sort::Age), "AGE")).right_aligned()),
      Cell::from(Line::from(sort.head(Some(Sort::Size), "SIZE")).right_aligned()),
      Cell::from(sort.head(Some(Sort::Name), "NAME")),
    ]);

    let rows = self.volume_rows().into_iter().map(|x| {
      let size = match x.size {
        Some(n) => text(fmt_size(n)),
        None => dim(DASH),
      };

      let created = match x.created {
        Some(t) => dim(fmt_age(t, now)),
        None => dim(DASH),
      };

      let label = x.label().to_string();
      let mut name = vec![if x.anonymous { dim(label) } else { text(label) }];
      match self.busy.get(&x.name) {
        Some(doing) => name.push(faint(format!("  {doing}"))),
        None if !x.used.is_empty() => name.push(dim(format!("  {}", x.used.join(", ")))),
        None => {}
      }

      Row::new(only([
        Cell::from(Line::from(created).right_aligned()),
        Cell::from(Line::from(size).right_aligned()),
        Cell::from(Line::from(name)),
      ]))
    });

    let rows: Vec<Row> = rows.collect();
    let widths: Vec<u16> =
      WIDTHS.into_iter().enumerate().filter(|x| age || x.0 != 0).map(|x| x.1).collect();
    let cols = self.draw_rows(f, inner, &widths, header, rows);
    let sorts = [Sort::Age, Sort::Size, Sort::Name];
    let sorts = sorts.into_iter().enumerate().filter(|x| age || x.0 != 0).map(|x| x.1);
    self.hits.heads = sorts.zip(cols).collect();
  }
}

#[cfg(test)]
mod tests {
  use ratatui::crossterm::event::KeyCode;

  use super::super::Action;
  use super::super::tests::{app, color_of, press, row, screen};
  use super::super::theme::{DIM, TEXT};
  use super::*;

  #[test]
  fn lists_volumes_with_who_uses_them() {
    let mut a = app();
    press(&mut a, &[KeyCode::Char('3')]);
    let rows = screen(&mut a, 100);
    assert_eq!(rows[1].trim_end(), "   AGE SIZE ↓ NAME");
    assert_eq!(rows[2].trim_end(), "   now    89B shop_dbdata  shop-db-1");
    assert_eq!(rows[3].trim_end(), "   now     0B backups");
    assert_eq!(rows[4].trim_end(), "   now     0B fbffef0b363d  old");

    // an anonymous one is short and dim, as who uses it
    press(&mut a, &[KeyCode::Char('g')]);
    for (mark, text, want) in [
      ("fbffef0b363d", "fbffef0b363d", DIM),
      ("fbffef0b363d", "old", DIM),
      ("backups", "backups", TEXT),
      ("backups", "0B", TEXT),
      ("backups", "now", DIM),
    ] {
      assert_eq!(color_of(&mut a, mark, text), want, "{mark} {text}");
    }

    // until Docker has measured them, a dash for the size; by name, the named ones first
    a.df = None;
    press(&mut a, &[KeyCode::Char('s')]);
    let rows = screen(&mut a, 100);
    assert_eq!(rows[2].trim_end(), "   now      – backups");
    assert_eq!(rows[3].trim_end(), "   now      – shop_dbdata  shop-db-1");
    assert_eq!(rows[4].trim_end(), "   now      – fbffef0b363d  old");
    assert_eq!(screen(&mut a, 45)[1].trim_end(), "   AGE   SIZE NAME ↑");
    assert_eq!(screen(&mut a, 44)[1].trim_end(), "   SIZE NAME ↑");
  }

  #[test]
  fn deletes_a_volume_no_container_uses() {
    let mut a = app();
    press(&mut a, &[KeyCode::Char('3'), KeyCode::Char('d')]);
    assert!(a.confirm.is_none());
    assert_eq!(a.msg, faint("shop_dbdata is used by shop-db-1: delete the container first"));
    assert_eq!(press(&mut a, &[KeyCode::Char('c')]), Action::Copy("shop_dbdata".into()));

    // its data goes with it, which the dialog says
    press(&mut a, &[KeyCode::Down, KeyCode::Char('d')]);
    let rows = screen(&mut a, 100);
    for x in [
      "╭─ Remove backups? ─",
      " 0B ─╮",
      "│  Volume backups ",
      "│  Its data goes with it ",
      "│  This cannot be undone ",
    ] {
      row(&rows, x);
    }

    assert_eq!(press(&mut a, &[KeyCode::Char('n')]), Action::None);
    let Action::Job(job) = press(&mut a, &[KeyCode::Char('d'), KeyCode::Char('y')]) else {
      panic!()
    };
    assert_eq!(
      (job.what, job.name.as_str(), job.rows.len()),
      (What::RemoveVolume("backups".into()), "backups", 1)
    );

    // an anonymous one by its whole name, shown short
    a.containers.retain(|x| x.name() != "old");
    press(&mut a, &[KeyCode::Down, KeyCode::Char('d')]);
    let rows = screen(&mut a, 100);
    row(&rows, "╭─ Remove fbffef0b363d? ─");
    row(&rows, "│  Anonymous volume fbffef0b363d ");
    let Action::Job(job) = press(&mut a, &[KeyCode::Enter]) else { panic!() };
    let What::RemoveVolume(name) = job.what else { panic!() };
    assert!(name.len() == 64 && name.starts_with("fbffef0b363d") && job.name == "fbffef0b363d");
    assert_eq!(press(&mut a, &[KeyCode::Char('c')]), Action::Copy(name));
  }
}
