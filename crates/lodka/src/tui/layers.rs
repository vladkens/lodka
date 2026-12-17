// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! The image page Enter opens on the Images tab: the steps its history keeps, oldest first as its
//! Dockerfile has them, its environment and what else Docker says of it, each a part with a
//! number on the top line, as the container page's. Enter on a step shows it whole in the logs'
//! view, its lines where its Dockerfile broke them.

use std::{io, thread};

use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::layout::Position;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, Row};

use super::docker::{self, ImageInspect, Step};
use super::images::{AGE, SIZE};
use super::logs::Logs;
use super::page::{Page, Part, Sheet, env_sheet, labeled, titled};
use super::widgets::{
  DASH, GAP, dim, faint, fmt_age, fmt_size, fmt_time, plural, shorten_end, text, warn,
};
use super::{Action, App, Msg, Sort};

pub const PARTS: [(Part, &str); 3] =
  [(Part::Layers, "Layers"), (Part::Env, "Env"), (Part::Info, "Info")];

/// The image whose page is open, and what Docker said of it.
pub struct ImagePage {
  id: String,
  /// What its row on the tab calls it: its tag, or its short id.
  name: String,
  /// Its steps, the oldest first, and its inspect, once read; or why not.
  pub read: Option<Result<(Vec<Step>, ImageInspect), String>>,
  /// The steps' order: by age as they were built, or by size; and whether it is turned.
  order: (Sort, bool),
  /// The step shown whole.
  step: Option<Logs>,
}

impl App {
  /// Enter on an image: its page on its layers, over the Images tab, which stays as it was.
  /// What Docker says of the image is read on a thread.
  pub fn open_image(&mut self) {
    let Some((id, name)) = self.picked_image() else { return };
    let page =
      ImagePage { id: id.clone(), name, read: None, order: (Sort::Age, false), step: None };
    (self.image, self.inside) = (Some(page), Page::default());
    self.inside.show(Part::Layers);
    let (d, tx) = (self.docker.clone(), self.tx.clone());
    thread::spawn(move || {
      let read = || Ok((d.history(&id)?, d.image(&id)?));
      let read = read();
      _ = tx.send(Msg::Image(id, read));
    });
  }

  /// What Docker says of image `id`, if its page is still open; its history comes the last
  /// step first.
  pub fn described(&mut self, id: &str, x: io::Result<(Vec<Step>, ImageInspect)>) {
    let Some(page) = self.image.as_mut().filter(|x| x.id == id) else { return };
    let x = x.map(|(mut steps, inspect)| {
      steps.reverse();
      (steps, inspect)
    });

    page.read = Some(x.map_err(|e| e.to_string()));
  }

  /// A key on the image page: a number, Tab or Back Tab shows a part; on the layers Enter shows
  /// the selected step whole, `s` and `S` order them. Esc lets go of the step's selection, then
  /// closes it, then the page. The rest go to the step, or to the part as on the container page.
  pub fn image_keys(&mut self, code: KeyCode, shift: bool) -> Action {
    self.msg = Span::default();
    let at = PARTS.iter().position(|x| x.0 == self.inside.part).unwrap_or(0);
    let part = match code {
      KeyCode::Char(c @ '1'..='3') => Some(PARTS[c as usize - '1' as usize].0),
      KeyCode::Tab => Some(PARTS[(at + 1) % PARTS.len()].0),
      KeyCode::BackTab => Some(PARTS[(at + PARTS.len() - 1) % PARTS.len()].0),
      _ => None,
    };

    let layers = self.inside.part == Part::Layers;
    let Some(page) = &mut self.image else { return Action::None };
    let action = match (part, &mut page.step, code) {
      (Some(x), _, _) => {
        page.step = None;
        self.inside.show(x);
        Action::None
      }
      (None, Some(step), KeyCode::Esc) => {
        if !step.unpick() {
          page.step = None;
        }

        Action::None
      }
      (None, Some(step), _) => step.handle_key(code, shift),
      (None, None, KeyCode::Esc) => {
        self.image = None;
        Action::None
      }
      (None, None, KeyCode::Enter) if layers => {
        self.open_step();
        Action::None
      }
      (None, None, KeyCode::Char('s')) if layers => {
        page.order = (if page.order.0 == Sort::Age { Sort::Size } else { Sort::Age }, false);
        Action::None
      }
      (None, None, KeyCode::Char('S')) if layers => {
        page.order.1 ^= true;
        Action::None
      }
      _ => self.page_key(code),
    };

    if matches!(action, Action::Copy(_)) {
      self.msg = faint("Copied");
    }

    action
  }

