// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! The line under the tabs: the tab's sums, or what `/` finds in their place, so the rows never
//! move when it is typed or cleared.

use std::collections::BTreeMap;

use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::Color;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use super::containers::kind;
use super::widgets::{dim, faint, fit, fmt_size, key, plural, text};
use super::{App, Tab, fmt_load};

/// Cells the line leaves on its right, so it ends where the rules' titles do.
const RIGHT: u16 = 2;

impl App {
  /// The line in `area`: what `/` finds, with the cursor while it is typed, and how many rows of
  /// all it leaves; else the tab's sums. The right side gives way first on a narrow screen.
  pub fn draw_line(&mut self, f: &mut Frame, area: Rect) {
    let tab = self.tab as usize;
    let find = self.find[tab].clone();
    let (l, r) = if self.typing || !find.is_empty() {
      let shown = self.keys().len();
      let kept = std::mem::take(&mut self.find[tab]);
      let all = self.keys().len();
      self.find[tab] = kept;

      let mut r = vec![faint(format!("{shown} of {all}"))];
      if !self.typing {
        r.extend([dim(" · "), key("esc"), faint(" clear")]);
      }

      (vec![key("/"), text(format!(" {find}"))], r)
    } else {
      self.sums()
    };

    let at = Rect { width: area.width.saturating_sub(RIGHT), ..area };
    let room = usize::from(at.width);
    let width = |x: &[Span]| x.iter().map(Span::width).sum::<usize>();
    let (lw, rw) = (width(&l), width(&r));
    let r = if lw + 2 + rw <= room { r } else { vec![] };
    let l = fit(l, room);

    f.render_widget(Paragraph::new(Line::from(l)), at);
    f.render_widget(Paragraph::new(Line::from(r).right_aligned()), at);
    if self.typing {
      let x = (at.x + lw as u16).min(at.right().saturating_sub(1));
      f.set_cursor_position(Position::new(x, at.y));
    }
  }

  /// The tab's sums, left and right: how many and in what state or how big, then the load of
  /// what runs or what no container uses.
  fn sums(&self) -> (Vec<Span<'static>>, Vec<Span<'static>>) {
    match self.tab {
      Tab::Containers => self.container_sums(),
      Tab::Images => self.image_sums(),
      Tab::Volumes => self.volume_sums(),
      Tab::Vm => (vec![], vec![]),
    }
  }

