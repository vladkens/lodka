// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! The VM tab: what `lodka status` shows, a row each, and the VM's state as its files say it.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::time::Duration;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, Row};

use super::App;
use super::theme::{FOLDER, dim, faint, text, warn};
use super::widgets::tilde;
use crate::dirs::{self, GIB, NO_ROSETTA, Settings};
use crate::{dockerd, proxy, share, ui};

/// Cells of a row's label: with the gap after it, the column of the info panel's values.
const LABEL: u16 = 8;

/// The VM, as its lock and its state file say.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Vm {
  Stopped,
  /// Its process runs, Docker in it not yet.
  Starting,
  Up,
  Asleep,
}

impl Vm {
  pub fn read() -> Vm {
    let state = fs::read_to_string(dirs::state_file()).unwrap_or_default();
    Vm::of(dirs::running().is_some(), state.trim())
  }

  /// The VM whose process holds its lock or not, with `state` in its state file.
  fn of(running: bool, state: &str) -> Vm {
    match (running, state) {
      (false, _) => Vm::Stopped,
      (true, dirs::ASLEEP) => Vm::Asleep,
      (true, dirs::UP) => Vm::Up,
      (true, _) => Vm::Starting,
    }
  }

  /// The state for the bottom line and the tab's first row.
  pub fn spans(self) -> Vec<Span<'static>> {
    match self {
      Vm::Stopped => vec![dim("○ "), text("stopped")],
      Vm::Starting => vec![Span::styled("● ", Color::Yellow), text("starting")],
      Vm::Up => vec![Span::styled("● ", Color::Green), text("running")],
      Vm::Asleep => vec![dim("● "), text("asleep")],
    }
  }
}

/// A row of the tab.
pub struct Field {
  label: &'static str,
  value: Vec<Span<'static>>,
  /// The file or folder on the Mac it is about, which `e` shows in Finder.
  pub path: Option<PathBuf>,
}

/// What the tab shows besides the state, read from the VM's files once a second.
#[derive(Default)]
pub struct Info {
  pub conf: Settings,
  /// Why lodka.conf doesn't read: the settings are the defaults then.
  bad: Option<String>,
  /// The Mac folders in the VM.
  pub folders: Vec<PathBuf>,
  /// The time since the VM booted, woke or went to sleep.
  since: Option<Duration>,
  /// Bytes the data disk takes on the Mac.
  pub used: u64,
  /// The shares as `lodka status` says them.
  shares: Vec<String>,
  rosetta: String,
  /// The proxy as `lodka status` says it, and whether dockerd uses one.
  proxy: (String, bool),
  /// The data disk, lodka.conf and lodka.log.
  files: [PathBuf; 3],
}

impl Info {
  pub fn read(vm: Vm) -> Info {
    let (conf, bad) = match Settings::load() {
      Ok(x) => (x, None),
      Err(e) => (Settings::default(), Some(e.to_string())),
    };

    let up = vm != Vm::Stopped;
    let since = fs::metadata(dirs::pid_file()).and_then(|x| x.modified()).ok();
    let home = share::home().unwrap_or_default();
    let shares = up.then(|| fs::read_to_string(dirs::shares_file()).ok()).flatten();
    let shares: Vec<String> = match shares {
      Some(x) => x.lines().map(String::from).collect(),
      None => share::describe(&conf.shares, &home),
    };

    let shares: Vec<String> =
      shares.iter().map(|x| x.strip_prefix("share: ").unwrap_or(x).to_string()).collect();
    let rosetta = up.then(|| fs::read_to_string(dirs::rosetta_file()).ok()).flatten();
    let rosetta = match rosetta {
      Some(x) => x.trim().to_string(),
      None if !conf.rosetta => "off".into(),
      None if lodka_vmm::rosetta::installed() => "on".into(),
      None => NO_ROSETTA.into(),
    };

    let daemon = fs::read_to_string(dockerd::daemon_file()).unwrap_or_default();
    let daemon = serde_json::from_str::<serde_json::Value>(&daemon);
    let proxy = match (conf.proxy, daemon.is_ok_and(|x| x.get("proxies").is_some())) {
      (false, _) => ("off".into(), false),
      (_, true) => ("daemon.json's".into(), true),
      _ => match proxy::describe() {
        Some(x) => (format!("the Mac's, {x}"), true),
        None => ("none on the Mac".into(), false),
      },
    };

    Info {
      bad,
      folders: shares.iter().filter_map(|x| folder(x)).collect(),
      since: since.and_then(|x| x.elapsed().ok()),
      used: fs::metadata(dirs::disk_file()).map(|x| x.blocks() * 512).unwrap_or(0),
      shares,
      rosetta,
      proxy,
      files: [dirs::disk_file(), dirs::conf_file(), dirs::log_file()],
      conf,
    }
  }