  /// A click on a part shows it; on a step shown whole the mouse selects lines, as on the logs.
  /// On the layers a click on the header orders them, on a row selects it, on the selected one
  /// shows it whole; the wheel moves the step, or the selection.
  pub fn image_mouse(&mut self, m: MouseEvent, wheel: isize) {
    self.msg = Span::default();
    let at = Position::new(m.column, m.row);
    let part = self.hits.parts.iter().find(|x| x.1.contains(at)).map(|x| x.0);
    let head = self.hits.heads.iter().find(|x| x.1.contains(at)).map(|x| x.0);
    let shift = m.modifiers.contains(KeyModifiers::SHIFT);
    let down = matches!(m.kind, MouseEventKind::Down(_));

    let Some(page) = &mut self.image else { return };
    match (&mut page.step, m.kind, part, head) {
      (_, MouseEventKind::Down(_), Some(part), _) => {
        page.step = None;
        self.inside.show(part);
      }
      (Some(step), MouseEventKind::Down(_), _, _) => step.press(at, shift),
      (Some(step), MouseEventKind::Drag(_), _, _) => step.drag(at),
      (Some(step), _, _, _) => step.scroll(wheel),
      (None, MouseEventKind::Drag(_), _, _) => {}
      // the sorted column again turns its order
      (None, _, _, Some(sort)) if down => {
        page.order = (sort, sort == page.order.0 && !page.order.1);
      }
      _ => {
        if self.inside.point(at, wheel) && self.inside.part == Part::Layers {
          self.open_step();
        }
      }
    }
  }

  /// The selected step whole, in the logs' view.
  fn open_step(&mut self) {
    let Some(page) = &mut self.image else { return };
    let Some(Ok((steps, _))) = &page.read else { return };
    let Some(x) = self.inside.sel().parse::<usize>().ok().and_then(|i| steps.get(i)) else {
      return;
    };

    let text = lines(&instruction(&x.created_by)).join("\n");
    page.step = Some(Logs::fixed(&self.docker, &page.name, &text));
  }

  /// The image page: a step whole, or a part's rows, under the parts and the image with its
  /// size.
  pub fn draw_image(&mut self, f: &mut Frame) {
    let area = f.area();
    let Some(page) = &self.image else { return };
    let size = self.images.iter().find(|x| x.id == page.id).map(|x| x.size.max(0) as u64);
    let state = match size {
      Some(x) => vec![text(fmt_size(x))],
      None => vec![dim("removed")],
    };

    let width = usize::from(area.width);
    let (parts, places, about) = titled(&PARTS, self.inside.part, &page.name, state, width);
    self.place_parts(area, &places);
    if let Some(step) = self.image.as_mut().and_then(|x| x.step.as_mut()) {
      step.draw(f, parts, about, self.msg.clone());
      return;
    }

    let sheet = self.image_sheet(width.saturating_sub(2));
    let mut keys = match self.inside.part {
      Part::Layers => vec![("enter", "open"), ("c", "copy")],
      Part::Env => vec![("c", "copy value"), ("n", "copy name")],
      _ => vec![("c", "copy")],
    };

    keys.retain(|_| !sheet.values.is_empty());
    let layers = self.inside.part == Part::Layers;
    let why = self.image_blank();
    let cols = self.draw_sheet(f, (parts, about), sheet, keys, why);
    if layers {
      self.hits.heads = [Sort::Age, Sort::Size].into_iter().zip(cols).collect();
    }
  }