  /// `13 containers   ● 11 up   ○ 1 failed`, and `CPU 0.4%   MEM 293M of 4G`.
  fn container_sums(&self) -> (Vec<Span<'static>>, Vec<Span<'static>>) {
    let all = &self.containers;
    if all.is_empty() {
      return (vec![], vec![]);
    }

    // the states in the order they matter, each with its mark; a failed exit is told apart
    let rank = |x: &str| {
      ["up", "unhealthy", "restarting", "paused", "failed", "exited"]
        .iter()
        .position(|y| *y == x)
        .unwrap_or(6)
    };
    let mut states: BTreeMap<(usize, String), (&'static str, Color, usize)> = BTreeMap::new();
    for c in all {
      let (mark, color, word) = kind(c);
      let word = if color == Color::Red { "failed" } else { word };
      states.entry((rank(word), word.to_string())).or_insert((mark, color, 0)).2 += 1;
    }

    let mut l = vec![faint(format!("{} {}", all.len(), plural(all.len(), "container")))];
    for ((_, word), (mark, color, n)) in states {
      l.extend([faint("   "), Span::styled(mark, color), faint(format!(" {n} {word}"))]);
    }

    let stats: Vec<_> =
      all.iter().filter(|c| c.up()).filter_map(|c| self.stats.get(&c.id)).collect();
    let mut r = vec![];
    let loads: Vec<f64> = stats.iter().filter_map(|x| x.1).collect();
    if !loads.is_empty() {
      r.push(faint(format!("CPU {}%", fmt_load(loads.iter().sum()))));
    }

    if !stats.is_empty() {
      let mem = fmt_size(stats.iter().map(|x| x.0.mem).sum());
      let sep = if r.is_empty() { "" } else { "   " };
      r.push(faint(format!("{sep}MEM {mem} of {}G", self.info.conf.memory)));
    }

    (l, r)
  }

  /// `14 images, 1.4G`, and `5 no container uses, 86M`; the sizes once Docker has measured
  /// the disk, as the VM tab's.
  fn image_sums(&self) -> (Vec<Span<'static>>, Vec<Span<'static>>) {
    let n = self.images.len();
    if n == 0 {
      return (vec![], vec![]);
    }

    let size = self.df.as_ref().map(|x| format!(", {}", fmt_size(x.layers_size.max(0) as u64)));
    let l = vec![faint(format!("{n} {}{}", plural(n, "image"), size.unwrap_or_default()))];

    let used = |id: &str| self.containers.iter().any(|c| c.image_id == id);
    let idle = self.images.iter().filter(|x| !used(&x.id)).count();
    let frees = self.cleans().into_iter().find(|x| x.label == "Images").map(|x| x.frees);
    let frees = frees.map(|x| format!(", {}", fmt_size(x))).unwrap_or_default();
    let r = match idle {
      0 => vec![],
      _ => vec![faint(format!("{idle} no container uses{frees}"))],
    };

    (l, r)
  }

  /// `5 volumes, 129M`, and `1 no container uses, 468K`; the sizes once Docker has measured
  /// them.
  fn volume_sums(&self) -> (Vec<Span<'static>>, Vec<Span<'static>>) {
    let rows = self.volume_rows();
    if rows.is_empty() {
      return (vec![], vec![]);
    }

    let sized = |of: &[&super::volumes::VolumeRow]| {
      let sizes: Vec<u64> = of.iter().filter_map(|x| x.size).collect();
      if sizes.is_empty() { String::new() } else { format!(", {}", fmt_size(sizes.iter().sum())) }
    };

    let all: Vec<_> = rows.iter().collect();
    let l = vec![faint(format!("{} {}{}", all.len(), plural(all.len(), "volume"), sized(&all)))];
    let idle: Vec<_> = rows.iter().filter(|x| x.used.is_empty()).collect();
    let r = match idle.len() {
      0 => vec![],
      n => vec![faint(format!("{n} no container uses{}", sized(&idle)))],
    };

    (l, r)
  }
}

#[cfg(test)]
mod tests {
  use std::time::Instant;

  use ratatui::crossterm::event::KeyCode;

  use super::super::docker::Sample;
  use super::super::tests::{app, press, screen};
  use super::super::{App, Msg};

  #[test]
  fn sums_each_list_over_it() {
    let (mut a, now) = (app(), Instant::now());
    let line = |a: &mut App| screen(a, 160)[1].split_whitespace().collect::<Vec<_>>().join(" ");
    let states = "11 containers ● 5 up ● 1 unhealthy ● 1 restarting ● 1 paused ○ 1 failed ○ 1 \
                  exited ○ 1 created";
    assert_eq!(line(&mut a), states);

    // what runs: its CPU and memory once read, of the VM's
    let web = a.containers.iter().find(|x| x.name() == "shop-web-1").unwrap().id.clone();
    let at = |cpu, system| Sample { cpu, system, cpus: 2, mem: 12 << 20 };
    a.take(Msg::Stats(vec![(web.clone(), at(1_000, 4_000))]), now);
    let memory = a.info.conf.memory;
    assert_eq!(line(&mut a), format!("{states} MEM 12M of {memory}G"));
    a.take(Msg::Stats(vec![(web, at(2_000, 8_000))]), now);
    assert_eq!(line(&mut a), format!("{states} CPU 50% MEM 12M of {memory}G"));

    // the images, not their tags, and the volumes: how many, how big, what no container uses
    press(&mut a, &[KeyCode::Char('2')]);
    assert_eq!(line(&mut a), "5 images, 295M 2 no container uses, 11M");
    press(&mut a, &[KeyCode::Char('3')]);
    assert_eq!(line(&mut a), "3 volumes, 89B 1 no container uses, 0B");

    // the VM tab has none
    press(&mut a, &[KeyCode::Char('4')]);
    assert!(!screen(&mut a, 160)[1].contains("containers"));
  }
}
