// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! Terminal UI, what `lodka` alone opens: the containers by Compose project, the images, the
//! volumes, what can be cleaned and the VM, a tab each, with the look and the keys of
//! vladkens/dudl and vladkens/macmon. Requests to Docker run on threads of their own; this one
//! draws and reads keys. A connection to Docker keeps the VM awake, so the UI holds one only
//! while something runs or the person is at it (`App::step`).

mod choices;
mod cleanup;
mod containers;
mod docker;
mod images;
mod layers;
mod line;
mod logs;
mod page;
mod projects;
mod vm;
mod volumes;
mod widgets;

use std::collections::HashMap;
use std::io::{self, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use choices::Choices;
use docker::{Container, Df, Docker, Image, ImageInspect, Inspect, Prune, Sample, Top, Volume};
use layers::ImagePage;
use logs::Logs;
use page::{Page, Part};
use ratatui::crossterm::cursor::Show;
use ratatui::crossterm::event::{
  self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
  Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
  EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::layout::{Constraint, Flex, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, Clear, Padding, Paragraph, Row};
use ratatui::{DefaultTerminal, Frame};
use vm::Vm;
use widgets::{
  DIM, List, SELECTED, SIZE, TEXT, centered, dim, faint, fit, fmt_size, frame, heading, hints, key,
  latin, left, right, rule, text, warn, wrapped,
};

use crate::dirs;

/// How long the UI keeps its connection to Docker after the last key or click with nothing
/// running: the VM's own sleep time counts from when it lets go.
const HOLD: Duration = Duration::from_secs(60);
/// How long past its sleep time a VM awake means someone else uses it: the moments before the
/// guest says it idles, and its power off.
const GRACE: Duration = Duration::from_secs(30);
/// How often the running containers' CPU and memory are read.
const STATS: Duration = Duration::from_secs(2);
/// Rows the selection moves for one step of the wheel.
const WHEEL: usize = 3;
/// How long a window that Enter opened takes no Enter, from it or the Enter before: a held key
/// would answer it. macOS repeats a key after 0.23 to 1.8 s, as "Delay until repeat" is set;
/// this covers all but the two longest, where a key held that long is meant.
const HELD: Duration = Duration::from_millis(1100);
/// What a shell in a container runs: bash where the image has it.
const SHELL: &str = "if command -v bash >/dev/null 2>&1; then exec bash; else exec sh; fi";
const TABS: [(Tab, &str); 5] = [
  (Tab::Containers, "Containers"),
  (Tab::Projects, "Projects"),
  (Tab::Images, "Images"),
  (Tab::Volumes, "Volumes"),
  (Tab::Vm, "VM"),
];
/// The help window: the keys of the tab it opens on, then those of every tab.
fn tab_keys(tab: Tab) -> &'static [(&'static str, &'static str)] {
  match tab {
    Tab::Containers => &[
      ("enter", "open: logs, env, processes, info"),
      ("space", "start or stop"),
      ("r", "restart"),
      ("x", "shell"),
      ("d", "delete"),
      ("o", "the published port in the browser"),
      ("e", "the project's folder in Finder"),
      ("/", "find by name, project or image"),
      ("i", "details"),
      ("c", "copy the name"),
    ],
    Tab::Projects => &[
      ("enter", "open: its containers, volumes, networks"),
      ("space", "start or stop its containers"),
      ("r", "restart them"),
      ("d", "delete them and its network"),
      ("e", "its folder in Finder"),
      ("/", "find by name"),
      ("c", "copy the name"),
    ],
    Tab::Images => &[
      ("enter", "open: layers, env, info"),
      ("d", "delete"),
      ("c", "copy the name"),
      ("/", "find by name"),
    ],
    Tab::Volumes => &[
      ("x", "shell in a container that has it"),
      ("d", "delete"),
      ("c", "copy the name"),
      ("/", "find by name"),
    ],
    Tab::Vm => &[("e", "the folder or file in Finder"), ("enter", "clean what can go of the disk")],
  }
}

const EVERY_TAB: &[(&str, &str)] = &[
  ("1-5", "tabs"),
  ("g G", "the first row, the last"),
  ("s S", "sort by the next column, turn the order"),
  ("q", "quit"),
];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Tab {
  Containers,
  Projects,
  Images,
  Volumes,
  Vm,
}

impl Tab {
  /// The columns its table sorts by, left to right.
  fn columns(self) -> &'static [Sort] {
    match self {
      Tab::Containers => &[Sort::Name, Sort::Cpu, Sort::Mem, Sort::Project],
      Tab::Projects => &[Sort::Name, Sort::Cpu, Sort::Mem],
      _ => &[Sort::Age, Sort::Size, Sort::Name, Sort::Used],
    }
  }
}

/// The column a table is sorted by.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Sort {
  Size,
  Name,
  Age,
  /// What containers use first, by the container.
  Used,
  /// The containers of a project first, by project.
  Project,
  Cpu,
  Mem,
}

impl Sort {
  /// The next sortable column of `tab`'s table, left to right, from the last to the first.
  fn next(self, tab: Tab) -> Self {
    let cols = tab.columns();
    let at = cols.iter().position(|&x| x == self).map_or(0, |i| i + 1);
    cols[at % cols.len()]
  }

  /// A header's text: the sorted column with its order, turned with `rev`. Sizes and loads go
  /// down, the rest up.
  fn head(self, rev: bool, of: Option<Sort>, name: &str) -> Span<'static> {
    let down = matches!(of, Some(Sort::Size | Sort::Cpu | Sort::Mem)) != rev;
    let (color, name) = match of {
      Some(x) if self == x => (TEXT, format!("{name} {}", if down { "↓" } else { "↑" })),
      _ => (DIM, name.into()),
    };

    Span::styled(name, Style::new().fg(color).add_modifier(Modifier::BOLD))
  }
}

/// What a key asks for that the app's state alone can't do.
#[derive(Debug, PartialEq)]
pub enum Action {
  None,
  Quit,
  Job(Job),
  Reveal(PathBuf),
  Copy(String),
  /// The Mac's port to open in the browser.
  Browse(u16),
  /// A shell in the container of this id, in this folder of it; and what a window calls it.
  Shell(String, Option<String>, String),
}

/// What a key asks of Docker, or of the VM, done on a thread of its own.
#[derive(Clone, Debug, PartialEq)]
pub struct Job {
  what: What,
  /// What a message calls it.
  name: String,
  /// The rows that say it is being done, by their keys.
  rows: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
enum What {
  /// Containers by id, in the order to start them.
  Start(Vec<String>),
  /// In the waves to stop them, as Compose does: what depends on a service before it.
  Stop(Vec<Vec<String>>),
  Restart(Vec<String>),
  /// Containers in such waves, the networks of their project, and volumes by name.
  Remove(Vec<Vec<String>>, Option<String>, Vec<String>),
  /// A tag, or the id of an image without one.
  RemoveImage(String),
  RemoveVolume(String),
  /// What goes, and the bytes the build cache takes by itself.
  Clean(Vec<Prune>, u64),
}

impl Job {
  /// What its rows say while it runs.
  fn doing(&self) -> &'static str {
    match self.what {
      What::Start(_) => "starting…",
      What::Stop(_) => "stopping…",
      What::Restart(_) => "restarting…",
      What::Remove(..) | What::RemoveImage(_) | What::RemoveVolume(_) => "deleting…",
      What::Clean(..) => "cleaning…",
    }
  }

  /// Does it; what to say once done, nothing when the rows say it themselves.
  fn run(&self, d: &Docker) -> io::Result<String> {
    let name = &self.name;
    match &self.what {
      What::Start(ids) => ids.iter().try_for_each(|x| d.start(x)).map(|()| String::new()),
      What::Stop(waves) => {
        waves.iter().try_for_each(|x| d.each(x, Docker::stop)).map(|()| String::new())
      }
      What::Restart(ids) => ids.iter().try_for_each(|x| d.restart(x)).map(|()| String::new()),
      What::Remove(waves, project, volumes) => {
        waves.iter().try_for_each(|x| d.each(x, Docker::remove))?;
        project.iter().try_for_each(|x| d.remove_networks(x))?;
        volumes.iter().try_for_each(|x| d.remove_volume(x))?;
        Ok(match volumes.len() {
          0 => format!("Deleted {name}"),
          n => format!("Deleted {name} with {n} {}", widgets::plural(n, "volume")),
        })
      }
      What::RemoveImage(x) => d.remove_image(x).map(|()| format!("Deleted {name}")),
      What::RemoveVolume(x) => d.remove_volume(x).map(|()| format!("Deleted {name}")),
      What::Clean(kinds, cache) => {
        // for the build cache dockerd counts the layers images still hold: `cache` is without
        let freed = |x| d.prune(x).map(|n| if x == Prune::Build { *cache } else { n });
        let freed = kinds.iter().try_fold(0, |sum, &x| freed(x).map(|n| sum + n))?;
        Ok(format!("Cleaned {name}, freed {}", fmt_size(freed)))
      }
    }
  }

  /// What it does, in a word.
  fn verb(&self) -> &'static str {
    match self.what {
      What::Start(_) => "start",
      What::Stop(_) => "stop",
      What::Restart(_) => "restart",
      What::Remove(..) | What::RemoveImage(_) | What::RemoveVolume(_) => "delete",
      What::Clean(..) => "clean",
    }
  }
}

type Lists = (Vec<Container>, Vec<Image>, Vec<Volume>);

/// What the threads that talk to Docker send back.
enum Msg {
  /// Docker's events come on connection `n`: nothing is missed from now on.
  Linked(u64),
  /// An event on connection `n` changed what the lists show.
  Changed(u64),
  /// Connection `n` to the events closed.
  Gone(u64),
  Lists(io::Result<Lists>),
  Df(io::Result<Df>),
  Stats(Vec<(String, Sample)>),
  /// What Docker says of the container of id, for its page.
  Inspect(String, io::Result<Inspect>),
  Top(String, io::Result<Top>),
  /// The steps of the image of id, the last first, and what else Docker says of it.
  Image(String, io::Result<(Vec<docker::Step>, ImageInspect)>),
  Done(Job, io::Result<String>),
}

/// What the UI does next about its connection to Docker.
#[derive(Debug, PartialEq)]
enum Step {
  Stay,
  Connect,
  LetGo,
}

/// The connection to Docker's events, which the UI holds only while it is of use.
struct Link {
  /// The open connection, shut to let go.
  events: Option<UnixStream>,
  /// Docker's events came on it: what is read from then on misses nothing after it.
  linked: bool,
  /// The number of the last connection: an older one's messages are dropped.
  n: u64,
  /// The last key or click, or when the UI last connected.
  used: Instant,
  /// When the UI let go, or lost the connection.
  left: Option<Instant>,
  /// It was Docker that ended the events or didn't answer, not the UI that let go.
  lost: bool,
  /// A key or a click came with no connection, or the VM woke for someone else.
  wanted: bool,
  /// It looked again by itself since the last key and found nothing running: not twice.
  looked: bool,
}

/// Where the last frame put what a click hits.
#[derive(Default)]
struct Hits {
  tabs: Vec<(Tab, Rect)>,
  /// The parts of a page.
  parts: Vec<(Part, Rect)>,
  heads: Vec<(Sort, Rect)>,
  rows: Rect,
  /// The open window's buttons, which a click presses: the jobs', then No's.
  answers: Vec<Rect>,
  /// The open window, or the help.
  window: Rect,
}

/// What makes the window a button opens, as the app is then.
/// A window over the screen, the same for all there is to ask or to say, as dudl's dialog: a
/// question before a job, or a notice of why something was not done.
pub struct Window {
  /// What it asks, `Delete container?`, or what was not done, `Cannot delete`: no name in it.
  title: String,
  /// What to know, in words; `{size}` and `{data}` in it are the sizes, lit.
  text: String,
  /// The size of what goes; empty until Docker measured it.
  size: String,
  /// The size of what the second button deletes besides, as `size`.
  data: String,
  /// What its buttons do before No, as they say it; none in a notice.
  jobs: Vec<(&'static str, Job)>,
  /// The selected button: the first, which does it, when it opens.
  button: usize,
}

impl Window {
  /// The question before `job`, which the button `verb` answers.
  pub fn ask(title: &str, text: String, size: String, verb: &'static str, job: Job) -> Window {
    let (title, jobs) = (title.into(), vec![(verb, job)]);
    Window { title, text, size, data: String::new(), jobs, button: 0 }
  }

  /// Why what a key asked for was not done.
  pub fn notice(title: &str, text: String) -> Window {
    let (size, data) = (String::new(), String::new());
    Window { title: title.into(), text, size, data, jobs: vec![], button: 0 }
  }

  /// Another button before No, `verb`, that does `job` instead.
  pub fn or(mut self, verb: &'static str, job: Job) -> Window {
    self.jobs.push((verb, job));
    self
  }

  /// The job its first button does.
  fn what(&self) -> Option<&What> {
    self.jobs.first().map(|x| &x.1.what)
  }

  /// The last button: No, or a notice's OK.
  fn last(&self) -> usize {
    self.jobs.len()
  }
}

pub struct App {
  docker: Docker,
  tx: Sender<Msg>,
  rx: Receiver<Msg>,
  tab: Tab,
  /// The VM as its files say, and the settings and folders its tab shows.
  vm: Vm,
  info: vm::Info,
  /// The time ages count from, in seconds since 1970.
  at: i64,
  containers: Vec<Container>,
  images: Vec<Image>,
  volumes: Vec<Volume>,
  /// What takes the disk; dockerd takes a while to measure it, so it comes after the lists.
  df: Option<Df>,
  /// The lists were read from the running VM.
  loaded: bool,
  /// The last sample of each running container, and its load since the one before.
  stats: HashMap<String, (Sample, Option<f64>)>,
  lists: [List; 5],
  /// Rows of a page, in the last frame.
  page: usize,
  /// Lines of a project's page under the top line, in the last frame: its volumes and networks
  /// are rows when they fit.
  room: u16,
  /// What the person chose that the next run keeps: the logs' wrap and times, each tab's order.
  chosen: Choices,
  /// The file the choices are kept in, with what it has; none in tests.
  kept: Option<(PathBuf, Choices)>,
  /// The rows a job works on, with what they say meanwhile.
  busy: HashMap<String, &'static str>,
  jobs: usize,
  /// A read of the lists is on its way; another follows it when something changed meanwhile.
  reading: bool,
  stale: bool,
  /// The last read of the lists or of the disk usage failed: a key reads again.
  failed: bool,
  /// The disk usage is read apart, and only for what shows it: dockerd walks every volume and
  /// layer for it, seconds on a big store. `unmeasured`: the lists changed since.
  measuring: bool,
  unmeasured: bool,
  sampling: bool,
  sampled: Instant,
  link: Link,
  window: Option<Window>,
  /// Where a click opened the window, which may come up under the pointer.
  opened: Option<Position>,
  /// When Enter opened the window.
  entered: Option<Instant>,
  msg: Span<'static>,
  hits: Hits,
  /// The info panel under the containers, while it is open; it follows the selection.
  panel: bool,
  help: bool,
  /// The container page open over the tabs: its logs, and what else it shows.
  logs: Option<Logs>,
  /// The project whose page is open over the Containers tab, and that tab's selection to put
  /// back when it closes.
  project: Option<(String, List)>,
  inside: Page,
  /// The image page open over the Images tab: its layers, environment and details.
  image: Option<ImagePage>,
  /// What `/` finds on each tab, whether it is being typed, and what it found before: Esc
  /// while typing goes back to that.
  find: [String; 5],
  typing: bool,
  before: String,
}

impl App {
  fn new(docker: Docker, vm: Vm, info: vm::Info, now: Instant) -> Self {
    let (tx, rx) = mpsc::channel();
    // the start is the person at the UI: a sleeping VM wakes for it
    let link = Link {
      events: None,
      linked: false,
      n: 0,
      used: now,
      left: None,
      lost: false,
      wanted: true,
      looked: false,
    };
    Self {
      docker,
      tx,
      rx,
      tab: if vm == Vm::Stopped { Tab::Vm } else { Tab::Containers },
      vm,
      info,
      at: wall(),
      containers: vec![],
      images: vec![],
      volumes: vec![],
      df: None,
      loaded: false,
      stats: HashMap::new(),
      lists: Default::default(),
      page: 10,
      room: u16::MAX,
      chosen: Choices::default(),
      kept: None,
      busy: HashMap::new(),
      jobs: 0,
      reading: false,
      stale: false,
      failed: false,
      measuring: false,
      unmeasured: false,
      sampling: false,
      sampled: now,
      link,
      window: None,
      msg: Span::default(),
      opened: None,
      entered: None,
      hits: Hits::default(),
      panel: false,
      help: false,
      logs: None,
      project: None,
      inside: Page::default(),
      image: None,
      find: Default::default(),
      typing: false,
      before: String::new(),
    }
  }