  /// The rows of the part shown in `room` columns.
  fn image_sheet(&self, room: usize) -> Sheet {
    let Some(page) = &self.image else { return Sheet::default() };
    let Some(Ok((steps, x))) = &page.read else { return Sheet::default() };
    match self.inside.part {
      Part::Layers => layers_sheet(steps, page.order, self.at, room),
      Part::Env => env_sheet(&x.config.env, room),
      _ => {
        let of = self.containers.iter().filter(|c| c.image_id == page.id);
        info_sheet(x, of.map(|c| c.name().to_string()).collect(), room)
      }
    }
  }

  /// What a part says with no rows: why there are none.
  fn image_blank(&self) -> Span<'static> {
    match self.image.as_ref().and_then(|x| x.read.as_ref()) {
      None => dim("reading…"),
      Some(Err(e)) => warn(format!("Docker: {e}")),
      Some(Ok(_)) if self.inside.part == Part::Env => dim("no variables"),
      Some(Ok(_)) => dim("no steps"),
    }
  }
}

/// The steps a row each, in the order asked: the age where it is not the one above's, which as
/// they were built is where a build starts on the image before it; the size, a dash for a step
/// that adds no files; the step cut to the screen. `c` copies a step whole.
fn layers_sheet(steps: &[Step], (by, rev): (Sort, bool), now: i64, room: usize) -> Sheet {
  let mut order: Vec<usize> = (0..steps.len()).collect();
  if by == Sort::Size {
    // the biggest first, ties as built
    order.sort_by_key(|&i| std::cmp::Reverse(steps[i].size));
  }

  if rev {
    order.reverse();
  }

  // the age's own order is the oldest first: its mark points down
  let turned = rev != (by == Sort::Age);
  let header = vec![
    Cell::from(Line::from(by.head(turned, Some(Sort::Age), "AGE")).right_aligned()),
    Cell::from(Line::from(by.head(turned, Some(Sort::Size), "SIZE")).right_aligned()),
    Cell::from(by.head(turned, None, "STEP")),
  ];

  let rest = room.saturating_sub(usize::from(AGE + SIZE + 2 * GAP));
  let mut above = None;
  let rows = order.iter().map(|&i| {
    let x = &steps[i];
    let age = if above == Some(x.created) { String::new() } else { fmt_age(x.created, now) };
    above = Some(x.created);
    let size = if x.size > 0 { text(fmt_size(x.size as u64)) } else { dim(DASH) };
    Row::new([
      Cell::from(Line::from(text(age)).right_aligned()),
      Cell::from(Line::from(size).right_aligned()),
      Cell::from(text(shorten_end(&one_line(&x.created_by), rest))),
    ])
  });

  let rows = rows.collect();
  let (n, layers) = (steps.len(), steps.iter().filter(|x| x.size > 0).count());
  Sheet {
    widths: vec![AGE, SIZE],
    head: Some(header),
    rows,
    keys: order.iter().map(usize::to_string).collect(),
    values: order.iter().map(|&i| instruction(&steps[i].created_by)).collect(),
    names: vec![],
    count: faint(format!("{n} {}, {layers} {}", plural(n, "step"), plural(layers, "layer"))),
  }
}

/// What Docker says of an image that its row doesn't, as the container page's Info.
fn info_sheet(x: &ImageInspect, used: Vec<String>, room: usize) -> Sheet {
  let c = &x.config;
  let one = |x: String| if x.is_empty() { vec![] } else { vec![x] };
  let command = c.entrypoint.iter().chain(&c.cmd).cloned().collect::<Vec<_>>().join(" ");
  let health = match c.healthcheck.as_ref().map(|h| h.test.as_slice()) {
    Some([kind, test @ ..]) if kind == "CMD-SHELL" || kind == "CMD" => test.join(" "),
    Some([none]) if none == "NONE" => "none".into(),
    _ => String::new(),
  };

  let platform = [&x.os, &x.architecture, &x.variant].map(String::as_str);
  let platform = platform.into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join("/");
  let created = docker::epoch(&x.created).map(|t| fmt_time(t, true)).unwrap_or_default();
  let all = vec![
    ("Used by", used),
    ("Tags", x.repo_tags.iter().filter(|t| *t != "<none>:<none>").cloned().collect()),
    ("Command", one(command)),
    ("Working dir", one(c.working_dir.clone())),
    ("User", one(c.user.clone())),
    ("Ports", c.exposed_ports.keys().cloned().collect()),
    ("Volumes", c.volumes.keys().cloned().collect()),
    ("Healthcheck", one(health)),
    ("Platform", one(platform)),
    ("Created", one(created)),
    ("Labels", c.labels.iter().map(|(k, v)| format!("{k}={v}")).collect()),
    ("ID", vec![x.id.clone()]),
  ];

  labeled(all, room)
}