  /// The rows: the state and for how long, the sizes, Rosetta, the proxy, the shared folders,
  /// where the settings and the logs are.
  pub fn fields(&self, vm: Vm) -> Vec<Field> {
    let field = |label, value, path| Field { label, value, path };
    let plain = |label, value: String| field(label, vec![text(value)], None);
    let file = |label, i: usize| {
      let path: &PathBuf = &self.files[i];
      field(label, vec![Span::styled(tilde(path), FOLDER)], Some(path.clone()))
    };

    let mut state = vm.spans();
    match (vm, self.since.map(ui::span)) {
      (Vm::Up, Some(x)) => state.push(dim(format!("  up {x}"))),
      (Vm::Asleep, Some(x)) => state.push(dim(format!("  for {x}"))),
      _ => {}
    }

    let used = self.used as f64 / GIB as f64;
    let disk = format!("{} GiB, {used:.1} GiB used", self.conf.disk);
    let rosetta = match self.rosetta.as_str() {
      "on" => text("on"),
      "off" => dim("off"),
      x => Span::styled(x.to_string(), Color::Yellow),
    };

    let (proxy, on) = &self.proxy;
    let proxy = if *on { text(proxy.clone()) } else { dim(proxy.clone()) };
    let mut out = vec![
      field("State", state, None),
      plain("CPUs", self.conf.cpus.to_string()),
      plain("Memory", format!("{} GiB", self.conf.memory)),
      field("Disk", vec![text(disk)], Some(self.files[0].clone())),
      field("Rosetta", vec![rosetta], None),
      field("Proxy", vec![proxy], None),
    ];

    out.extend(self.shares.iter().map(|x| match folder(x) {
      Some(path) => {
        let how = x[path.as_os_str().len()..].to_string();
        field("Folder", vec![Span::styled(tilde(&path), FOLDER), text(how)], Some(path))
      }
      None => field("Folder", vec![dim(x.clone())], None),
    }));

    let mut settings = file("Settings", 1);
    settings.value.extend(self.bad.iter().map(|x| warn(format!("  {x}"))));
    out.extend([settings, file("Logs", 2)]);
    out
  }
}

#[cfg(test)]
impl Info {
  /// A VM's files as a test has them: the defaults, the home and /tmp shared.
  pub fn sample() -> Info {
    let shares =
      ["/Users/me, read-write, Library and dot names hidden", "/private/tmp, read-write"];
    Info {
      folders: vec!["/Users/me".into(), "/private/tmp".into()],
      since: Some(Duration::from_secs(3 * 3600 + 12 * 60)),
      used: 3 * GIB + GIB / 5,
      shares: shares.map(String::from).to_vec(),
      rosetta: "on".into(),
      proxy: ("none on the Mac".into(), false),
      files: [
        "/Users/me/.local/share/lodka/data.img",
        "/Users/me/.config/lodka/lodka.conf",
        "/Users/me/.local/state/lodka/lodka.log",
      ]
      .map(PathBuf::from),
      ..Info::default()
    }
  }
}

/// The folder of a share as `lodka status` says it: `/Users/me, read-write`.
fn folder(share: &str) -> Option<PathBuf> {
  let at = share.rfind(", read-")?;
  Some(PathBuf::from(&share[..at]))
}

impl App {
  pub fn draw_vm(&mut self, f: &mut Frame, inner: Rect) {
    let rows = self.info.fields(self.vm).into_iter().enumerate().map(|(i, x)| {
      let value = match self.busy.get(&i.to_string()) {
        Some(doing) => vec![faint(*doing)],
        None => x.value,
      };

      Row::new(vec![Cell::from(faint(x.label)), Cell::from(Line::from(value))])
    });

    let rows: Vec<Row> = rows.collect();
    self.draw_rows(f, inner, &[LABEL], vec![], rows);
  }
}