  /// Starts with the choices kept in `file`, and keeps there those the person makes next.
  fn keep_in(&mut self, file: PathBuf) {
    self.chosen = Choices::load(&file);
    self.kept = Some((file, self.chosen.clone()));
  }

  /// Writes the person's choices to their file once they changed, over what another UI kept
  /// there meanwhile. One that can't be written stays for this run, and is not tried again until
  /// the next change.
  fn keep(&mut self) {
    let Some((file, saved)) = &mut self.kept else { return };
    if *saved != self.chosen {
      let all = self.chosen.over(saved, Choices::load(file));
      *saved = self.chosen.clone();
      let _ = all.save(file);
    }
  }

  // MARK: Docker

  /// Containers whose processes are there: the VM is awake for them anyway.
  fn running(&self) -> usize {
    self.containers.iter().filter(|x| x.up()).count()
  }

  /// What to do about the connection to Docker at `now`. An open one keeps the VM awake, so with
  /// nothing running the UI holds it for `HOLD` after the last key or click, then asks nothing
  /// until a key, a click, or the VM awake for someone else. With sleep off it just holds.
  fn step(&self, now: Instant) -> Step {
    let held = self.link.events.is_some();
    let sleep = self.info.conf.sleep;
    match self.vm {
      Vm::Stopped if held => Step::LetGo,
      Vm::Stopped => Step::Stay,
      _ if held => {
        let idle = now.saturating_duration_since(self.link.used) >= HOLD;
        let busy = self.running() > 0 || self.jobs > 0 || self.reads();
        if idle && !busy && sleep.is_some() { Step::LetGo } else { Step::Stay }
      }
      // Docker isn't up yet: the VM's state says when
      Vm::Starting => Step::Stay,
      _ if self.link.wanted => Step::Connect,
      Vm::Up => {
        let Some(t) = self.link.left else { return Step::Stay };
        let wait = match sleep {
          // awake anyway, with sleep off or a container running: Docker itself ended the events
          // or didn't answer, and is asked until it does
          None => GRACE,
          Some(_) if self.running() > 0 => GRACE,
          // else one look: a look keeps the VM awake too, and two UIs would take each other's
          // for a use
          Some(_) if self.link.looked => return Step::Stay,
          Some(_) if self.link.lost => GRACE,
          // awake past its sleep time: someone else keeps it up, and may have started containers
          Some(x) => x + GRACE,
        };

        if now.saturating_duration_since(t) >= wait { Step::Connect } else { Step::Stay }
      }
      Vm::Asleep => Step::Stay,
    }
  }

  /// A key or a click: the person is at the UI, which asks Docker again if it had let go.
  fn touch(&mut self, now: Instant) {
    (self.link.used, self.link.looked) = (now, false);
    self.link.wanted = self.link.events.is_none();
    if self.failed && !self.link.wanted {
      self.read();
    }
  }

  /// The VM's state as its files say now. One awake again for someone else is read again; a
  /// stopped one has nothing to show.
  fn see(&mut self, vm: Vm) {
    if vm == self.vm {
      return;
    }

    self.link.looked = false;
    if vm == Vm::Up && self.link.events.is_none() {
      self.link.wanted = true;
    }

    if vm == Vm::Stopped {
      (self.containers, self.images, self.volumes) = (vec![], vec![], vec![]);
      (self.df, self.loaded) = (None, false);
      self.stats.clear();
    }

    self.vm = vm;
  }

  /// Connects to Docker's events, then reads everything once they come: no change is missed
  /// between the two. The request waits on its thread while a sleeping VM wakes.
  fn connect(&mut self, now: Instant) {
    // nobody asked for it: the UI's own look
    self.link.looked = !self.link.wanted;
    (self.link.wanted, self.link.used) = (false, now);
    let stream = self.docker.dial().and_then(|s| Ok((s.try_clone()?, s)));
    let (mine, s) = match stream {
      Ok(x) => x,
      Err(e) => {
        (self.link.left, self.link.lost) = (Some(now), true);
        self.msg = warn(format!("Docker's socket: {e}"));
        return;
      }
    };

    self.link.n += 1;
    (self.link.events, self.link.linked, self.link.lost) = (Some(mine), false, false);
    let (n, tx) = (self.link.n, self.tx.clone());
    thread::spawn(move || {
      if let Ok(lines) = docker::events(s) {
        let _ = tx.send(Msg::Linked(n));
        for line in lines.map_while(Result::ok) {
          if docker::matters(&line) && tx.send(Msg::Changed(n)).is_err() {
            return;
          }
        }
      }

      let _ = tx.send(Msg::Gone(n));
    });
  }

  fn let_go(&mut self, now: Instant) {
    if let Some(s) = self.link.events.take() {
      let _ = s.shutdown(Shutdown::Both);
    }

    (self.link.linked, self.link.left) = (false, Some(now));
  }

  /// Reads the lists on a thread, the disk usage after them; once more when asked meanwhile.
  fn read(&mut self) {
    if self.reading {
      self.stale = true;
      return;
    }

    (self.reading, self.stale) = (true, false);
    let (d, tx, at) = (self.docker.clone(), self.tx.clone(), self.at);
    thread::spawn(move || {
      let lists = || Ok((d.containers(at)?, d.images()?, d.volumes()?));
      let _ = tx.send(Msg::Lists(lists()));
    });
  }

  /// The lists as Docker has them now: the numbers of what stopped go, logs that ended read on
  /// when their container runs, the disk usage is measured again.
  fn listed(&mut self, (containers, images, volumes): Lists) {
    (self.containers, self.images, self.volumes) = (containers, images, volumes);
    self.loaded = true;
    self.link.looked &= self.running() == 0;

    let up = |id: &String| self.containers.iter().any(|x| x.id == *id && x.up());
    self.stats = std::mem::take(&mut self.stats).into_iter().filter(|x| up(&x.0)).collect();
    self.follow_logs();
    self.unmeasured = true;

    // the page's container may have started, stopped or changed
    self.inspect_page();

    // a project's page closes once the project has no container left
    let name = self.project.as_ref().map(|x| x.0.as_str());
    if name.is_some() && !self.containers.iter().any(|c| c.project() == name) {
      self.close_project();
    }
  }

  /// Whether what shows has sizes that only Docker's disk usage gives: the images' sums, the
  /// volumes, the cleans, what a container wrote in the dialog before it goes.
  fn sized(&self) -> bool {
    match self.tab {
      Tab::Projects | Tab::Images | Tab::Volumes | Tab::Vm => true,
      Tab::Containers => {
        let removes = matches!(self.window.as_ref().and_then(Window::what), Some(What::Remove(..)));
        removes || self.project.is_some()
      }
    }
  }

  /// Reads the disk usage on a thread of its own, so the lists never wait for it.
  fn measure(&mut self) {
    (self.measuring, self.unmeasured) = (true, false);
    let (d, tx) = (self.docker.clone(), self.tx.clone());
    thread::spawn(move || _ = tx.send(Msg::Df(d.df())));
  }

  /// Whether a read of Docker is on its way.
  fn reads(&self) -> bool {
    self.reading || self.measuring
  }

  /// Whether the lists and the disk usage are Docker's as of its last event: none being read,
  /// none due. A clean goes by what Docker has when asked, so its dialog is of then or waits.
  pub fn settled(&self) -> bool {
    self.link.linked && !self.reads() && !self.unmeasured && !self.failed
  }

  /// Whether the open window is a clean's.
  fn cleaning(&self) -> bool {
    matches!(self.window.as_ref().and_then(Window::what), Some(What::Clean(..)))
  }

  /// A window asked before the disk usage was read says the size now, of what it names.
  fn fill_size(&mut self) {
    let data = match self.window.as_ref().and_then(|x| x.jobs.get(1)).map(|x| &x.1.what) {
      Some(What::Remove(_, _, volumes)) => self.volumes_size(volumes),
      _ => String::new(),
    };

    let size = match self.window.as_ref().and_then(Window::what) {
      Some(What::Remove(waves, ..)) => containers::written(self.df.as_ref(), &waves.concat()),
      Some(What::RemoveVolume(name)) => {
        let row = self.all_volume_rows().into_iter().find(|x| x.name == *name);
        row.and_then(|x| x.size).map(fmt_size).unwrap_or_default()
      }
      _ => return,
    };

    if let Some(x) = &mut self.window {
      (x.size, x.data) = (size, data);
    }
  }

  /// A clean's open window names what goes as the lists are now, or says that nothing is left.
  fn renew(&mut self) {
    if self.cleaning() && self.settled() {
      let button = self.window.as_ref().map_or(0, |x| x.button);
      let keep = |x: Window| Window { button: button.min(x.last()), ..x };
      self.window = self.ask_clean().map(keep);
    }
  }

  /// Says why what was asked for was not done: in a window, or on the bottom line under one
  /// that is open already.
  pub fn refuse(&mut self, title: &str, why: String) {
    match self.window {
      None => (self.window, self.opened) = (Some(Window::notice(title, why)), None),
      Some(_) => self.msg = warn(format!("{title}: {why}")),
    }
  }

  /// Reads the CPU time and memory of the running containers on a thread.
  fn sample(&mut self, now: Instant) {
    (self.sampling, self.sampled) = (true, now);
    let ids: Vec<String> =
      self.containers.iter().filter(|x| x.up()).map(|x| x.id.clone()).collect();
    let (d, tx) = (self.docker.clone(), self.tx.clone());
    thread::spawn(move || {
      let read = |id: String| d.stats(&id).ok().map(|x| (id, x));
      let _ = tx.send(Msg::Stats(ids.into_iter().filter_map(read).collect()));
    });
  }

  /// Runs a job on a thread; its rows say what is being done until it ends.
  pub fn spawn(&mut self, job: Job) {
    self.jobs += 1;
    self.busy.extend(job.rows.iter().map(|x| (x.clone(), job.doing())));
    let (d, tx) = (self.docker.clone(), self.tx.clone());
    thread::spawn(move || {
      let res = job.run(&d);
      let _ = tx.send(Msg::Done(job, res));
    });
  }

  fn take(&mut self, msg: Msg, now: Instant) {
    match msg {
      Msg::Linked(n) | Msg::Changed(n) if n == self.link.n => {
        self.link.linked = self.link.events.is_some();
        self.read();
      }
      // Docker ended them: the UI's own letting go takes the connection first
      Msg::Gone(n) if n == self.link.n && self.link.events.is_some() => {
        self.let_go(now);
        self.link.lost = true;
      }
      Msg::Linked(_) | Msg::Changed(_) | Msg::Gone(_) => {}
      Msg::Lists(lists) => {
        (self.reading, self.failed) = (false, lists.is_err());
        match lists {
          Ok(x) => self.listed(x),
          Err(e) => self.msg = warn(format!("Docker: {e}")),
        }

        if self.stale {
          self.read();
        }
      }
      Msg::Df(Ok(x)) => {
        (self.df, self.measuring) = (Some(x), false);
        self.fill_size();
        self.renew();
      }
      Msg::Df(Err(e)) => {
        (self.measuring, self.failed) = (false, true);
        self.msg = warn(format!("Docker's disk usage: {e}"));
      }
      Msg::Inspect(id, x) => self.inspected(&id, x),
      Msg::Top(id, x) => self.topped(&id, x),
      Msg::Image(id, x) => self.described(&id, x),
      Msg::Stats(samples) => {
        self.sampling = false;

        for (id, x) in samples {
          let before = self.stats.get(&id);
          let load = before.and_then(|b| x.load(&b.0)).or(before.and_then(|b| b.1));
          self.stats.insert(id, (x, load));
        }
      }
      Msg::Done(job, res) => {
        self.jobs = self.jobs.saturating_sub(1);
        job.rows.iter().for_each(|x| _ = self.busy.remove(x));

        // a job that ends is the UI in use: its result is read before the UI lets go
        self.link.used = now;
        match res {
          Ok(said) => self.msg = faint(said),
          Err(e) => self.refuse(&format!("Cannot {}", job.verb()), format!("{}: {e}", job.name)),
        }

        if self.link.events.is_some() {
          self.read();
        }
      }
    }
  }

  /// A frame's work off the screen: what the threads sent, the connection, the samples.
  pub fn tick(&mut self, now: Instant) {
    while let Ok(msg) = self.rx.try_recv() {
      self.take(msg, now);
    }

    if let Some(logs) = &mut self.logs {
      logs.pump();
    }

    self.top_page(now);

    match self.step(now) {
      Step::Connect => self.connect(now),
      Step::LetGo => self.let_go(now),
      Step::Stay => {}
    }

    // not on each event of a container that restarts in a loop, whatever the tab
    let held = self.link.events.is_some();
    if held && self.unmeasured && !self.measuring && self.sized() {
      self.measure();
    }

    // CPU and memory of what runs, while the bottom line shows them: not under a page
    let shown = self.logs.is_none() && self.image.is_none();
    let due = now.saturating_duration_since(self.sampled) >= STATS;
    if held && shown && self.running() > 0 && !self.sampling && due {
      self.sample(now);
    }
  }

  /// Whether a thread may have something for the next frame soon.
  fn live(&self) -> bool {
    let image = self.image.as_ref().is_some_and(|x| x.read.is_none());
    self.link.events.is_some() || self.jobs > 0 || self.reads() || self.logs.is_some() || image
  }

  // MARK: Keys

  /// The keys of the current tab's rows, in their order.
  fn keys(&self) -> Vec<String> {
    match self.tab {
      Tab::Containers if self.project.is_some() => self.project_keys(),
      Tab::Containers => self.container_rows().iter().map(|x| x.key()).collect(),
      Tab::Projects => self.projects().iter().map(|x| x.name.to_string()).collect(),
      Tab::Images => self.image_rows().into_iter().map(|x| x.key).collect(),
      Tab::Volumes => self.volume_rows().into_iter().map(|x| x.name).collect(),
      Tab::Vm => self.vm_rows().into_iter().map(|x| x.0).collect(),
    }
  }