/// A step as its Dockerfile has it, without the builder's noise: the shell before a RUN, with
/// BuildKit's build arguments (`|2 A=1 B=2`) and `# buildkit`; the classic builder's `#(nop)`;
/// Go's `map[80/tcp:{}]` or `[80/tcp]` of an EXPOSE and a health check's fields left at zero.
fn instruction(by: &str) -> String {
  let by = by.trim();
  let by = by.strip_suffix("# buildkit").map_or(by, str::trim_end);
  let shell = |x: &str| {
    let x = match x.strip_prefix('|') {
      Some(args) => args.split_once(" /bin/sh -c ").map(|x| x.1)?,
      None => x.strip_prefix("/bin/sh -c ")?,
    };

    Some(format!("RUN {x}"))
  };

  let x = match by.strip_prefix("/bin/sh -c #(nop)") {
    Some(rest) => rest.trim_start().to_string(),
    None => by.strip_prefix("RUN ").and_then(shell).or_else(|| shell(by)).unwrap_or(by.into()),
  };

  let ports = x.strip_prefix("EXPOSE map[").or(x.strip_prefix("EXPOSE ["));
  if let Some(ports) = ports.and_then(|x| x.strip_suffix(']')) {
    let ports = ports.split_whitespace().map(|x| x.strip_suffix(":{}").unwrap_or(x));
    return format!("EXPOSE {}", ports.collect::<Vec<_>>().join(" "));
  }

  health(&x).unwrap_or(x)
}

/// A health check as Go prints its config, `HEALTHCHECK {Test:[CMD-SHELL curl -f …]
/// Interval:30s Timeout:0s …}`, as a Dockerfile writes it: `HEALTHCHECK --interval=30s CMD curl
/// -f …`.
fn health(x: &str) -> Option<String> {
  let body = x.strip_prefix("HEALTHCHECK {Test:[")?.strip_suffix('}')?;
  // the test's words may hold a `]`: its end is where the fields start
  let (test, fields) = match body.find("] Interval:") {
    Some(i) => (&body[..i], &body[i + 2..]),
    None => (body.strip_suffix(']')?, ""),
  };

  if test == "NONE" {
    return Some("HEALTHCHECK NONE".into());
  }

  let mut out = vec!["HEALTHCHECK".to_string()];
  for (name, value) in fields.split_whitespace().filter_map(|x| x.split_once(':')) {
    let flag = match name {
      "Interval" => "interval",
      "Timeout" => "timeout",
      "StartPeriod" => "start-period",
      "StartInterval" => "start-interval",
      "Retries" => "retries",
      _ => continue,
    };

    if value != "0" && value != "0s" {
      out.push(format!("--{flag}={value}"));
    }
  }

  let test = test.strip_prefix("CMD-SHELL ").or(test.strip_prefix("CMD ")).unwrap_or(test);
  out.push(format!("CMD {test}"));
  Some(out.join(" "))
}