#[cfg(test)]
mod tests {
  use ratatui::crossterm::event::KeyCode;
  use ratatui::style::Modifier;

  use super::super::tests::{app, cell_of, color_of, press, row, said, screen};
  use super::super::theme::{DIM, TEXT};
  use super::super::{Action, Job, What};
  use super::*;

  #[test]
  fn reads_the_vm_from_its_lock_and_state() {
    for (running, state, want) in [
      (false, "", Vm::Stopped),
      (false, "up", Vm::Stopped),
      (true, "", Vm::Starting),
      (true, "up", Vm::Up),
      (true, "asleep", Vm::Asleep),
      (true, "else", Vm::Starting),
    ] {
      assert_eq!(Vm::of(running, state), want, "{running} {state}");
    }

    assert_eq!(
      folder("/Users/me, read-write, Library and dot names hidden"),
      Some("/Users/me".into())
    );
    assert_eq!(folder("/Volumes/a, b, read-only"), Some("/Volumes/a, b".into()));
    assert_eq!((folder("none"), folder("share x: not an absolute path")), (None, None));
  }

  #[test]
  fn shows_what_status_shows() {
    let mut a = app();
    press(&mut a, &[KeyCode::Char('5')]);
    let rows = screen(&mut a, 100);
    let want = [
      " State     ● running  up 3h 12m",
      " CPUs      2",
      " Memory    4 GiB",
      " Disk      64 GiB, 3.2 GiB used",
      " Rosetta   on",
      " Proxy     none on the Mac",
      " Folder    /Users/me, read-write, Library and dot names hidden",
      " Folder    /private/tmp, read-write",
      " Settings  /Users/me/.config/lodka/lodka.conf",
      " Logs      /Users/me/.local/state/lodka/lodka.log",
    ];
    for (i, x) in want.iter().enumerate() {
      assert_eq!(rows[2 + i].trim_end(), *x);
    }

    assert!(rows[23].ends_with("── ? | space stop ──"), "{}", rows[23]);

    // one hand with the info panel: its labels' case and faint, the column of its values
    press(&mut a, &[KeyCode::Char('1'), KeyCode::Down, KeyCode::Char('i')]);
    let panel = screen(&mut a, 100);
    assert_eq!(row(&panel, " Image ").find("alpine"), rows[2].find("● running"));
    let label = cell_of(&mut a, " Image ", "Image").style();
    press(&mut a, &[KeyCode::Char('5')]);
    assert_eq!(cell_of(&mut a, "CPUs ", "CPUs").style(), label);
    press(&mut a, &[KeyCode::Down]);
    assert!(cell_of(&mut a, "State ", "State").modifier.contains(Modifier::DIM));
    for (mark, text, want) in [
      ("State ", "●", Color::Green),
      ("State ", "up 3h", DIM),
      ("Proxy ", "none", DIM),
      ("Folder ", "/Users/me", FOLDER),
      ("Folder ", ", read-write", TEXT),
      ("Settings ", "/Users", FOLDER),
    ] {
      assert_eq!(color_of(&mut a, mark, text), want, "{mark} {text}");
    }

    // asleep, stopped, booting; no Rosetta, a proxy, a lodka.conf that doesn't read
    for (vm, want) in [
      (Vm::Asleep, " State     ● asleep  for 3h 12m"),
      (Vm::Stopped, " State     ○ stopped"),
      (Vm::Starting, " State     ● starting"),
    ] {
      a.vm = vm;
      assert_eq!(screen(&mut a, 100)[2].trim_end(), want);
    }

    assert_eq!(color_of(&mut a, "State ", "●"), Color::Yellow);
    a.info.rosetta = NO_ROSETTA.into();
    a.info.proxy = ("the Mac's, HTTP proxy.corp:3128".into(), true);
    a.info.bad = Some("lodka.conf: not a positive number: cpus = no".into());
    a.info.shares = vec!["none".into()];
    let rows = screen(&mut a, 120);
    assert_eq!(
      color_of(&mut a, "Rosetta ", "not installed: softwareupdate --install-rosetta"),
      Color::Yellow
    );
    assert_eq!(color_of(&mut a, "Proxy ", "the Mac's, HTTP proxy.corp:3128"), TEXT);
    assert_eq!(color_of(&mut a, "Settings ", "lodka.conf: not a positive number"), Color::Red);
    assert_eq!(row(&rows, " Folder ").trim_end(), " Folder    none");
  }