  fn list(&mut self) -> &mut List {
    &mut self.lists[self.tab as usize]
  }

  /// The key of the selected row.
  fn sel(&self) -> &str {
    &self.lists[self.tab as usize].sel
  }

  pub fn handle_key(&mut self, key: KeyEvent, now: Instant) -> Action {
    // what `/` finds takes the keys but the arrows, which still move the selection
    let arrow =
      matches!(key.code, KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown);
    if self.typing && !arrow {
      self.touch(now);
      return self.type_key(key);
    }

    let code = match key.code {
      KeyCode::Char(c) => KeyCode::Char(latin(c)),
      x => x,
    };

    // q quits the main screen; over it, in a window, the help or a page, it is Esc
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let panel = self.panel && self.tab == Tab::Containers;
    let found = !self.find[self.tab as usize].is_empty();
    let page = self.project.is_some() || self.image.is_some();
    let over = self.window.is_some() || self.logs.is_some() || self.help || panel || found || page;
    let code = match code {
      KeyCode::Char('q') if over => KeyCode::Esc,
      KeyCode::Char('q') => return Action::Quit,
      KeyCode::Char('c') if ctrl => return Action::Quit,
      x => x,
    };

    // a shell's Ctrl+R or Ctrl+D is not `r` or `d`: it must not restart or delete
    if key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER) {
      return Action::None;
    }

    self.touch(now);
    if let Some(w) = &mut self.window {
      let last = w.last();
      match code {
        // each repeat of a held Enter holds the window again
        KeyCode::Enter if self.entered.is_some_and(|t| now.duration_since(t) < HELD) => {
          self.entered = Some(now)
        }
        KeyCode::Enter if w.button < last => return self.answer(),
        KeyCode::Enter | KeyCode::Esc => self.window = None,
        KeyCode::Left => w.button = w.button.saturating_sub(1),
        KeyCode::Right => w.button = (w.button + 1).min(last),
        _ => {}
      }

      return Action::None;
    }

    if self.logs.is_some() {
      let action = self.page_keys(code, key.modifiers.contains(KeyModifiers::SHIFT));
      // back at the end of logs that ended above: their container may run again
      self.follow_logs();
      return action;
    }

    if self.image.is_some() {
      return self.image_keys(code, key.modifiers.contains(KeyModifiers::SHIFT));
    }

    // the help lets the keys it lists through: it closes, the key does what it says
    if self.help {
      self.help = false;
      if let KeyCode::Char('?') | KeyCode::Esc = code {
        return Action::None;
      }
    }

    self.msg = Span::default();
    let (keys, page) = (self.keys(), self.page);
    if self.list().step(&keys, code, page) {
      return Action::None;
    }

    // a tab's key leaves a project's page for that tab
    if matches!(code, KeyCode::Char('1'..='5') | KeyCode::Tab | KeyCode::BackTab) {
      self.close_project();
    }

    let at = TABS.iter().position(|x| x.0 == self.tab).unwrap_or(0);
    match code {
      KeyCode::Char(c @ '1'..='5') => self.tab = TABS[c as usize - '1' as usize].0,
      KeyCode::Tab => self.tab = TABS[(at + 1) % TABS.len()].0,
      KeyCode::BackTab => self.tab = TABS[(at + TABS.len() - 1) % TABS.len()].0,
      KeyCode::Enter => {
        self.open();
        self.entered = self.window.is_some().then_some(now);
      }
      KeyCode::Esc if self.panel => self.panel = false,
      KeyCode::Esc if self.project.is_some() => self.close_project(),
      KeyCode::Esc => self.find[self.tab as usize].clear(),
      KeyCode::Char('/') if self.sorts() => {
        (self.typing, self.before) = (true, self.find[self.tab as usize].clone())
      }
      KeyCode::Char(' ') => return self.toggle(),
      KeyCode::Char('r') => self.restart(),
      KeyCode::Char('d') => self.ask(),
      KeyCode::Char('s') if self.sorts() => {
        let (tab, order) = (self.tab, &mut self.chosen.orders[self.tab as usize]);
        *order = (order.0.next(tab), false);
      }
      KeyCode::Char('S') if self.sorts() => self.chosen.orders[self.tab as usize].1 ^= true,
      KeyCode::Char('i') if self.tab == Tab::Containers => self.panel = !self.panel,
      KeyCode::Char('e') => return self.finder(),
      KeyCode::Char('o') => return self.browser(),
      KeyCode::Char('c') => return self.copy(),
      KeyCode::Char('x') => return self.shell(),
      KeyCode::Char('?') => self.help = true,
      _ => {}
    }

    Action::None
  }

  /// A click on a tab switches to it, on a header sorts by it, on a row selects it, on the
  /// selected row opens it, on a key of a window's border presses it, outside a window closes
  /// it. The wheel moves the selection. On the container page, the page's parts take it.
  pub fn handle_mouse(&mut self, m: MouseEvent, now: Instant) -> Action {
    let at = Position::new(m.column, m.row);
    let wheel = match m.kind {
      MouseEventKind::ScrollUp => -(WHEEL as isize),
      MouseEventKind::ScrollDown => WHEEL as isize,
      MouseEventKind::Down(MouseButton::Left) | MouseEventKind::Drag(MouseButton::Left) => 0,
      _ => return Action::None,
    };

    let drag = matches!(m.kind, MouseEventKind::Drag(_));

    // a click ends what `/` takes, as Enter does: the keys after it are the list's again
    self.touch(now);
    if wheel == 0 {
      self.typing = false;
    }

    if self.window.is_some() {
      // a click where one opened the window is the rest of a double click, not an answer
      if wheel != 0 || drag || self.opened == Some(at) {
        return Action::None;
      }

      let last = self.window.as_ref().map_or(0, Window::last);
      return match self.hits.answers.iter().position(|x| x.contains(at)) {
        Some(i) if i < last => {
          if let Some(w) = &mut self.window {
            w.button = i;
          }

          self.answer()
        }
        None if self.hits.window.contains(at) => Action::None,
        _ => {
          self.window = None;
          Action::None
        }
      };
    }

    if self.logs.is_some() {
      self.page_mouse(m, wheel);
      return Action::None;
    }

    if self.image.is_some() {
      self.image_mouse(m, wheel);
      return Action::None;
    }

    if drag {
      return Action::None;
    }

    if self.help {
      if wheel == 0 && !self.hits.window.contains(at) {
        self.help = false;
      }

      return Action::None;
    }

    self.msg = Span::default();
    let keys = self.keys();
    let rows = self.hits.rows;
    let tab = self.hits.tabs.iter().find(|x| x.1.contains(at)).map(|x| x.0);
    let head = self.hits.heads.iter().find(|x| x.1.contains(at)).map(|x| x.0);

    match (wheel, tab, head) {
      (0, Some(tab), _) => {
        self.close_project();
        self.tab = tab;
      }
      // the sorted column again turns its order
      (0, None, Some(sort)) => {
        let order = &mut self.chosen.orders[self.tab as usize];
        *order = (sort, sort == order.0 && !order.1);
      }
      _ if self.list().point(&keys, rows, at, wheel) => {
        self.open();
        self.opened = Some(at);
      }
      _ => {}
    }

    Action::None
  }

  /// A key while `/` takes what to find: Enter keeps it, Esc goes back to what was before.
  fn type_key(&mut self, key: KeyEvent) -> Action {
    let find = &mut self.find[self.tab as usize];
    let held = key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
    match key.code {
      KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => return Action::Quit,
      KeyCode::Char(c) if !held => find.push(c),
      KeyCode::Backspace => _ = find.pop(),
      KeyCode::Enter => self.typing = false,
      KeyCode::Esc => (self.typing, *find) = (false, std::mem::take(&mut self.before)),
      _ => {}
    }

    Action::None
  }

  /// Whether one of `texts` has what `/` finds on `tab`, in any case.
  fn finds(&self, tab: Tab, texts: &[&str]) -> bool {
    let find = self.find[tab as usize].to_lowercase();
    texts.iter().any(|x| x.to_lowercase().contains(&find))
  }

  /// Whether the tab's rows have an order to choose.
  fn sorts(&self) -> bool {
    let lists = matches!(self.tab, Tab::Containers | Tab::Projects | Tab::Images | Tab::Volumes);
    lists && self.project.is_none()
  }

  /// Enter on the selected row: a container's logs, a project's or an image's page, a clean.
  fn open(&mut self) {
    match self.tab {
      Tab::Containers => self.open_logs(),
      Tab::Projects => self.open_project(),
      Tab::Images => self.open_image(),
      Tab::Vm => self.ask(),
      _ => {}
    }
  }

  fn open_logs(&mut self) {
    let Some(c) = self.containers.iter().find(|x| x.id == self.sel()) else { return };
    let name = c.name().to_string();
    match Logs::open(&self.docker, &c.id, &name) {
      Ok(mut x) => {
        (x.wraps, x.times) = (self.chosen.wraps, self.chosen.times);
        (self.logs, self.inside) = (Some(x), Page::default());
        self.inspect_page();
      }
      Err(e) => self.refuse("Cannot read logs", format!("{name}: {e}")),
    }
  }

  /// Logs whose stream ended with their container read on once it runs again.
  fn follow_logs(&mut self) {
    let Some(logs) = &mut self.logs else { return };
    let runs = self.containers.iter().any(|x| x.id == logs.id && x.state == "running");
    if logs.waits() && runs {
      // a Docker that is gone is said by the lists
      let _ = logs.resume();
    }
  }

  /// Space: starts the selected container, project or the VM at once, asks before it stops one.
  fn toggle(&mut self) -> Action {
    match self.tab {
      Tab::Containers | Tab::Projects => {
        let Some((name, all)) = self.picked() else { return Action::None };
        let (up, down): (Vec<&Container>, Vec<&Container>) = all.iter().partition(|x| x.up());
        if up.is_empty() {
          let job = self.job(What::Start(docker::ordered(&down)), &name);
          return job.map_or(Action::None, Action::Job);
        }

        let what = What::Stop(docker::waves(&up).into_iter().rev().collect());
        let (title, text) = self.asks("Stop", &name, "stopped");
        let ask = |x| Window::ask(title, text, String::new(), "stop", x);
        self.open_window(self.job(what, &name).map(ask));
        Action::None
      }
      // the VM only starts here: it sleeps by itself, and stops with `lodka stop`
      Tab::Vm => match self.vm {
        Vm::Stopped | Vm::Asleep | Vm::Up | Vm::Starting => Action::None,
      },
      _ => Action::None,
    }
  }

  /// `r`: asks before the selected container or project restarts.
  fn restart(&mut self) {
    let rows = matches!(self.tab, Tab::Containers | Tab::Projects);
    let Some((name, all)) = self.picked().filter(|_| rows) else { return };
    let (title, text) = self.asks("Restart", &name, "restarted");
    let job = self.job(What::Restart(docker::ordered(&all)), &name);
    let ask = |x| Window::ask(title, text, String::new(), "restart", x);
    self.open_window(job.map(ask));
  }

  /// A window's title and words before `verb` is done to the selected container, or to the
  /// containers of the selected project.
  fn asks(&self, verb: &str, name: &str, done: &str) -> (&'static str, String) {
    match (self.tab, verb) {
      (Tab::Projects, "Stop") => {
        ("Stop project?", format!("The containers of {name} will be {done}."))
      }
      (Tab::Projects, _) => {
        ("Restart project?", format!("The containers of {name} will be {done}."))
      }
      (_, "Stop") => ("Stop container?", format!("{name} will be {done}.")),
      _ => ("Restart container?", format!("{name} will be {done}.")),
    }
  }

  /// The job on the selected row of the Containers or the Projects tab.
  fn job(&self, what: What, name: &str) -> Option<Job> {
    let (_, all) = self.picked()?;
    let mut rows: Vec<String> = all.iter().map(|x| x.id.clone()).collect();
    rows.push(self.sel().to_string());
    rows.dedup();
    Some(Job { what, name: name.into(), rows })
  }

  /// `d`: asks before a delete or a clean, or says why there is nothing to ask.
  fn ask(&mut self) {
    let asked = match self.tab {
      Tab::Containers => self.ask_container().or_else(|| self.ask_volume()),
      Tab::Projects => self.ask_project(),
      Tab::Images => self.ask_image(),
      Tab::Volumes => self.ask_volume(),
      Tab::Vm => self.ask_clean(),
    };

    self.open_window(asked);
  }

  /// Opens a window, unless a job works on the rows it asks about already.
  fn open_window(&mut self, x: Option<Window>) {
    let busy = |x: &Window| {
      let mut rows = x.jobs.iter().flat_map(|(_, job)| &job.rows);
      rows.any(|row| self.busy.contains_key(row))
    };

    if let Some(x) = x.filter(|x| !busy(x)) {
      (self.window, self.opened) = (Some(x), None);
    }
  }

  /// Enter in a window: does what its selected button says, or closes a notice.
  fn answer(&mut self) -> Action {
    if self.cleaning() && !self.settled() {
      self.msg = faint(cleanup::MEASURING);
      return Action::None;
    }

    let Some(x) = self.window.take() else { return Action::None };
    match x.jobs.into_iter().nth(x.button) {
      Some((_, job)) => Action::Job(job),
      None => Action::None,
    }
  }

  fn finder(&mut self) -> Action {
    let found = match self.tab {
      Tab::Containers | Tab::Projects => match self.folder() {
        Some(x) => x,
        None => return Action::None,
      },
      Tab::Vm => {
        let at = self.lists[Tab::Vm as usize].pos;
        match self.info.fields(self.vm).into_iter().nth(at).and_then(|x| x.path) {
          Some(x) if x.exists() => Ok(x),
          Some(x) => Err(("Cannot show", format!("{} is not there.", widgets::tilde(&x)))),
          None => return Action::None,
        }
      }
      _ => return Action::None,
    };

    match found {
      Ok(x) => Action::Reveal(x),
      Err((title, why)) => {
        self.refuse(title, why);
        Action::None
      }
    }
  }

  fn browser(&mut self) -> Action {
    let c = self.containers.iter().find(|x| x.id == self.sel());
    let Some(c) = c.filter(|_| self.tab == Tab::Containers) else { return Action::None };
    match c.web() {
      Some(port) => Action::Browse(port),
      None => {
        let name = c.name().to_string();
        self.refuse("Cannot open", format!("{name} publishes no TCP port."));
        Action::None
      }
    }
  }

  fn copy(&mut self) -> Action {
    let name = match self.tab {
      Tab::Containers | Tab::Projects => self.picked().map(|x| x.0).or(self.item().map(|x| x.1)),
      Tab::Images => self.image_rows().into_iter().find(|x| x.key == self.sel()).map(|x| x.target),
      Tab::Volumes => Some(self.sel().to_string()).filter(|x| !x.is_empty()),
      _ => None,
    };

    let Some(name) = name else { return Action::None };
    self.msg = faint("Copied");
    Action::Copy(name)
  }

  /// `x`: a shell in the selected container, or in a volume's folder in a container that runs
  /// with it.
  fn shell(&mut self) -> Action {
    if self.tab == Tab::Volumes || self.item().is_some() {
      let Some(x) = self.sel_volume() else { return Action::None };
      let name = x.label().to_string();
      return match x.open {
        Some((id, dir)) => Action::Shell(id, Some(dir), name),
        None => {
          self.refuse("No shell", format!("No running container has {name} mounted."));
          Action::None
        }
      };
    }

    let c = self.containers.iter().find(|x| x.id == self.sel());
    let Some(c) = c.filter(|_| self.tab == Tab::Containers) else { return Action::None };
    if c.state != "running" {
      let name = c.name().to_string();
      self.refuse("No shell", format!("{name} is not running."));
      return Action::None;
    }

    Action::Shell(c.id.clone(), None, c.name().to_string())
  }