/// A step on one line, as a table's row shows it.
fn one_line(by: &str) -> String {
  instruction(by).split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A step's lines where its Dockerfile broke them: a `\` and the line's end leave a run of
/// spaces, the one before the `\` and the next line's indent. A heredoc keeps its own lines.
fn lines(step: &str) -> Vec<String> {
  let mut out = vec![];
  for line in step.lines() {
    let text = line.trim_start_matches(' ');
    let (mut rest, mut indent, mut broke) = (text, line.len() - text.len(), false);
    while let Some(i) = rest.find("  ") {
      let run = rest[i..].len() - rest[i..].trim_start_matches(' ').len();
      out.push(format!("{}{}", " ".repeat(indent), &rest[..i]));
      (rest, indent, broke) = (&rest[i + run..], run - 1, true);
    }

    // spaces at a line's end are no break
    if !(broke && rest.is_empty()) {
      out.push(format!("{}{rest}", " ".repeat(indent)));
    }
  }

  out
}

#[cfg(test)]
mod tests {
  use std::time::Instant;

  use ratatui::crossterm::event::{KeyCode, MouseButton, MouseEventKind};
  use ratatui::layout::Position;

  use super::super::docker::tests::{HISTORY, recorded};
  use super::super::tests::{click, linked, press, row, screen, settle};
  use super::super::{Action, Tab};
  use super::*;

  /// The page of nginx:alpine, the second biggest image, opened from the Images tab with what
  /// Docker says of it read.
  fn opened() -> (App, super::super::docker::tests::Fake) {
    let t = Instant::now();
    let (mut a, f) = linked(recorded(), t);
    press(&mut a, &[KeyCode::Char('3'), KeyCode::Down, KeyCode::Enter]);
    settle(&mut a, t, |a| a.image.as_ref().is_some_and(|x| x.read.is_some()));
    (a, f)
  }

  /// The screen's rows without the scrollbar's thumb on the right.
  fn shown(a: &mut App) -> Vec<String> {
    let rows = screen(a, 100);
    rows.into_iter().map(|x| x.trim_end_matches(['┃', ' ']).to_string()).collect()
  }

  /// The recorded steps, the oldest first.
  fn steps() -> Vec<Step> {
    let mut all: Vec<Step> = serde_json::from_str(HISTORY).unwrap();
    all.reverse();
    all
  }

  #[test]
  fn cleans_a_step_of_the_builders_noise() {
    for (by, want) in [
      // BuildKit
      ("RUN /bin/sh -c apk add curl # buildkit", "RUN apk add curl"),
      ("RUN |2 A=1 B=two /bin/sh -c make $A # buildkit", "RUN make $A"),
      ("COPY docker-entrypoint.sh / # buildkit", "COPY docker-entrypoint.sh /"),
      ("EXPOSE map[443/tcp:{} 80/tcp:{}]", "EXPOSE 443/tcp 80/tcp"),
      ("EXPOSE [8080/tcp]", "EXPOSE 8080/tcp"),
      ("ENV PATH=/usr/bin", "ENV PATH=/usr/bin"),
      (r#"RUN ["/app/setup", "--quiet"]"#, r#"RUN ["/app/setup", "--quiet"]"#),
      (
        "HEALTHCHECK {Test:[CMD-SHELL wget -O - http://127.0.0.1:${PORT}/health || exit 1] \
         Interval:0s Timeout:0s StartPeriod:0s StartInterval:0s Retries:0}",
        "HEALTHCHECK CMD wget -O - http://127.0.0.1:${PORT}/health || exit 1",
      ),
      (
        "HEALTHCHECK {Test:[CMD pg_isready -U shop] Interval:10s Timeout:0s StartPeriod:0s \
         StartInterval:0s Retries:3}",
        "HEALTHCHECK --interval=10s --retries=3 CMD pg_isready -U shop",
      ),
      (
        "HEALTHCHECK {Test:[CMD-SHELL [ -f /ok ]] Interval:0s Timeout:0s StartPeriod:0s \
         StartInterval:0s Retries:0}",
        "HEALTHCHECK CMD [ -f /ok ]",
      ),
      ("HEALTHCHECK {Test:[NONE] Interval:0s Timeout:0s Retries:0}", "HEALTHCHECK NONE"),
      // the classic builder
      (
        r#"/bin/sh -c #(nop)  CMD ["nginx" "-g" "daemon off;"]"#,
        r#"CMD ["nginx" "-g" "daemon off;"]"#,
      ),
      ("/bin/sh -c #(nop) ADD file:5d673d25da3a in / ", "ADD file:5d673d25da3a in /"),
      ("/bin/sh -c #(nop)  EXPOSE 80/tcp", "EXPOSE 80/tcp"),
      (
        "/bin/sh -c apt-get update && apt-get install -y curl",
        "RUN apt-get update && apt-get install -y curl",
      ),
      ("|1 VERSION=1.2 /bin/sh -c curl -O https://x/$VERSION", "RUN curl -O https://x/$VERSION"),
    ] {
      assert_eq!(instruction(by), want, "{by}");
    }

    // on a row, the runs of spaces are one
    assert_eq!(one_line("RUN /bin/sh -c set -x     && make # buildkit"), "RUN set -x && make");
  }

  #[test]
  fn a_step_reads_as_its_dockerfile_broke_it() {
    let all = steps();
    let run = lines(&instruction(&all[6].created_by));
    let want = [
      "RUN set -x",
      "    && addgroup -g 101 -S nginx",
      "    && adduser -S -D -H -u 101 -h /var/cache/nginx -s /sbin/nologin -G nginx -g nginx nginx",
      r#"    && apkArch="$(cat /etc/apk/arch)""#,
      r#"    && nginxPackages=""#,
      "        nginx=${NGINX_VERSION}-r${PKG_RELEASE}",
      r#"    ""#,
      "    && apk add --no-cache --virtual .checksum-deps",
      "        openssl",
      r#"    && case "$apkArch" in"#,
      "        x86_64|aarch64)",
      "            set -x",
    ];
    assert_eq!((&run[..want.len()], run.len()), (&want.map(String::from)[..], 78));
    assert_eq!(run.last().unwrap(), "    && mkdir /docker-entrypoint.d");

    // a line broken with no indent, spaces at the end, one line, a heredoc's own lines
    let short = "RUN /bin/sh -c addgroup -S app &&   mkdir -p /app/data   # buildkit";
    assert_eq!(lines(&instruction(short)), ["RUN addgroup -S app &&", "  mkdir -p /app/data"]);
    assert_eq!(lines("ENV A=1"), ["ENV A=1"]);
    assert_eq!(lines("RUN <<EOF\n  echo  hi\n\nEOF"), ["RUN <<EOF", "  echo", " hi", "", "EOF"]);
  }

  #[test]
  fn opens_from_the_images_tab_and_goes_back() {
    let (mut a, f) = opened();
    let id = "sha256:25a0ee122bb000ec1286aa01f6dd34c8e01fb1a2c730e723398c513093cdc2c8";
    let asked = f.asked();
    for x in [format!("GET /images/{id}/history"), format!("GET /images/{id}/json")] {
      assert!(asked.contains(&x), "{x}: {asked:#?}");
    }

    let rows = screen(&mut a, 100);
    assert!(rows[0].starts_with("── 1 Layers  2 Env  3 Info ──"), "{}", rows[0]);
    assert!(rows[0].ends_with("── nginx:alpine · 98M ──"), "{}", rows[0]);
    assert!(rows[23].starts_with("── 20 steps, 8 layers ──"), "{}", rows[23]);
    assert!(rows[23].ends_with("── enter open | copy | esc close ──"), "{}", rows[23]);

    // Esc or q goes back to the tab as it was; q quits only there
    for close in [KeyCode::Esc, KeyCode::Char('q')] {
      assert_eq!(press(&mut a, &[close]), Action::None);
      assert!(a.image.is_none() && a.tab == Tab::Images, "{close:?}");
      assert_eq!(a.sel(), "nginx:alpine");
      press(&mut a, &[KeyCode::Enter]);
      assert_eq!(a.inside.part, Part::Layers);
    }

    // the parts by number, Tab and a click, as on the container page
    for (key, part) in [
      (KeyCode::Char('2'), Part::Env),
      (KeyCode::Tab, Part::Info),
      (KeyCode::Tab, Part::Layers),
      (KeyCode::BackTab, Part::Info),
      (KeyCode::Char('1'), Part::Layers),
    ] {
      press(&mut a, &[key]);
      assert_eq!(a.inside.part, part, "{key:?}");
    }

    let top = screen(&mut a, 100).remove(0);
    let x = top[..top.find("3 Info").unwrap()].chars().count() as u16;
    click(&mut a, MouseEventKind::Down(MouseButton::Left), Position::new(x, 0));
    assert_eq!(a.inside.part, Part::Info);
  }

  #[test]
  fn layers_oldest_first_the_age_where_a_build_starts() {
    let (mut a, _f) = opened();
    let rows = screen(&mut a, 100);
    let want = [
      " AGE ↓    SIZE  STEP",
      "   39d      9M  ADD alpine-minirootfs-3.24.4-aarch64.tar.gz /",
      "             –  CMD [\"/bin/sh\"]",
      "    5d       –  LABEL maintainer=NGINX Docker Maintainers <docker-maint@nginx.com>",
      "             –  ENV NGINX_VERSION=1.31.11",
    ];
    for (i, x) in want.iter().enumerate() {
      assert_eq!(rows[1 + i].trim_end(), *x);
    }

    assert!(rows[8].starts_with("           11M  RUN set -x && addgroup -g 101 -S nginx && "));
    assert!(rows[8].trim_end().ends_with('…') && rows[8].chars().count() == 100);
    assert_eq!(rows[15].trim_end(), "             –  EXPOSE 80/tcp");
    assert_eq!(rows[18].trim_end(), "    5d       –  ENV NJS_VERSION=1.0.2");

    // `c` copies the step whole, without the builder's noise
    let copy = |a: &mut App, keys: &[KeyCode]| press(a, keys);
    assert_eq!(
      copy(&mut a, &[KeyCode::Char('c')]),
      Action::Copy(instruction(&steps()[0].created_by))
    );
    assert!(screen(&mut a, 100)[23].starts_with("── Copied ──"));
    let Action::Copy(run) = copy(&mut a, &[KeyCode::Char('G'), KeyCode::Char('c')]) else {
      panic!()
    };
    assert!(run.starts_with("RUN set -x     && apkArch=") && run.ends_with("curl ca-certificates"));
  }

  #[test]
  fn layers_by_size_and_turned() {
    let (mut a, _f) = opened();
    let head = |a: &mut App| screen(a, 100)[1].split_whitespace().collect::<Vec<_>>().join(" ");

    // `s`: the biggest first, ties as built; `S` turns it; `s` again: as built
    press(&mut a, &[KeyCode::Char('s')]);
    assert_eq!(head(&mut a), "AGE SIZE ↓ STEP");
    let rows = screen(&mut a, 100);
    for (i, x) in [
      "49M  RUN set -x && apkArch",
      "11M  RUN set -x && addgroup",
      "9M  ADD alpine",
      "16K  COPY 30-tune",
      "12K  COPY 10-listen",
    ]
    .iter()
    .enumerate()
    {
      assert!(rows[2 + i].contains(x), "{x}: {}", rows[2 + i]);
    }

    // past the steps that add files, those that don't, as built
    assert!(rows[10].contains("–  CMD [\"/bin/sh\"]"), "{}", rows[10]);

    press(&mut a, &[KeyCode::Char('S')]);
    assert_eq!(head(&mut a), "AGE SIZE ↑ STEP");
    let rows = screen(&mut a, 100);
    assert!(rows[2].contains("–  ENV ACME_VERSION=0.4.2"), "{}", rows[2]);

    press(&mut a, &[KeyCode::Char('s')]);
    assert_eq!(head(&mut a), "AGE ↓ SIZE STEP");
    press(&mut a, &[KeyCode::Char('S')]);
    assert_eq!(head(&mut a), "AGE ↑ SIZE STEP");
    let rows = screen(&mut a, 100);
    assert!(rows[2].contains("49M  RUN set -x && apkArch"), "{}", rows[2]);

    // a click on a header orders by it
    let head = screen(&mut a, 100).remove(1);
    let x = head[..head.find("SIZE").unwrap()].chars().count() as u16;
    click(&mut a, MouseEventKind::Down(MouseButton::Left), Position::new(x, 1));
    assert_eq!(a.image.as_ref().unwrap().order, (Sort::Size, false));
  }

  #[test]
  fn a_step_whole_in_the_logs_view() {
    let (mut a, _f) = opened();
    screen(&mut a, 100);
    press(&mut a, &[KeyCode::Down; 6]);
    press(&mut a, &[KeyCode::Enter]);
    let rows = shown(&mut a);
    assert!(rows[0].starts_with("── 1 Layers  2 Env  3 Info ──"), "{}", rows[0]);
    assert_eq!(rows[1], " RUN set -x");
    assert_eq!(rows[2], "     && addgroup -g 101 -S nginx");
    assert!(rows[23].starts_with("── lines 1–22 of 78 ──"), "{}", rows[23]);
    assert!(rows[23].ends_with("── wrap | G end | esc close ──"), "{}", rows[23]);

    // a line longer than the screen is cut, `w` wraps it as on the logs
    let after = |a: &mut App| {
      let rows = shown(a);
      let at = rows.iter().position(|x| x.contains("KEY_SHA512=")).unwrap();
      rows[at + 1].trim().to_string()
    };
    assert!(after(&mut a).starts_with("&& wget -O /tmp/nginx_signing.rsa.pub"));
    press(&mut a, &[KeyCode::Char('w')]);
    assert!(after(&mut a).ends_with("14214f0655\""), "{}", after(&mut a));
    press(&mut a, &[KeyCode::Char('w')]);

    // no times to show; lines are selected and copied as on the logs, the first arrow the
    // last line on screen
    press(&mut a, &[KeyCode::Char('t')]);
    assert_eq!(shown(&mut a)[1], " RUN set -x");
    let last = lines(&instruction(&steps()[6].created_by)).swap_remove(21);
    let copied = press(&mut a, &[KeyCode::Char('g'), KeyCode::Up, KeyCode::Char('c')]);
    assert_eq!(copied, Action::Copy(last));

    // Esc lets go of the lines, then shows the layers again, then closes the page
    press(&mut a, &[KeyCode::Esc]);
    assert!(a.image.as_ref().unwrap().step.is_some());
    press(&mut a, &[KeyCode::Esc]);
    assert!(a.image.as_ref().unwrap().step.is_none());
    row(&screen(&mut a, 100), "20 steps, 8 layers");
    press(&mut a, &[KeyCode::Esc]);
    assert!(a.image.is_none());
  }

  #[test]
  fn env_and_info_as_a_containers() {
    let (mut a, _f) = opened();
    press(&mut a, &[KeyCode::Char('2')]);
    let rows = screen(&mut a, 100);
    assert_eq!(rows[1].trim_end(), " NAME            VALUE");
    assert_eq!(rows[3].trim_end(), " NGINX_VERSION   1.31.11");
    assert!(rows[23].starts_with("── 7 variables ──"), "{}", rows[23]);

    press(&mut a, &[KeyCode::Char('3')]);
    let rows = screen(&mut a, 100);
    for x in [
      " Used by      shop-web-1",
      " Tags         nginx:alpine",
      " Command      /docker-entrypoint.sh nginx -g daemon off;",
      " Working dir  /",
      " User         –",
      " Ports        80/tcp",
      " Healthcheck  –",
      " Platform     linux/arm64/v8",
      " Labels       maintainer=NGINX Docker Maintainers <docker-maint@nginx.com>",
      " ID           sha256:25a0ee122bb000ec1286aa01f6dd34c8e01fb1a2c730e723398c513093cdc2c8",
    ] {
      row(&rows, x);
    }

    assert!(rows[23].ends_with("── copy | esc close ──"), "{}", rows[23]);
  }
}