  #[test]
  fn starts_and_stops_the_vm() {
    let mut a = app();
    press(&mut a, &[KeyCode::Char('5')]);
    let stop = Job { what: What::StopVm, name: "the VM".into(), rows: vec!["0".into()] };

    // it stops once asked, with what runs in it
    assert_eq!(press(&mut a, &[KeyCode::Char(' ')]), Action::None);
    assert_eq!(said(&a), "Stop the VM?: 8 running containers stop with it");
    row(&screen(&mut a, 100), "── enter stop | esc cancel ─╯");
    assert_eq!(
      press(&mut a, &[KeyCode::Esc, KeyCode::Char(' '), KeyCode::Enter]),
      Action::Job(stop.clone())
    );
    a.containers.clear();
    press(&mut a, &[KeyCode::Char(' ')]);
    assert_eq!(said(&a), "Stop the VM?: No container runs in it");
    press(&mut a, &[KeyCode::Esc]);

    // from any row; while it stops the state says so and takes no other
    let keys = [KeyCode::Char('G'), KeyCode::Char(' '), KeyCode::Enter];
    assert_eq!(press(&mut a, &keys), Action::Job(stop.clone()));
    a.busy.insert("0".into(), stop.doing());
    assert_eq!(screen(&mut a, 100)[2].trim_end(), " State     stopping…");
    assert_eq!(press(&mut a, &[KeyCode::Char(' ')]), Action::None);
    assert!(a.window.is_none());
    a.busy.clear();

    for (vm, hint, want) in [
      (Vm::Stopped, "space start", Action::StartVm),
      (Vm::Starting, "space stop", Action::Job(stop)),
      // the key itself wakes it
      (Vm::Asleep, "space wake", Action::None),
    ] {
      a.vm = vm;
      assert!(screen(&mut a, 100)[23].contains(hint), "{hint}");
      let got = press(&mut a, &[KeyCode::Char(' ')]);
      let got = if a.window.is_some() { press(&mut a, &[KeyCode::Enter]) } else { got };
      assert_eq!(got, want, "{vm:?}");
    }

    assert!(a.link.wanted);

    // the keys of the lists do nothing here
    for key in ['r', 'd', 's', 'i', 'o', 'x', 'c', 'l'] {
      assert_eq!(press(&mut a, &[KeyCode::Char(key)]), Action::None, "{key}");
      assert!(a.window.is_none() && a.msg.content.is_empty());
    }
  }

  #[test]
  fn shows_a_folder_or_a_file_in_finder() {
    let dir = std::env::temp_dir().join(format!("lodka-tui-vm-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("lodka.log"), "").unwrap();
    let mut a = app();
    a.info.shares = vec![format!("{}, read-only", dir.display()), "share x: no such folder".into()];
    a.info.files = [dir.join("data.img"), dir.join("lodka.conf"), dir.join("lodka.log")];
    press(&mut a, &[KeyCode::Char('5')]);

    // the state, a size and a folder that isn't one have nothing to show
    let rows = [
      "State", "CPUs", "Memory", "Disk", "Rosetta", "Proxy", "Folder", "Folder", "Settings", "Logs",
    ];
    for (i, label) in rows.iter().enumerate() {
      let want = match (i, *label) {
        (6, _) => Action::Reveal(dir.clone()),
        (_, "Logs") => Action::Reveal(dir.join("lodka.log")),
        _ => Action::None,
      };

      // the hint is there for a row with a folder or a file
      let hint = screen(&mut a, 100)[23].contains("Finder");
      assert_eq!(hint, [3, 6, 8, 9].contains(&i), "{label}");
      assert_eq!(press(&mut a, &[KeyCode::Char('e')]), want, "{label}");
      let why = said(&a);
      assert_eq!(
        why.starts_with("Cannot show ") && why.ends_with(": It is not there"),
        ["Disk", "Settings"].contains(label),
        "{label}: {why}"
      );
      press(&mut a, &[KeyCode::Esc, KeyCode::Down]);
    }

    std::fs::remove_dir_all(&dir).unwrap();
  }
}