  // MARK: Drawing

  /// The tabs for the top line, and where each is from the line's start; without `names`
  /// only the current tab has its name.
  fn tabs(&self, names: bool) -> (Vec<Span<'static>>, Vec<(Tab, u16, u16)>) {
    widgets::tabs(&TABS, self.tab, names)
  }

  /// The hints of the bottom line: help, then what the keys do to the selected row, the most
  /// used first; the last ones give way on a narrow terminal.
  fn hints(&self) -> Vec<(&'static str, &'static str)> {
    if self.typing {
      return vec![("enter", "keep"), ("esc", "cancel")];
    }

    let mut out = vec![("?", "")];
    if self.blank().is_some() {
      return out;
    }

    match self.tab {
      Tab::Containers => out.extend(self.container_hints()),
      Tab::Projects => out.extend(self.project_hints()),
      Tab::Images => {
        let row = self.image_rows().into_iter().find(|x| x.key == self.sel());
        out.extend(row.filter(|x| x.used.is_empty()).map(|_| ("d", "delete")));
      }
      Tab::Volumes => {
        let row = self.volume_rows().into_iter().find(|x| x.name == self.sel());
        out.extend(row.as_ref().and_then(|x| x.open.as_ref()).map(|_| ("x", "shell")));
        out.extend(row.filter(|x| x.used.is_empty()).map(|_| ("d", "delete")));
      }
      Tab::Vm => out.extend(self.vm_hint()),
    }

    out
  }

  /// The key of the VM tab's selected row: a field's file or folder in Finder, a clean of the
  /// disk.
  fn vm_hint(&self) -> Option<(&'static str, &'static str)> {
    let at = self.lists[Tab::Vm as usize].pos;
    let path = self.info.fields(self.vm).into_iter().nth(at).and_then(|x| x.path);
    let clean = self.cleans().iter().any(|x| x.label == self.sel());
    match (path, clean) {
      (Some(_), _) => Some(("e", "Finder")),
      (None, true) => Some(("enter", "clean")),
      (None, false) => None,
    }
  }

  /// The keys used most on the selected container; the rest are in the help.
  fn container_hints(&self) -> Vec<(&'static str, &'static str)> {
    let Some((_, all)) = self.picked() else { return self.item_hints() };
    let up = all.iter().any(|c| c.up());
    let runs = all.iter().any(|c| c.state == "running");

    let mut out = vec![("space", if up { "stop" } else { "start" })];
    out.extend(runs.then_some(("x", "shell")));
    out.push(("d", "delete"));
    out.extend(self.project.as_ref().map(|_| ("esc", "close")));
    out
  }

  /// Why the tab has no rows to show, if so.
  fn blank(&self) -> Option<&'static str> {
    let empty = match self.tab {
      Tab::Vm => return None,
      Tab::Containers => self.containers.is_empty().then_some("no containers"),
      Tab::Projects => {
        let none = self.containers.iter().all(|c| c.project().is_none());
        none.then_some("no Compose projects")
      }
      Tab::Images => self.images.is_empty().then_some("no images"),
      Tab::Volumes => self.volumes.is_empty().then_some("no volumes"),
    };

    let missed = !self.find[self.tab as usize].is_empty() && self.keys().is_empty();
    let empty = empty.or(missed.then_some("nothing found"));

    let asked = self.reading || self.link.events.is_some() || self.link.wanted;
    match self.vm {
      Vm::Stopped => Some("the VM is stopped: lodka start starts it"),
      _ if self.loaded => empty,
      _ if !asked => Some("Docker does not answer: any key asks again"),
      Vm::Asleep => Some("the VM is waking…"),
      Vm::Starting => Some("the VM is starting…"),
      Vm::Up => Some("reading…"),
    }
  }

  pub fn draw(&mut self, f: &mut Frame) {
    self.hits = Hits::default();
    match (&self.logs, &self.image) {
      (Some(_), _) => self.draw_page(f),
      (None, Some(_)) => self.draw_image(f),
      (None, None) => self.draw_tab(f),
    }

    // windows over the list, the panel and the logs
    if let Some(x) = &self.window {
      (self.hits.window, self.hits.answers) = draw_window(f, x);
    } else if self.help {
      let name = TABS.iter().find(|x| x.0 == self.tab).map_or("", |x| x.1);
      self.hits.window = draw_help(f, name, tab_keys(self.tab));
    }
  }

  /// The tabs, the current one's rows, the bottom line.
  fn draw_tab(&mut self, f: &mut Frame) {
    let area = f.area();
    let width = usize::from(area.width);
    let keys = self.keys();
    self.list().refresh(&keys);

    // top: the tabs left, `lodka vX` right, as dudl and macmon; the version gives way first,
    // then the names of the other tabs
    let version = format!("{} v{}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
    let wide = self.tabs(true).0.iter().map(Span::width).sum::<usize>();
    let version = if 8 + wide + version.len() <= width { version } else { String::new() };
    let room = width.saturating_sub(8 + version.len());
    let (tabs, places) = self.tabs(wide <= room);
    let tabs = fit(tabs, room);

    // bottom left the VM's state and what its containers take, or a message; what they take
    // gives way to the hints, the last hints to a narrow terminal and to a message
    let mut items = self.hints();
    let said = self.msg.width();
    let fits = |items: &[(&'static str, &'static str)]| {
      let hints = hints(items).iter().map(Span::width).sum::<usize>();
      hints + 5 <= width && (said == 0 || said + 9 + hints <= width)
    };

    while items.len() > 2 && !fits(&items) {
      items.pop();
    }

    let hints = hints(&items);
    let low = width.saturating_sub(9 + hints.iter().map(Span::width).sum::<usize>());
    let here = match () {
      _ if !self.msg.content.is_empty() => vec![self.msg.clone()],
      _ => {
        let (mut here, load) = (self.vm.spans(), self.load());
        if line::width(&here) + line::width(&load) <= low {
          here.extend(load);
        }

        here
      }
    };

    // a project's page: its name and state for the tabs
    let (tabs, version) = match self.project.is_some() {
      true => (fit(self.project_title(), width.saturating_sub(6)), vec![]),
      false => (tabs, if version.is_empty() { vec![] } else { vec![text(version)] }),
    };

    let mut block = rule().title(left(tabs)).title_bottom(right(hints));
    if low >= 8 {
      block = block.title_bottom(left(fit(here, low)));
    }

    if !version.is_empty() {
      block = block.title(right(version));
    }

    let inner = block.inner(area);
    f.render_widget(block, area);

    // a tab starts after the corner and `─ `
    let place = |&(tab, x, w): &(Tab, u16, u16)| (tab, Rect::new(area.x + 3 + x, area.y, w, 1));
    if self.project.is_none() {
      self.hits.tabs = places.iter().map(place).collect();
    }

    // a list's first line its sums, or what `/` finds in their place: the rows stay put
    let lined = self.sorts() && self.loaded && self.vm != Vm::Stopped && inner.height > 1;
    let inner = match lined {
      true => {
        self.draw_line(f, Rect { height: 1, ..inner });
        Rect { y: inner.y + 1, height: inner.height - 1, ..inner }
      }
      false => inner,
    };

    // the info panel follows the selection under the list, when the list keeps 5 rows
    let panel = containers::panel_height(area.width);
    let shown = self.panel && self.tab == Tab::Containers && self.blank().is_none();
    let panel = if shown && inner.height >= panel + 6 { panel } else { 0 };
    let inner = Rect { height: inner.height - panel, ..inner };
    match self.blank() {
      Some(why) => {
        let [mid] = Layout::vertical([Constraint::Length(1)]).flex(Flex::Center).areas(inner);
        f.render_widget(Line::from(dim(why)).centered(), mid);
      }
      None => match self.tab {
        Tab::Containers if self.project.is_some() => self.draw_project(f, inner),
        Tab::Containers => self.draw_containers(f, inner),
        Tab::Projects => self.draw_projects(f, inner),
        Tab::Images => self.draw_images(f, inner),
        Tab::Volumes => self.draw_volumes(f, inner),
        Tab::Vm => self.draw_vm(f, inner),
      },
    }

    if panel > 0 {
      self.draw_panel(f, Rect { y: inner.bottom(), height: panel, ..area });
    }
  }

  /// A tab's rows under their header in `inner`, the columns `widths` wide and NAME in the
  /// rest: the selected row a bar from edge to edge, the thumb when they don't fit. Returns
  /// where the header's cells are.
  fn draw_rows(
    &mut self,
    f: &mut Frame,
    inner: Rect,
    widths: &[u16],
    header: Vec<Cell<'static>>,
    rows: Vec<Row<'static>>,
  ) -> Vec<Rect> {
    let list = &mut self.lists[self.tab as usize];
    let (cols, at, page) = widgets::table(f, inner, widths, Some(header), rows, list);
    (self.hits.rows, self.page) = (at, page);
    cols
  }
}

/// The help window (`?`): the keys. Returns where it is.
fn draw_help(f: &mut Frame, title: &str, keys: &[(&str, &str)]) -> Rect {
  let row =
    |&(k, what): &(&str, &str)| Line::from(vec![key(format!("{k:<8}")), text(what.to_string())]);
  let mut lines: Vec<Line> = keys.iter().map(row).collect();
  lines.push(Line::default());
  lines.extend(EVERY_TAB.iter().map(row));

  let w = 54.min(f.area().width.saturating_sub(4));
  let block = frame()
    .title(left(vec![heading(title.to_string())]))
    .title_bottom(right(hints(&[("esc", "close")])))
    .padding(Padding::new(2, 2, 1, 1));
  let area = centered(f.area(), w, (lines.len() as u16 + 4).min(f.area().height));
  f.render_widget(Clear, area);
  f.render_widget(Paragraph::new(lines).block(block), area);
  area
}

/// A window, as dudl's dialog: a plain title, what to know in words with the size lit, the
/// names it is about, the buttons. Returns where it is, and where its buttons are.
fn draw_window(f: &mut Frame, x: &Window) -> (Rect, Vec<Rect>) {
  let w = 60.min(f.area().width.saturating_sub(4));
  let room = usize::from(w).saturating_sub(6);
  let shown = |x: &str| if x.is_empty() { "…".to_string() } else { x.to_string() };
  let sizes: Vec<String> = [("{size}", &x.size), ("{data}", &x.data)]
    .into_iter()
    .filter(|(key, _)| x.text.contains(key))
    .map(|(_, size)| shown(size))
    .collect();

  let said = x.text.replace("{size}", &shown(&x.size)).replace("{data}", &shown(&x.data));
  let lines: Vec<Line> = wrapped(&said, room, 6).into_iter().map(|row| lit(&row, &sizes)).collect();

  let block = frame().title(left(vec![heading(x.title.clone())])).padding(Padding::new(2, 2, 1, 1));
  let n = lines.len() as u16;
  let area = centered(f.area(), w, (n + 6).min(f.area().height));
  let inner = block.inner(area);
  f.render_widget(Clear, area);
  f.render_widget(block, area);
  f.render_widget(Paragraph::new(lines), inner);

  // as dudl's: centred below a blank row, 3 apart; the selected one a gray bar, the others
  // with dim brackets
  let verbs = x.jobs.iter().map(|x| x.0);
  let mut labels: Vec<String> =
    verbs.map(|v| format!("{}{}", v[..1].to_uppercase(), &v[1..])).collect();
  labels.push(if labels.is_empty() { "OK" } else { "No" }.into());

  let y = inner.y + n + 1;
  let wide = labels.iter().map(|x| x.len() as u16 + 7).sum::<u16>() - 3;
  let mut at = inner.x + inner.width.saturating_sub(wide) / 2;
  let mut rects = vec![];
  for (i, label) in labels.iter().enumerate() {
    let line = match i {
      _ if i == x.button => Line::from(Span::styled(format!("[ {label} ]"), SELECTED)),
      _ => Line::from(vec![dim("[ "), faint(label.clone()), dim(" ]")]),
    };

    let rect = Rect::new(at, y, label.len() as u16 + 4, 1).intersection(inner);
    f.render_widget(line, rect);
    rects.push(rect);
    at += label.len() as u16 + 7;
  }

  (area, rects)
}

/// A row of a window's text with its sizes lit.
fn lit(row: &str, sizes: &[String]) -> Line<'static> {
  let mut spans = vec![];
  let mut rest = row;
  while let Some((at, size)) =
    sizes.iter().filter_map(|x| Some((rest.find(x.as_str())?, x))).min_by_key(|x| x.0)
  {
    spans.push(text(rest[..at].to_string()));
    spans.push(Span::styled(size.clone(), SIZE));
    rest = &rest[at + size.len()..];
  }

  spans.push(text(rest.to_string()));
  Line::from(spans)
}

// MARK: The loop

/// Runs the UI on the terminal until `q`.
pub fn run() -> io::Result<()> {
  let now = Instant::now();
  let vm = Vm::read();
  let mut app = App::new(Docker::new(dirs::docker_sock()), vm, vm::Info::read(vm), now);
  app.keep_in(dirs::ui_file());
  ratatui::run(|term| {
    let _input = Input::capture()?;
    let mut read = now;
    loop {
      let now = Instant::now();
      app.see(Vm::read());
      if now.duration_since(read) >= Duration::from_secs(1) {
        (app.info, read) = (vm::Info::read(app.vm), now);
      }

      app.at = wall();
      app.tick(now);
      term.draw(|f| app.draw(f))?;

      // a thread's message waits for the next frame: short while one may come
      let wait = if app.live() { 50 } else { 1000 };
      if !event::poll(Duration::from_millis(wait))? {
        continue;
      }

      let now = Instant::now();
      let action = match event::read()? {
        Event::Key(key) if key.kind == KeyEventKind::Press => app.handle_key(key, now),
        Event::Mouse(m) => app.handle_mouse(m, now),
        _ => continue,
      };

      // a choice is kept as it is made: any way out of the UI keeps it, a closed terminal too
      app.keep();
      match action {
        Action::None => {}
        Action::Quit => return Ok(()),
        Action::Job(job) => app.spawn(job),
        Action::Reveal(path) => reveal(&path),
        Action::Copy(text) => copy(&text),
        Action::Browse(port) => browse(port),
        Action::Shell(id, dir, name) => {
          let sock = dirs::docker_sock();
          let why = match aside(term, || shell(&sock, &id, dir.as_deref())) {
            Ok(true) => continue,
            Ok(false) => format!("{name}: its image has neither bash nor sh."),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
              "A shell needs the Docker CLI: brew install docker".into()
            }
            Err(e) => format!("{name}: {e}"),
          };

          app.refuse("No shell", why);
        }
      }
    }
  })
}

/// Drops what was typed into the terminal `fd` and not read.
fn drop_typed(fd: RawFd) -> io::Result<()> {
  // SAFETY: the call takes a descriptor and a constant, no memory
  match unsafe { libc::tcflush(fd, libc::TCIFLUSH) } {
    0 => Ok(()),
    _ => Err(io::Error::last_os_error()),
  }
}

/// Runs `f` on the terminal as it was before the UI, which steps aside and comes back after.
fn aside<T>(term: &mut DefaultTerminal, f: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
  // the cursor too, which every frame hides: a shell is typed in, and Ctrl+C there ends lodka
  execute!(io::stdout(), DisableBracketedPaste, DisableMouseCapture, LeaveAlternateScreen, Show)?;
  disable_raw_mode()?;
  let res = f();
  enable_raw_mode()?;
  // what was typed meanwhile and nobody read: a second Space while the VM started would stop
  // it. In the terminal first: a key left there comes only with the next one, so no poll sees it
  drop_typed(io::stdin().as_raw_fd())?;
  execute!(io::stdout(), EnterAlternateScreen, EnableMouseCapture, EnableBracketedPaste)?;
  while event::poll(Duration::ZERO)? {
    event::read()?;
  }

  // a resize to the same size repaints all, and unlike clear() asks the terminal nothing
  let area = term.size()?.into();
  term.resize(area)?;
  res
}

/// A shell in container `id` through the Docker CLI, on the terminal, in its folder `dir` if
/// given; false when it has none.
fn shell(sock: &Path, id: &str, dir: Option<&str>) -> io::Result<bool> {
  let mut docker = Command::new("docker");
  docker.arg("-H").arg(format!("unix://{}", sock.display())).args(["exec", "-it"]);
  dir.iter().for_each(|x| _ = docker.args(["-w", x]));
  let start = Instant::now();
  let code = docker.args([id, "sh", "-c", SHELL]).status()?.code();
  // 126 and 127 at once: nothing to run. Later they are the code of the shell's last command
  Ok(!(matches!(code, Some(126 | 127)) && start.elapsed() < Duration::from_secs(2)))
}

/// Shows `path` selected in Finder. Spawned without stdio and reaped on a thread, so the UI never
/// waits and no zombie stays.
fn reveal(path: &Path) {
  let mut open = Command::new("/usr/bin/open");
  open.arg("-R").arg(path).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
  if let Ok(mut child) = open.spawn() {
    thread::spawn(move || child.wait());
  }
}

/// Opens the Mac's `port` in the browser, as `reveal` shows a folder.
fn browse(port: u16) {
  let mut open = Command::new("/usr/bin/open");
  open.arg(format!("http://localhost:{port}"));
  open.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
  if let Ok(mut child) = open.spawn() {
    thread::spawn(move || child.wait());
  }
}

/// Puts `text` on the clipboard with pbcopy, written and reaped on a thread as in `reveal`.
/// pbcopy reads its input in the locale's encoding, so the UTF-8 text gets a UTF-8 locale.
fn copy(text: &str) {
  let mut pbcopy = Command::new("/usr/bin/pbcopy");
  pbcopy.env("LC_ALL", "en_US.UTF-8").stdin(Stdio::piped());
  pbcopy.stdout(Stdio::null()).stderr(Stdio::null());
  if let Ok(mut child) = pbcopy.spawn() {
    let (stdin, text) = (child.stdin.take(), text.to_string());
    thread::spawn(move || {
      // closing stdin ends pbcopy's input
      stdin.map(|mut x| x.write_all(text.as_bytes()));
      child.wait()
    });
  }
}

/// Clicks and the wheel go to lodka while it lives, instead of selecting text in the terminal;
/// pasted text comes as one event, which it drops, not as keys: a `d` and a line end in it
/// would delete what is selected.
struct Input;

impl Input {
  fn capture() -> io::Result<Self> {
    execute!(io::stdout(), EnableMouseCapture, EnableBracketedPaste)?;
    Ok(Self)
  }
}

impl Drop for Input {
  fn drop(&mut self) {
    _ = execute!(io::stdout(), DisableBracketedPaste, DisableMouseCapture);
  }
}

/// Seconds since 1970 now.
fn wall() -> i64 {
  SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |x| x.as_secs() as i64)
}

/// A load in percent of one core: tenths under ten.
fn fmt_load(x: f64) -> String {
  if x < 9.95 { format!("{x:.1}") } else { format!("{x:.0}") }
}

/// The color of a load in percent of one core on a VM of `cpus` cores.
fn load_color(x: f64, cpus: u32) -> Color {
  widgets::gradient(x / 100.0 / f64::from(cpus.max(1)))
}

#[cfg(test)]
pub mod tests {
  use std::sync::atomic::Ordering;

  use ratatui::Terminal;
  use ratatui::backend::TestBackend;
  use ratatui::buffer::Cell as Shown;

  use super::docker::tests::{Fake, NOW, empty, fake, json, lists, recorded};
  use super::*;

  /// A container that has stopped, as Docker lists it.
  const STOPPED: &str = r#"[{"Id":"c41a653019b2","Names":["/old"],"Image":"alpine","ImageID":"sha256:69",
    "Command":"true","Created":1797312539,"State":"exited","Status":"Exited (0) 9 seconds ago"}]"#;

  /// An app with the recorded lists, as after its first read of a running VM; no Docker behind.
  pub fn app() -> App {
    let now = Instant::now();
    let docker = Docker::new("/nonexistent/docker.sock".into());
    let mut a = App::new(docker, Vm::Up, vm::Info::sample(), now);
    let (containers, images, volumes, df) = lists();
    (a.containers, a.images, a.volumes, a.df) = (containers, images, volumes, Some(df));
    (a.at, a.loaded, a.link.linked) = (NOW, true, true);
    by_project(&mut a);
    a
  }

  /// The containers by project, the shop's first: most tests pick a row by its place.
  fn by_project(a: &mut App) {
    assert_eq!(a.chosen.orders[Tab::Containers as usize], (Sort::Name, false));
    a.chosen.orders[Tab::Containers as usize] = (Sort::Project, false);
  }

  /// A Docker for tests that answers `routes` and keeps its streams, with no events of its own.
  fn quiet(routes: Vec<(&'static str, Vec<u8>)>) -> Fake {
    let none = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n";
    let f = fake([vec![("GET /events", none.to_vec())], routes].concat());
    f.hold.store(true, Ordering::SeqCst);
    f
  }

  /// An app on such a Docker, after its first read at `now`.
  pub fn linked(routes: Vec<(&'static str, Vec<u8>)>, now: Instant) -> (App, Fake) {
    let f = quiet(routes);
    let mut a = App::new(f.docker.clone(), Vm::Up, vm::Info::sample(), now);
    a.at = NOW;
    by_project(&mut a);
    settle(&mut a, now, |a| a.loaded && !a.reads());
    (a, f)
  }

  /// The recorded Docker with nothing running: one stopped container.
  fn idle() -> Vec<(&'static str, Vec<u8>)> {
    [vec![("GET /containers/json", json("200 OK", STOPPED))], recorded()].concat()
  }

  /// Runs the app's frames at `now`, as its threads' messages come, until `done`.
  pub fn settle(a: &mut App, now: Instant, done: impl Fn(&App) -> bool) {
    for _ in 0..500 {
      a.tick(now);
      if done(a) {
        return;
      }

      thread::sleep(Duration::from_millis(10));
    }

    panic!("the app did not get there");
  }

  pub fn press(app: &mut App, keys: &[KeyCode]) -> Action {
    let mut last = Action::None;
    for &k in keys {
      last = app.handle_key(KeyEvent::new(k, KeyModifiers::NONE), Instant::now());
    }

    last
  }

  pub fn click(app: &mut App, kind: MouseEventKind, at: Position) -> Action {
    let modifiers = KeyModifiers::NONE;
    app.handle_mouse(MouseEvent { kind, column: at.x, row: at.y, modifiers }, Instant::now())
  }

  const LEFT: MouseEventKind = MouseEventKind::Down(MouseButton::Left);

  fn cells(app: &mut App, width: u16, height: u16) -> Vec<Shown> {
    let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
    term.draw(|f| app.draw(f)).unwrap();
    term.backend().buffer().content.clone()
  }

  /// The screen's rows, 24 of `width` cells.
  pub fn screen(app: &mut App, width: u16) -> Vec<String> {
    screen_of(app, width, 24)
  }

  pub fn screen_of(app: &mut App, width: u16, height: u16) -> Vec<String> {
    let cells = cells(app, width, height);
    let row = |x: &[Shown]| x.iter().map(|x| x.symbol()).collect::<String>();
    cells.chunks(usize::from(width)).map(row).collect()
  }

  /// The row of a screen that has `text`.
  pub fn row<'a>(screen: &'a [String], text: &str) -> &'a str {
    screen.iter().find(|x| x.contains(text)).unwrap_or_else(|| panic!("no {text}: {screen:#?}"))
  }

  /// The cell at the start of `text` in the first row that has `mark`, on a screen 120 wide.
  pub fn cell_of(app: &mut App, mark: &str, text: &str) -> Shown {
    let (cells, rows) = (cells(app, 120, 24), screen(app, 120));
    let y = rows.iter().position(|x| x.contains(mark)).unwrap_or_else(|| panic!("no {mark}"));
    let at = rows[y].find(text).unwrap_or_else(|| panic!("no {text} in {}", rows[y]));
    cells[y * 120 + rows[y][..at].chars().count()].clone()
  }

  pub fn color_of(app: &mut App, mark: &str, text: &str) -> Color {
    cell_of(app, mark, text).fg
  }

  /// What the open window says: its title, then its words.
  pub fn said(a: &App) -> String {
    let Some(x) = &a.window else { return String::new() };
    let shown = |x: &str| if x.is_empty() { "…".to_string() } else { x.to_string() };
    let text = x.text.replace("{size}", &shown(&x.size)).replace("{data}", &shown(&x.data));
    format!("{} {text}", x.title)
  }

  /// The name of the selected row.
  fn at(a: &mut App) -> String {
    let keys = a.keys();
    a.list().refresh(&keys);
    a.picked().map(|x| x.0).unwrap_or_else(|| a.sel().to_string())
  }

  fn asked(f: &Fake, start: &str) -> usize {
    f.asked().iter().filter(|x| x.starts_with(start)).count()
  }

  /// Runs the app's frames at `now` until it has read the lists `n` times.
  fn read(a: &mut App, f: &Fake, now: Instant, n: usize) {
    settle(a, now, |a| asked(f, "GET /volumes") == n && !a.reads() && a.link.events.is_some());
  }

  #[test]
  fn moves_with_arrows_and_letters() {
    let mut a = app();
    assert_eq!(at(&mut a), "shop-api-1");
    for (keys, want) in [
      (&[KeyCode::Down][..], "shop-db-1"),
      (&[KeyCode::Char('j'), KeyCode::Char('о')], "failed"),
      (&[KeyCode::Up, KeyCode::Char('k'), KeyCode::Char('л')], "shop-api-1"),
      // past the first row is the last, past the last the first
      (&[KeyCode::Up], "sick"),
      (&[KeyCode::Down], "shop-api-1"),
      (&[KeyCode::Char('G')], "sick"),
      (&[KeyCode::Char('g')], "shop-api-1"),
      (&[KeyCode::Char('П')], "sick"),
      (&[KeyCode::Char('п')], "shop-api-1"),
      // keys that move nothing
      (&[KeyCode::Home, KeyCode::Backspace, KeyCode::Char('z')], "shop-api-1"),
    ] {
      press(&mut a, keys);
      assert_eq!(at(&mut a), want, "{keys:?}");
    }

    // a page is the rows on screen but one, 5 of them here, and stops at either end
    screen_of(&mut a, 80, 10);
    press(&mut a, &[KeyCode::PageDown]);
    assert_eq!(at(&mut a), "healthy");
    press(&mut a, &[KeyCode::PageDown, KeyCode::PageDown]);
    assert_eq!(at(&mut a), "sick");
    assert!(screen_of(&mut a, 80, 10)[8].contains("sick"));
    press(&mut a, &[KeyCode::PageUp]);
    assert_eq!(at(&mut a), "healthy");

    // the list scrolls with the selection, the thumb over the right edge
    let rows = screen_of(&mut a, 80, 10);
    assert!(rows[3].contains("healthy") && !rows.concat().contains("shop-api-1"), "{rows:#?}");
    assert!(rows.concat().contains('┃'));
    assert!(!screen(&mut a, 80).concat().contains('┃'));
  }

  #[test]
  fn the_selection_stays_with_its_row() {
    let mut a = app();
    press(&mut a, &[KeyCode::Char('G')]);
    assert_eq!(at(&mut a), "sick");

    // the list changes under it: the row stays selected; gone, the next takes its place
    a.containers.retain(|x| x.name() != "old");
    assert_eq!(at(&mut a), "sick");
    a.containers.retain(|x| x.name() != "sick");
    assert_eq!(at(&mut a), "notes");
    a.containers.clear();
    assert_eq!(at(&mut a), "");
    assert_eq!(
      press(&mut a, &[KeyCode::Down, KeyCode::Char(' '), KeyCode::Char('d')]),
      Action::None
    );

    // each tab keeps its own
    let mut a = app();
    press(&mut a, &[KeyCode::Down, KeyCode::Char('3'), KeyCode::Down, KeyCode::Char('1')]);
    assert_eq!(at(&mut a), "shop-db-1");
    press(&mut a, &[KeyCode::Char('3')]);
    assert_eq!(at(&mut a), "nginx:alpine");
  }

  #[test]
  fn slash_finds_by_name_project_or_image() {
    let mut a = app();
    let names = |a: &App| -> Vec<String> {
      let name = |id: &String| a.containers.iter().find(|x| x.id == *id).map(|x| x.name().into());
      a.keys().iter().filter_map(name).collect()
    };
    let typed =
      |a: &mut App, text: &str| text.chars().for_each(|c| _ = press(a, &[KeyCode::Char(c)]));

    // what is typed finds as it goes, in any case: in the line of the sums, the cursor after
    // it, how many of all it finds right; the rows stay where they were, the keys below
    press(&mut a, &[KeyCode::Char('/')]);
    typed(&mut a, "SHOP");
    assert_eq!(names(&a), ["shop-api-1", "shop-db-1", "shop-web-1"]);
    let rows = screen(&mut a, 100);
    assert_eq!(rows[1].trim_end(), format!(" / SHOP{}3 of 11", " ".repeat(83)));
    assert!(rows[2].starts_with(" NAME ") && rows[3].starts_with(" shop-api-1"));
    assert!(rows[23].ends_with("── enter keep | esc cancel ──"), "{}", rows[23]);
    let mut term = Terminal::new(TestBackend::new(100, 24)).unwrap();
    term.draw(|f| a.draw(f)).unwrap();
    assert_eq!(term.get_cursor_position().unwrap(), Position::new(7, 1));

    // the keys are letters meanwhile, the arrows still move
    assert_eq!(press(&mut a, &[KeyCode::Char('q'), KeyCode::Char('d')]), Action::None);
    assert!(a.window.is_none() && a.keys().is_empty());
    let rows = screen(&mut a, 80);
    assert!(rows[1].ends_with("0 of 11   ") && rows[2..23].concat().trim() == "nothing found");
    press(&mut a, &[KeyCode::Backspace, KeyCode::Backspace, KeyCode::Down]);
    assert_eq!(at(&mut a), "shop-db-1");

    // Enter keeps it, Esc clears it, and the keys are the list's again
    press(&mut a, &[KeyCode::Enter]);
    let rows = screen(&mut a, 100);
    assert!(rows[1].starts_with(" / SHOP ") && rows[1].ends_with("3 of 11 · esc clear   "));
    assert!(rows[23].ends_with("| space stop | x shell | delete ──"), "{}", rows[23]);
    press(&mut a, &[KeyCode::Char('d'), KeyCode::Esc]);
    assert_eq!(names(&a).len(), 3);

    // by image; Esc, or q, shows all again, and q then quits
    press(&mut a, &[KeyCode::Esc, KeyCode::Char('/')]);
    typed(&mut a, "redis");
    press(&mut a, &[KeyCode::Enter]);
    assert_eq!(names(&a), ["shop-db-1"]);
    assert_eq!(press(&mut a, &[KeyCode::Char('q')]), Action::None);
    assert_eq!(names(&a).len(), 11);
    assert_eq!(press(&mut a, &[KeyCode::Char('q')]), Action::Quit);

    // Esc while typed goes back to what was found before; Ctrl+C still quits
    press(&mut a, &[KeyCode::Char('/'), KeyCode::Char('x'), KeyCode::Esc]);
    assert!(!a.typing && names(&a).len() == 11);
    press(&mut a, &[KeyCode::Char('/')]);
    typed(&mut a, "redis");
    press(&mut a, &[KeyCode::Enter, KeyCode::Char('/'), KeyCode::Backspace, KeyCode::Esc]);
    assert_eq!(names(&a), ["shop-db-1"]);
    press(&mut a, &[KeyCode::Esc]);
    press(&mut a, &[KeyCode::Char('/')]);
    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert_eq!(a.handle_key(ctrl_c, Instant::now()), Action::Quit);
    press(&mut a, &[KeyCode::Esc]);

    // each tab its own; the VM's has nothing to find
    press(&mut a, &[KeyCode::Char('3'), KeyCode::Char('/')]);
    typed(&mut a, "nginx");
    press(&mut a, &[KeyCode::Enter]);
    assert_eq!(a.keys(), ["nginx:alpine"]);
    press(&mut a, &[KeyCode::Char('1')]);
    assert_eq!(names(&a).len(), 11);
    press(&mut a, &[KeyCode::Char('5'), KeyCode::Char('/')]);
    assert!(!a.typing);

    // a click ends the typing, as Enter: a tab clicked meanwhile gets its keys, not its find
    press(&mut a, &[KeyCode::Char('1'), KeyCode::Char('/'), KeyCode::Char('w')]);
    let top = screen(&mut a, 100).remove(0);
    let x = top[..top.find("Images").unwrap()].chars().count() as u16;
    click(&mut a, LEFT, Position::new(x, 0));
    assert!(!a.typing && a.tab == Tab::Images && a.find[0] == "w");
    press(&mut a, &[KeyCode::Char('q')]);
    assert!(a.find[Tab::Images as usize].is_empty());
  }

  #[test]
  fn switches_tabs() {
    let mut a = app();
    assert_eq!(a.tab, Tab::Containers);
    for (key, want) in [
      (KeyCode::Char('4'), Tab::Volumes),
      (KeyCode::Char('5'), Tab::Vm),
      (KeyCode::Tab, Tab::Containers),
      (KeyCode::Tab, Tab::Projects),
      (KeyCode::BackTab, Tab::Containers),
      (KeyCode::BackTab, Tab::Vm),
      (KeyCode::Char('6'), Tab::Vm),
      (KeyCode::Char('3'), Tab::Images),
      (KeyCode::Char('2'), Tab::Projects),
      (KeyCode::Char('1'), Tab::Containers),
    ] {
      press(&mut a, &[key]);
      assert_eq!(a.tab, want, "{key:?}");
    }

    // a click on a tab's number or name
    let top = screen(&mut a, 100).remove(0);
    let x = |text: &str| top[..top.find(text).unwrap()].chars().count() as u16;
    click(&mut a, LEFT, Position::new(x("Volumes") + 3, 0));
    assert_eq!(a.tab, Tab::Volumes);
    click(&mut a, LEFT, Position::new(x("5 VM"), 0));
    assert_eq!(a.tab, Tab::Vm);
    click(&mut a, LEFT, Position::new(x("5 VM") - 1, 0));
    click(&mut a, LEFT, Position::new(x("lodka v"), 0));
    assert_eq!(a.tab, Tab::Vm);
  }

  #[test]
  fn the_frame_at_three_widths() {
    let mut a = app();
    let version = format!(" lodka v{} ──", env!("CARGO_PKG_VERSION"));
    let rows = screen(&mut a, 120);
    let (top, low) = (&rows[0], &rows[23]);
    let tabs = "── 1 Containers  2 Projects  3 Images  4 Volumes  5 VM ──";
    assert!(top.starts_with(tabs), "{top}");
    assert!(top.ends_with(&version), "{top}");
    assert!(low.starts_with("── ● running ────"), "{low}");
    assert!(low.ends_with("── ? | space stop | x shell | delete ──"), "{low}");

    // narrower, the version gives way, then the names of the other tabs, the VM's state, the
    // last hints
    let rows = screen(&mut a, 76);
    assert!(rows[0].ends_with(&version) && rows[0].contains("5 VM ──"), "{}", rows[0]);
    let rows = screen(&mut a, 66);
    assert!(rows[0].starts_with(tabs), "{}", rows[0]);
    assert!(!rows[0].contains("lodka"), "{}", rows[0]);

    let rows = screen(&mut a, 44);
    assert!(rows[0].starts_with("── 1 Containers  2  3  4  5 ──"), "{}", rows[0]);
    assert!(rows[23].ends_with("──── ? | space stop | x shell | delete ──"), "{}", rows[23]);
    assert!(!rows[23].contains("running"), "{}", rows[23]);
    assert_eq!(screen(&mut a, 24)[23], "────── ? | space stop ──");

    press(&mut a, &[KeyCode::Char('4')]);
    assert!(screen(&mut a, 34)[0].starts_with("── 1  2  3  4 Volumes  5 ──"));

    // tiny, nothing breaks
    for (w, h) in [(1, 1), (5, 2), (12, 3), (20, 4)] {
      press(&mut a, &[KeyCode::Tab, KeyCode::Char('i'), KeyCode::Char('?')]);
      screen_of(&mut a, w, h);
      press(&mut a, &[KeyCode::Esc, KeyCode::Char('d')]);
      screen_of(&mut a, w, h);
      press(&mut a, &[KeyCode::Esc]);
    }
  }

  #[test]
  fn colors_of_the_frame() {
    let mut a = app();
    let bold = |x: Shown| x.modifier.contains(Modifier::BOLD);
    assert_eq!(color_of(&mut a, "1 Containers", "1 Containers"), widgets::KEY);
    assert!(bold(cell_of(&mut a, "1 Containers", "Containers")));
    let other = cell_of(&mut a, "1 Containers", "Images");
    assert!(!bold(other.clone()) && other.modifier.contains(Modifier::DIM));
    assert_eq!(color_of(&mut a, "1 Containers", "──"), widgets::BORDER);

    // a hint's key is lit, alone or inside its word
    assert_eq!(color_of(&mut a, "| x shell", "?"), widgets::KEY);
    assert_eq!(color_of(&mut a, "| x shell", "delete"), widgets::KEY);
    assert_eq!(color_of(&mut a, "| x shell", "elete"), TEXT);
    assert_eq!(color_of(&mut a, "| x shell", "space"), widgets::KEY);
    assert_eq!(color_of(&mut a, "| x shell", "stop"), TEXT);
    assert_eq!(color_of(&mut a, "| x shell", "● running"), Color::Green);
    assert_eq!(color_of(&mut a, "| x shell", "running"), TEXT);

    // the selected row is one gray bar from edge to edge, in the text color
    press(&mut a, &[KeyCode::Down]);
    let cells = cells(&mut a, 120, 24);
    let bar = |y: usize| cells[y * 120..(y + 1) * 120].iter().all(|x| x.bg == Color::DarkGray);
    assert!(bar(4) && !bar(3) && !bar(5));
    assert_eq!(cell_of(&mut a, "shop-api-1", "●").fg, Color::Green);
    assert_eq!(cell_of(&mut a, "shop-db-1", "●").fg, TEXT);
  }

  #[test]
  fn help_opens_over_the_list() {
    let mut a = app();
    press(&mut a, &[KeyCode::Char('?')]);
    let rows = screen(&mut a, 80);
    for x in [
      "╭─ Containers ─",
      "enter   open: logs, env, processes, info",
      "space   start or stop",
      "g G     the first row, the last",
      "s S     sort by the next column, turn the order",
      "esc close ─╯",
    ] {
      row(&rows, x);
    }

    // the tab's keys, then those of every tab; none the screen says by itself
    let y = |x: &str| rows.iter().position(|r| r.contains(x)).unwrap();
    assert!(
      y("c       copy the name") < y("1-5     tabs") && y("1-5     tabs") < y("q       quit")
    );
    assert!(!["wheel", "click"].iter().any(|x| rows.concat().contains(x)));
    assert_eq!(color_of(&mut a, "start or stop", "space"), widgets::KEY);

    // a key it lists goes through: the help closes, the key does what it says
    press(&mut a, &[KeyCode::Down]);
    assert!(!a.help && at(&mut a) == "shop-db-1");
    press(&mut a, &[KeyCode::Char('?'), KeyCode::Char('d')]);
    assert!(!a.help && said(&a).starts_with("Delete container? shop-db-1 "));
    press(&mut a, &[KeyCode::Esc]);

    // its own key, Esc and q only close it
    for close in [KeyCode::Char('?'), KeyCode::Esc, KeyCode::Char('q')] {
      press(&mut a, &[KeyCode::Char('?')]);
      assert_eq!(press(&mut a, &[close]), Action::None, "{close:?}");
      assert!(!a.help && a.window.is_none() && at(&mut a) == "shop-db-1", "{close:?}");
    }

    // a click outside closes it, one inside doesn't
    press(&mut a, &[KeyCode::Char('?')]);
    screen(&mut a, 80);
    let mid = a.hits.window.as_position();
    click(&mut a, LEFT, Position::new(mid.x + 3, mid.y + 3));
    click(&mut a, MouseEventKind::ScrollDown, Position::new(0, 0));
    assert!(a.help && at(&mut a) == "shop-db-1");
    click(&mut a, LEFT, Position::new(0, 5));
    assert!(!a.help && at(&mut a) == "shop-db-1");

    // each tab's own
    for (tab, title, keys) in [
      ('2', "╭─ Projects ─", "enter   open: its containers, volumes, networks"),
      ('3', "╭─ Images ─", "d       delete"),
      ('4', "╭─ Volumes ─", "x       shell in a container that has it"),
      ('5', "╭─ VM ─", "enter   clean what can go of the disk"),
    ] {
      press(&mut a, &[KeyCode::Char(tab), KeyCode::Char('?')]);
      let rows = screen(&mut a, 80);
      row(&rows, title);
      row(&rows, keys);
      assert!(tab == '2' || !rows.concat().contains("restart"), "{tab}");
      press(&mut a, &[KeyCode::Esc]);
    }
  }

  #[test]
  fn q_quits_the_main_screen_and_closes_what_is_over_it() {
    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    let ctrl_c_ru = KeyEvent::new(KeyCode::Char('с'), KeyModifiers::CONTROL);
    for tab in ['1', '2', '3', '4', '5'] {
      let mut a = app();
      press(&mut a, &[KeyCode::Char(tab)]);
      assert_eq!(press(&mut a, &[KeyCode::Char('q')]), Action::Quit, "{tab}");
      assert_eq!(press(&mut a, &[KeyCode::Char('й')]), Action::Quit, "{tab}");
    }

    // over it, in a window or the help, it is Esc; Ctrl+C quits from anywhere
    for open in [KeyCode::Char('?'), KeyCode::Char('d'), KeyCode::Char(' ')] {
      let mut a = app();
      for q in ['q', 'й'] {
        press(&mut a, &[open]);
        assert!(a.help || a.window.is_some(), "{open:?}");
        assert_eq!(press(&mut a, &[KeyCode::Char(q)]), Action::None, "{open:?}");
        assert!(!a.help && a.window.is_none() && a.jobs == 0, "{open:?}");
      }

      press(&mut a, &[open]);
      assert_eq!(a.handle_key(ctrl_c, Instant::now()), Action::Quit, "{open:?}");
      assert_eq!(a.handle_key(ctrl_c_ru, Instant::now()), Action::Quit, "{open:?}");
    }

    // the info panel closes too; on a tab without it q quits
    let mut a = app();
    assert_eq!(press(&mut a, &[KeyCode::Char('i'), KeyCode::Char('q')]), Action::None);
    assert!(!a.panel);
    press(&mut a, &[KeyCode::Char('i'), KeyCode::Char('2')]);
    assert_eq!(press(&mut a, &[KeyCode::Char('q')]), Action::Quit);
  }

  #[test]
  fn a_key_with_ctrl_or_alt_is_not_the_key() {
    // Ctrl+R out of a shell's habit restarts nothing, Ctrl+D asks nothing, Ctrl+Space stops
    // nothing; Shift is how a capital comes
    let mut a = app();
    for held in [KeyModifiers::CONTROL, KeyModifiers::ALT, KeyModifiers::SUPER] {
      for c in ['r', 'd', ' ', 'x', '2', 'j', 'к'] {
        let key = KeyEvent::new(KeyCode::Char(c), held);
        assert_eq!(a.handle_key(key, Instant::now()), Action::None, "{held:?} {c}");
      }
    }

    assert!(a.jobs == 0 && a.window.is_none() && a.tab == Tab::Containers);
    assert_eq!(at(&mut a), "shop-api-1");
    a.handle_key(KeyEvent::new(KeyCode::Char('G'), KeyModifiers::SHIFT), Instant::now());
    assert_eq!(at(&mut a), "sick");
  }

  #[test]
  fn a_message_stays_until_the_next_key() {
    let mut a = app();
    assert_eq!(press(&mut a, &[KeyCode::Char('c')]), Action::Copy("shop-api-1".into()));
    let low = screen(&mut a, 120).remove(23);
    assert!(low.starts_with("── Copied ──") && !low.contains("running"), "{low}");
    press(&mut a, &[KeyCode::Down]);
    assert!(screen(&mut a, 120)[23].starts_with("── ● running ──"));

    // an error is red; the last hints give way to it, then it is cut
    a.msg = warn("Cannot stop shop-web-1: no such container: 02c8706b9079 is not there now");
    let low = screen(&mut a, 100).remove(23);
    assert!(low.starts_with(
      "── Cannot stop shop-web-1: no such container: 02c8706b9079 is not there now ──"
    ));
    assert!(low.ends_with("── ? | space stop ──"), "{low}");
    assert_eq!(color_of(&mut a, "| space stop", "Cannot"), Color::Red);
    let low = screen(&mut a, 60).remove(23);
    assert_eq!(low, "── Cannot stop shop-web-1: no such cont… ─ ? | space stop ──");
  }

  #[test]
  fn says_why_a_list_is_empty() {
    let now = Instant::now();
    let nowhere = || Docker::new("/nonexistent/docker.sock".into());
    let mid = |a: &mut App| screen(a, 80)[1..23].concat().trim().to_string();

    // a stopped VM opens on its tab, the others say so
    let mut a = App::new(nowhere(), Vm::Stopped, vm::Info::sample(), now);
    assert_eq!(a.tab, Tab::Vm);
    assert!(screen(&mut a, 60)[23].starts_with("── ○ stopped ──"));
    assert!(!screen(&mut a, 80).concat().contains("measuring"));
    for tab in ['1', '2', '3', '4'] {
      press(&mut a, &[KeyCode::Char(tab)]);
      assert_eq!(mid(&mut a), "the VM is stopped: lodka start starts it");
      assert!(screen(&mut a, 80)[23].ends_with("──── ? ──"));
      assert_eq!(
        press(&mut a, &[KeyCode::Char(' '), KeyCode::Char('d'), KeyCode::Enter]),
        Action::None
      );
    }

    assert_eq!(color_of(&mut a, "the VM is stopped", "the VM"), DIM);

    // one that isn't read yet
    for (vm, want) in [
      (Vm::Starting, "the VM is starting…"),
      (Vm::Asleep, "the VM is waking…"),
      (Vm::Up, "reading…"),
    ] {
      let mut a = App::new(nowhere(), vm, vm::Info::sample(), now);
      assert_eq!((a.tab, mid(&mut a).as_str()), (Tab::Containers, want));
    }

    // Docker that doesn't answer: the socket is not there
    let mut a = App::new(nowhere(), Vm::Up, vm::Info::sample(), now);
    a.tick(now);
    assert_eq!(mid(&mut a), "Docker does not answer: any key asks again");
    assert!(screen(&mut a, 100)[23].starts_with("── Docker's socket: No such file or directory"));
    assert_eq!(color_of(&mut a, "── ? ──", "Docker's socket"), Color::Red);

    // and lists with nothing in them
    let mut a = app();
    (a.containers, a.images, a.volumes) = (vec![], vec![], vec![]);
    let empty = [
      ('1', "no containers"),
      ('2', "no Compose projects"),
      ('3', "no images"),
      ('4', "no volumes"),
    ];
    for (tab, want) in empty {
      press(&mut a, &[KeyCode::Char(tab)]);
      assert_eq!(mid(&mut a), want);
      assert_eq!(
        press(&mut a, &[KeyCode::Char('d'), KeyCode::Char('c'), KeyCode::Right]),
        Action::None
      );
    }
  }

  #[test]
  fn the_mouse_selects_and_opens() {
    let now = Instant::now();
    let (mut a, _f) = linked(recorded(), now);
    let rows = screen(&mut a, 100);
    let y = |text: &str| rows.iter().position(|x| x.contains(text)).unwrap() as u16;

    // a click selects, the wheel moves by 3 and stops at either end, a click on the selected
    // container opens its logs
    click(&mut a, LEFT, Position::new(40, y("shop-web-1")));
    assert_eq!(at(&mut a), "shop-web-1");
    click(&mut a, MouseEventKind::ScrollDown, Position::new(0, 0));
    assert_eq!(at(&mut a), "healthy");
    click(&mut a, MouseEventKind::ScrollUp, Position::new(0, 0));
    click(&mut a, MouseEventKind::ScrollUp, Position::new(0, 0));
    assert_eq!(at(&mut a), "shop-api-1");
    click(&mut a, LEFT, Position::new(99, y("notes")));
    assert!(at(&mut a) == "notes" && a.logs.is_none());
    click(&mut a, LEFT, Position::new(5, y("notes")));
    assert!(a.logs.is_some());
    press(&mut a, &[KeyCode::Esc]);

    // not the lines, an empty row or a move
    for (x, y) in [(5, 0), (5, 23), (5, 20)] {
      click(&mut a, LEFT, Position::new(x, y));
    }

    click(&mut a, MouseEventKind::Moved, Position::new(5, y("old")));
    click(&mut a, MouseEventKind::Down(MouseButton::Right), Position::new(5, y("old")));
    assert!(at(&mut a) == "notes" && a.logs.is_none());
  }

  // MARK: Sleep

  #[test]
  fn decides_when_to_hold_docker() {
    let t = Instant::now();
    let after = |s: u64| t + Duration::from_secs(s);
    let held = |a: &mut App, on: bool| a.link.events = on.then(|| UnixStream::pair().unwrap().0);
    let mut a = app();
    a.link.used = t;

    // the start is the person at the UI: it connects, and wakes a sleeping VM; one that boots
    // has no Docker yet, a stopped one none at all
    for (vm, want) in [
      (Vm::Up, Step::Connect),
      (Vm::Asleep, Step::Connect),
      (Vm::Starting, Step::Stay),
      (Vm::Stopped, Step::Stay),
    ] {
      a.vm = vm;
      assert_eq!(a.step(t), want, "{vm:?}");
    }

    // while a container runs the VM is awake anyway: the connection stays
    (a.vm, a.link.wanted) = (Vm::Up, false);
    held(&mut a, true);
    assert!(a.running() > 0);
    assert_eq!(a.step(after(36_000)), Step::Stay);

    // with nothing running, for a minute after the last key or click
    a.containers.retain(|x| !x.up());
    assert_eq!((a.step(after(59)), a.step(after(60))), (Step::Stay, Step::LetGo));
    a.touch(after(100));
    assert_eq!((a.step(after(159)), a.step(after(160))), (Step::Stay, Step::LetGo));

    // not under a job or a read, nor when the VM never sleeps
    a.jobs = 1;
    assert_eq!(a.step(after(600)), Step::Stay);
    (a.jobs, a.measuring) = (0, true);
    assert_eq!(a.step(after(600)), Step::Stay);
    (a.measuring, a.info.conf.sleep) = (false, None);
    assert_eq!(a.step(after(600)), Step::Stay);
    a.info.conf.sleep = Some(Duration::from_secs(60));
    assert_eq!(a.step(after(600)), Step::LetGo);

    // a stopped VM has nothing to hold
    a.vm = Vm::Stopped;
    assert_eq!(a.step(t), Step::LetGo);

    // let go, the UI asks nothing: the VM sleeps, and stays asleep
    held(&mut a, false);
    (a.vm, a.link.left) = (Vm::Up, Some(after(160)));
    assert_eq!(a.step(after(200)), Step::Stay);
    a.vm = Vm::Asleep;
    assert_eq!(a.step(after(360_000)), Step::Stay);

    // until a key or a click, or the VM awake for someone else
    a.touch(after(400));
    assert_eq!(a.step(after(400)), Step::Connect);
    a.link.wanted = false;
    a.see(Vm::Up);
    assert_eq!(a.step(after(400)), Step::Connect);

    // awake past its sleep time and a while, someone else keeps it up: their containers show
    a.link.wanted = false;
    assert_eq!((a.step(after(249)), a.step(after(250))), (Step::Stay, Step::Connect));
    a.info.conf.sleep = Some(Duration::from_secs(300));
    assert_eq!((a.step(after(489)), a.step(after(490))), (Step::Stay, Step::Connect));

    // Docker ended the events itself, or didn't answer: one look soon, whatever the sleep time
    a.link.lost = true;
    assert_eq!((a.step(after(189)), a.step(after(190))), (Step::Stay, Step::Connect));
    a.link.looked = true;
    assert_eq!(a.step(after(360_000)), Step::Stay);

    // and asked until it answers when the VM is awake anyway: sleep off, or a container running
    a.info.conf.sleep = None;
    assert_eq!((a.step(after(189)), a.step(after(190))), (Step::Stay, Step::Connect));
    (a.info.conf.sleep, a.containers) = (Some(Duration::from_secs(300)), app().containers);
    assert_eq!((a.step(after(189)), a.step(after(190))), (Step::Stay, Step::Connect));
  }

  #[test]
  fn drops_what_was_typed_while_aside() {
    use std::fs::File;
    use std::os::fd::FromRawFd;

    // a terminal of our own in line mode, as while `lodka start` runs, a Space typed into it:
    // the bytes to read once it is back in raw mode
    let typed = |drop: bool| {
      let (mut master, mut slave, mut n) = (0, 0, 0);
      let (name, mode, size) = (std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut());
      // SAFETY: the two descriptors are written to, the rest may be null
      assert_eq!(unsafe { libc::openpty(&mut master, &mut slave, name, mode, size) }, 0);
      // SAFETY: openpty opened both, owned from here on
      let (mut master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
      master.write_all(b" ").unwrap();
      if drop {
        drop_typed(slave.as_raw_fd()).unwrap();
      }

      // SAFETY: termios is plain data that tcgetattr fills, FIONREAD writes one int
      unsafe {
        let mut mode: libc::termios = std::mem::zeroed();
        libc::tcgetattr(slave.as_raw_fd(), &mut mode);
        libc::cfmakeraw(&mut mode);
        libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &mode);
        libc::ioctl(slave.as_raw_fd(), libc::FIONREAD, &mut n);
      }

      n
    };

    assert_eq!((typed(false), typed(true)), (1, 0));
  }

  #[test]
  fn connects_again_when_docker_ends_the_events() {
    let t = Instant::now();
    let after = |s: u64| t + Duration::from_secs(s);
    // a stream that ends at once, as when dockerd restarts in the VM
    let ended = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n";
    let start = |routes: Vec<(&'static str, Vec<u8>)>| {
      let f = fake([vec![("GET /events", ended.to_vec())], routes].concat());
      let mut a = App::new(f.docker.clone(), Vm::Up, vm::Info::sample(), t);
      a.at = NOW;
      (a, f)
    };

    // the lists read `n` times, the events ended each time
    let lost = |a: &mut App, f: &Fake, now: Instant, n: usize| {
      let done = |a: &App| a.loaded && !a.reads() && a.link.events.is_none();
      settle(a, now, |a| asked(f, "GET /volumes") == n && done(a));
      assert_eq!((asked(f, "GET /events"), a.link.lost), (n, true));
    };

    // containers run, the VM is awake anyway: every half a minute until Docker keeps them
    let (mut a, f) = start(recorded());
    lost(&mut a, &f, t, 1);
    assert!(a.running() > 0);
    a.tick(after(29));
    assert_eq!(asked(&f, "GET /events"), 1);
    lost(&mut a, &f, after(30), 2);
    a.tick(after(59));
    assert_eq!(asked(&f, "GET /events"), 2);
    lost(&mut a, &f, after(60), 3);

    // nothing runs: one look soon, not after the sleep time, and no second that keeps the VM up
    let (mut a, f) = start(idle());
    lost(&mut a, &f, t, 1);
    a.tick(after(29));
    assert_eq!(asked(&f, "GET /events"), 1);
    lost(&mut a, &f, after(30), 2);
    a.tick(after(36_000));
    assert_eq!(asked(&f, "GET /events"), 2);

    // a key asks again; with sleep off the UI asks by itself, as it would hold
    press(&mut a, &[KeyCode::Char('j')]);
    lost(&mut a, &f, after(36_000), 3);
    a.info.conf.sleep = None;
    lost(&mut a, &f, after(36_030), 4);
    lost(&mut a, &f, after(36_060), 5);
  }

  #[test]
  fn lets_go_of_docker_after_a_minute_idle() {
    let t = Instant::now();
    let after = |s: u64| t + Duration::from_secs(s);
    let (mut a, f) = linked(idle(), t);
    let open = |f: &Fake| f.open.load(Ordering::SeqCst);

    // one connection, to the events; the lists were read once and are not polled
    f.wait_open(1);
    let once = ["GET /events", "GET /containers/json?all=1", "GET /images/json", "GET /volumes"];
    assert_eq!(f.asked(), once);
    a.tick(after(59));
    assert!(a.link.events.is_some() && open(&f) == 1);

    // a minute after the start it lets go: no connection, no request, whatever the time
    a.tick(after(60));
    f.wait_open(0);
    for s in [61, 100, 125] {
      a.tick(after(s));
    }

    a.see(Vm::Asleep);
    for s in [126, 600, 360_000] {
      a.tick(after(s));
    }

    thread::sleep(Duration::from_millis(50));
    assert_eq!((f.asked().len(), open(&f), a.link.events.is_none()), (4, 0, true));

    // the bottom line says it sleeps, the lists stay as they were
    let rows = screen(&mut a, 120);
    assert!(rows[23].starts_with("── ● asleep ──"), "{}", rows[23]);
    row(&rows, "○ exited now");

    // a move of the mouse and `q` are not the person at it
    click(&mut a, MouseEventKind::Moved, Position::new(3, 3));
    a.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE), after(360_001));
    a.tick(after(360_001));
    thread::sleep(Duration::from_millis(50));
    assert_eq!((f.asked().len(), open(&f)), (4, 0));

    // a key connects again and reads everything
    a.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), after(360_002));
    read(&mut a, &f, after(360_002), 2);
    f.wait_open(1);
    assert_eq!(f.asked()[4..], once);
    a.see(Vm::Up);
    a.tick(after(360_003));
    assert_eq!(f.asked().len(), 8);

    // and a minute after that key it lets go again; so after a click
    a.tick(after(360_062));
    f.wait_open(0);
    let m = MouseEvent { kind: LEFT, column: 3, row: 4, modifiers: KeyModifiers::NONE };
    a.handle_mouse(m, after(360_100));
    read(&mut a, &f, after(360_100), 3);
    f.wait_open(1);
    assert_eq!(f.asked().len(), 12);
  }

  #[test]
  fn connects_when_the_vm_wakes_for_someone_else() {
    let t = Instant::now();
    let after = |s: u64| t + Duration::from_secs(s);
    let (mut a, f) = linked(idle(), t);
    a.tick(after(60));
    f.wait_open(0);
    a.see(Vm::Asleep);
    a.tick(after(1000));

    // `docker run` in another terminal woke it: its container shows without a key
    a.see(Vm::Up);
    read(&mut a, &f, after(1001), 2);
    f.wait_open(1);
    assert_eq!(asked(&f, "GET /containers/json"), 2);

    // with nothing running it lets go a minute later, and the VM sleeps again
    a.tick(after(1060));
    assert!(a.link.events.is_some());
    a.tick(after(1061));
    f.wait_open(0);

    // a VM still awake long after: someone uses it, so the UI looks again
    a.tick(after(1150));
    assert_eq!(asked(&f, "GET /events"), 2);
    read(&mut a, &f, after(1151), 3);
    assert_eq!(asked(&f, "GET /events"), 3);

    // once: nothing ran, and a look keeps the VM awake as a use does. A second UI's look
    // must not pass for that someone, nor this one's for the other
    a.tick(after(1211));
    f.wait_open(0);
    a.tick(after(1301));
    a.tick(after(9000));
    assert_eq!((asked(&f, "GET /events"), a.link.events.is_none()), (3, true));

    // a key is the person back: it connects, and a look is due again after it
    press(&mut a, &[KeyCode::Down]);
    read(&mut a, &f, after(9001), 4);
    a.tick(after(9061));
    f.wait_open(0);
    a.tick(after(9150));
    assert_eq!(asked(&f, "GET /events"), 4);
    read(&mut a, &f, after(9151), 5);
    assert_eq!(asked(&f, "GET /events"), 5);
  }

  #[test]
  fn stays_with_docker_while_containers_run() {
    let t = Instant::now();
    let after = |s: u64| t + Duration::from_secs(s);
    let (mut a, f) = linked(recorded(), t);
    assert!(a.running() > 0);

    // hours without a key: the events stay, CPU and memory are read for the bottom line
    a.tick(after(36_000));
    assert!(a.link.events.is_some());
    settle(&mut a, after(36_000), |a| !a.sampling && a.stats.len() == a.running());
    assert_eq!(asked(&f, "GET /containers/") - 1, a.running());
    a.tick(after(36_001));
    assert!(!a.sampling);
    settle(&mut a, after(36_002), |a| !a.sampling);
    assert_eq!(asked(&f, "GET /containers/") - 1, 2 * a.running());

    // on the other tabs too, for the bottom line; not under the logs
    press(&mut a, &[KeyCode::Char('2')]);
    a.tick(after(36_010));
    assert!(a.sampling);
    settle(&mut a, after(36_010), |a| !a.sampling);
    press(&mut a, &[KeyCode::Char('1'), KeyCode::Enter]);
    assert!(a.logs.is_some());
    a.tick(after(36_020));
    assert!(!a.sampling);

    // the lists were read once: nothing polls them
    assert_eq!(asked(&f, "GET /containers/json"), 1);

    // an event reads them again, at once
    a.take(Msg::Changed(a.link.n), after(36_021));
    settle(&mut a, after(36_021), |a| !a.reads());
    assert_eq!(asked(&f, "GET /containers/json"), 2);
    // one of an older connection doesn't
    a.take(Msg::Changed(a.link.n - 1), after(36_022));
    assert!(!a.reads());

    // a stopped VM has no lists and no connection
    drop(a.logs.take());
    a.see(Vm::Stopped);
    a.tick(after(36_030));
    f.wait_open(0);
    assert!(a.containers.is_empty() && !a.loaded && a.df.is_none());
  }

  #[test]
  fn the_disk_usage_is_read_for_what_shows_it() {
    let t = Instant::now();
    let (mut a, f) = linked(recorded(), t);
    let measured = |f: &Fake| asked(f, "GET /system/df");
    let change = |a: &mut App, n: usize| {
      a.take(Msg::Changed(a.link.n), t);
      read(a, &f, t, n);
    };

    // the containers show without it, however often they change: dockerd walks every volume
    // and layer for it
    change(&mut a, 2);
    change(&mut a, 3);
    assert_eq!((measured(&f), a.df.is_none()), (0, true));

    // the VM tab shows it: read once there, and again after a change
    press(&mut a, &[KeyCode::Char('5')]);
    settle(&mut a, t, |a| a.df.is_some() && !a.reads());
    assert!(screen(&mut a, 100).iter().any(|x| x.contains("Build cache")));
    a.tick(t);
    assert_eq!(measured(&f), 1);
    change(&mut a, 4);
    settle(&mut a, t, |a| measured(&f) == 2 && !a.reads());

    // it failed: said in red, not asked in a loop; a key reads again
    a.take(Msg::Df(Err(io::Error::other("layer store is busy"))), t);
    assert!(screen(&mut a, 100)[23].starts_with("── Docker's disk usage: layer store is busy ──"));
    a.tick(t);
    assert_eq!((measured(&f), a.reads()), (2, false));
    press(&mut a, &[KeyCode::Down]);
    settle(&mut a, t, |a| measured(&f) == 3 && !a.reads());
    assert!(!a.failed);

    // so do Projects and a project's page, for their volumes, Images, for their sums, and
    // Volumes; not the details of a container
    press(&mut a, &[KeyCode::Char('2')]);
    change(&mut a, 6);
    settle(&mut a, t, |a| measured(&f) == 4 && !a.reads());
    press(&mut a, &[KeyCode::Enter]);
    change(&mut a, 7);
    settle(&mut a, t, |a| measured(&f) == 5 && !a.reads());

    press(&mut a, &[KeyCode::Char('3')]);
    change(&mut a, 8);
    settle(&mut a, t, |a| measured(&f) == 6 && !a.reads());
    press(&mut a, &[KeyCode::Char('4')]);
    change(&mut a, 9);
    settle(&mut a, t, |a| measured(&f) == 7 && !a.reads());
    press(&mut a, &[KeyCode::Char('1'), KeyCode::Char('i')]);
    change(&mut a, 10);
    assert_eq!(measured(&f), 7);

    // a container's delete says what it wrote, once that is read
    a.df = None;
    press(&mut a, &[KeyCode::Char('G'), KeyCode::Char('d')]);
    let asks = "Delete container? sick will be stopped and deleted with the … it wrote.";
    assert_eq!(said(&a), asks);
    row(&screen(&mut a, 100), "with the … it wrote.");
    let asked = a.window.as_ref().and_then(|x| x.what().cloned());
    assert!(asked.is_some());

    // gone meanwhile, with the selection on another row: the dialog stays about `sick`
    a.containers.retain(|x| x.name() != "sick");
    screen(&mut a, 100);
    assert_ne!(at(&mut a), "sick");
    settle(&mut a, t, |a| measured(&f) == 8 && !a.reads());
    assert_eq!(said(&a), asks.replace('…', "4K"));
    row(&screen(&mut a, 100), "with the 4K it wrote.");
    assert_eq!(a.window.as_ref().and_then(|x| x.what().cloned()), asked);
    assert_eq!(press(&mut a, &[KeyCode::Esc]), Action::None);
    assert!(a.window.is_none());
  }

  #[test]
  fn the_lists_do_not_wait_for_the_disk_usage() {
    let (mut a, now) = (app(), Instant::now());
    let (containers, images, volumes, df) = lists();
    a.read();
    assert!(a.reading && !a.unmeasured);

    // the lists are in before dockerd has measured, and a change reads them again at once
    a.measuring = true;
    a.take(Msg::Lists(Ok((vec![], images, volumes))), now);
    assert!(a.containers.is_empty() && !a.reading && a.unmeasured);
    a.read();
    assert!(a.reading && !a.stale);

    // what was measured before the change is to measure once more
    a.take(Msg::Lists(Ok((containers, vec![], vec![]))), now);
    a.take(Msg::Df(Ok(df)), now);
    assert!(a.containers.len() == 11 && a.df.is_some() && !a.measuring && a.unmeasured);
  }

  #[test]
  fn a_failed_read_is_asked_again() {
    let t = Instant::now();
    let broken = json("500 Internal Server Error", r#"{"message":"layer store is busy"}"#);
    let f = quiet([vec![("GET /volumes", broken)], recorded()].concat());
    let mut a = App::new(f.docker.clone(), Vm::Up, vm::Info::sample(), t);
    settle(&mut a, t, |a| a.failed && !a.reading);
    assert!(screen(&mut a, 100)[23].starts_with("── Docker: layer store is busy ──"));
    assert_eq!(color_of(&mut a, "Docker:", "Docker:"), Color::Red);
    assert_eq!((asked(&f, "GET /volumes"), a.link.events.is_some()), (1, true));

    // nothing asks by itself; a key does, on the connection it holds
    a.tick(t);
    assert_eq!(asked(&f, "GET /volumes"), 1);
    press(&mut a, &[KeyCode::Down]);
    settle(&mut a, t, |a| asked(&f, "GET /volumes") == 2 && !a.reading);
    assert_eq!((asked(&f, "GET /events"), a.failed), (1, true));

    // what changed while a read failed is read after it
    (a.reading, a.stale) = (true, true);
    a.take(Msg::Lists(Err(io::Error::other("layer store is busy"))), t);
    assert!(a.reading && !a.stale);
    settle(&mut a, t, |a| asked(&f, "GET /volumes") == 3 && !a.reading);
  }

  #[test]
  fn a_lost_stream_is_not_asked_for_again() {
    let t = Instant::now();
    let f = fake(recorded());
    let mut a = App::new(f.docker.clone(), Vm::Up, vm::Info::sample(), t);

    // its events read the lists once more; then Docker closed them: the lists stay, the UI lets
    // go until a key
    settle(&mut a, t, |a| a.loaded && !a.reads() && a.link.events.is_none());
    for _ in 0..5 {
      a.tick(t + Duration::from_secs(5));
      thread::sleep(Duration::from_millis(10));
    }

    assert_eq!((asked(&f, "GET /events"), asked(&f, "GET /containers/json")), (1, 2));
    assert!(a.msg.content.is_empty() && !a.containers.is_empty());
  }

  // MARK: Jobs

  #[test]
  fn does_what_a_key_asks_of_docker() {
    let f = fake(recorded());
    let ids = |x: &[&str]| x.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let job = |what: What, name: &str| Job { what, name: name.into(), rows: vec![] };
    let since = |n: usize| f.asked().split_off(n);
    let run = |x: Job| (f.asked().len(), x.run(&f.docker).unwrap());

    // a project starts in its order and restarts one by one; it stops in waves, each at once
    let (n, said) = run(job(What::Start(ids(&["db", "api", "web"])), "shop"));
    let start =
      ["POST /containers/db/start", "POST /containers/api/start", "POST /containers/web/start"];
    assert_eq!((said.as_str(), since(n)), ("", start.map(String::from).to_vec()));
    let (n, _) = run(job(What::Restart(ids(&["db", "web"])), "shop"));
    assert_eq!(since(n), ["POST /containers/db/restart", "POST /containers/web/restart"]);
    let (n, said) = run(job(What::Stop(vec![ids(&["web"]), ids(&["a", "b"])]), "shop"));
    let mut stops = since(n);
    stops[1..].sort();
    assert_eq!(
      stops,
      ["POST /containers/web/stop", "POST /containers/a/stop", "POST /containers/b/stop"]
    );
    assert_eq!(said, "");

    // a delete says what went; a project's networks go after its containers
    let (n, said) = run(job(What::Remove(vec![ids(&["a"])], None, vec![]), "old"));
    assert_eq!(
      (said.as_str(), since(n)),
      (
        "Deleted old",
        ["POST /containers/a/stop", "DELETE /containers/a"].map(String::from).to_vec()
      )
    );
    let (n, said) = run(job(What::Remove(vec![ids(&["a"])], Some("shop".into()), vec![]), "shop"));
    let asked = since(n);
    assert_eq!((said.as_str(), asked.len()), ("Deleted shop", 4));
    assert!(
      asked[2].starts_with("GET /networks?filters=") && asked[3] == "DELETE /networks/41856c8725be"
    );
    let (n, said) = run(job(What::RemoveImage("demo/built:1".into()), "demo/built:1"));
    assert_eq!(
      (said.as_str(), since(n)),
      ("Deleted demo/built:1", vec!["DELETE /images/demo/built:1".to_string()])
    );
    let (n, said) = run(job(What::RemoveVolume("backups".into()), "backups"));
    assert_eq!(
      (said.as_str(), since(n)),
      ("Deleted backups", vec!["DELETE /volumes/backups".to_string()])
    );

    // a clean says what Docker freed: containers first, so what they used goes too. Of the
    // build cache's 21M, as dockerd counts, images still hold all but its own 12K
    let all = vec![Prune::Containers, Prune::Images, Prune::Volumes, Prune::Build];
    let (n, said) = run(job(What::Clean(all, 12_288), "all of these"));
    assert_eq!(said, "Cleaned all of these, freed 8M");
    let asked = since(n);
    let kinds: Vec<&str> = asked.iter().map(|x| x.split('?').next().unwrap()).collect();
    assert_eq!(
      kinds,
      ["POST /containers/prune", "POST /images/prune", "POST /volumes/prune", "POST /build/prune"]
    );
    assert_eq!(asked[3], "POST /build/prune?all=1");
    let (_, said) = run(job(What::Clean(vec![Prune::Build], 12_288), "the build cache"));
    assert_eq!(said, "Cleaned the build cache, freed 12K");

    // a failure in Docker's words
    let no = json("409 Conflict", r#"{"message":"cannot remove container a: its files are busy"}"#);
    let (oops, stopped) = (b"HTTP/1.1 500 Oops\r\n\r\n".to_vec(), empty("304 Not Modified"));
    let f =
      fake(vec![("DELETE /containers/", no), ("POST /containers/c/", oops), ("POST ", stopped)]);
    let x = job(What::Remove(vec![ids(&["a", "b"])], Some("shop".into()), vec![]), "shop");
    let e = x.run(&f.docker).unwrap_err();
    assert_eq!(
      (x.verb(), e.to_string().as_str()),
      ("delete", "cannot remove container a: its files are busy")
    );
    assert!(!f.asked().iter().any(|x| x.contains("networks")));
    let x = job(What::Stop(vec![ids(&["c"])]), "web");
    assert_eq!(x.run(&f.docker).unwrap_err().to_string(), "Docker answered 500");
    for (what, verb) in [
      (What::Start(vec![]), "start"),
      (What::Stop(vec![]), "stop"),
      (What::Restart(vec![]), "restart"),
      (What::Clean(vec![], 0), "clean"),
    ] {
      assert_eq!(job(what, "x").verb(), verb);
    }
  }

  #[test]
  fn a_job_runs_beside_the_keys() {
    let t = Instant::now();
    let (mut a, f) = linked(recorded(), t);
    let Action::Job(job) = press(&mut a, &[KeyCode::Char(' '), KeyCode::Enter]) else {
      panic!("no job")
    };
    a.spawn(job);

    // its row says what is being done, and takes no other job meanwhile; the others do
    let rows = screen(&mut a, 100);
    assert_eq!(rows.iter().filter(|x| x.contains("stopping…")).count(), 1, "{rows:#?}");
    row(&rows, "stopping…  ");
    for key in [' ', 'r', 'd'] {
      assert_eq!(press(&mut a, &[KeyCode::Char(key)]), Action::None);
      assert!(a.window.is_none(), "{key}");
    }

    press(&mut a, &[KeyCode::Down, KeyCode::Char('d')]);
    assert!(a.window.is_some());
    press(&mut a, &[KeyCode::Esc, KeyCode::Char('G')]);
    assert!(matches!(press(&mut a, &[KeyCode::Char(' '), KeyCode::Enter]), Action::Job(_)));

    // done, the rows are as Docker has them: the lists are read again
    settle(&mut a, t, |a| a.jobs == 0 && !a.reads());
    assert!(a.busy.is_empty() && a.msg.content.is_empty());
    assert_eq!((asked(&f, "POST /containers/"), asked(&f, "GET /containers/json")), (1, 2));
    assert!(!screen(&mut a, 100).concat().contains("stopping…"));

    // what a delete or a clean did is said on the bottom line
    press(&mut a, &[KeyCode::Char('5')]);
    settle(&mut a, t, |a| a.df.is_some());
    press(&mut a, &[KeyCode::Char('G'), KeyCode::Up, KeyCode::Up, KeyCode::Up, KeyCode::Up]);
    press(&mut a, &[KeyCode::Enter]);
    a.entered = None;
    let Action::Job(job) = press(&mut a, &[KeyCode::Enter]) else { panic!() };
    a.spawn(job);
    row(&screen(&mut a, 100), " Containers      124K     16K  cleaning…");
    settle(&mut a, t, |a| a.jobs == 0 && !a.reads());
    assert!(screen(&mut a, 100)[23].starts_with("── Cleaned stopped containers, freed 16K ──"));

    // a failure in a window, in Docker's words; under a window open already, on the bottom line
    let failed = |a: &mut App| {
      let job = Job { what: What::Stop(vec![]), name: "web".into(), rows: vec![] };
      a.take(Msg::Done(job, Err(io::Error::other("no"))), t);
    };

    failed(&mut a);
    assert_eq!(said(&a), "Cannot stop web: no");
    let rows = screen(&mut a, 100);
    row(&rows, "╭─ Cannot stop ─");
    row(&rows, "│  web: no ");
    row(&rows, "[ OK ]");

    failed(&mut a);
    assert_eq!(a.msg, warn("Cannot stop: web: no"));
    for close in [KeyCode::Enter, KeyCode::Esc, KeyCode::Char('q')] {
      assert_eq!(press(&mut a, &[close]), Action::None);
      assert!(a.window.is_none());
      failed(&mut a);
    }
  }
}
