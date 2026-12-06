// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! The process that runs the VM (`lodka _vm`, started by `lodka start`): makes the disk, the SSH
//! key and the network on first use, boots the guest, serves Docker's socket and the control
//! channel, forwards the guest's ports to the Mac's localhost, and powers the guest off cleanly
//! on SIGTERM. Tells the guest at boot the Mac's time zone and where its Docker socket is. A box
//! has no network card, shares and ports: lodka's proxy and key gateway are its way out.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::{env, thread};

use lodka_proto::{
  BOX_ARG, CONTROL_PORT, Ctl, DOCKER_PORT, EGRESS_PORT, FORWARD_PORT, GATEWAY_PORT, POWEROFF_WAIT,
  ROSETTA_ARG, ROSETTA_TAG,
};
use lodka_vmm::balloon::Balloon;
use lodka_vmm::blk::Blk;
use lodka_vmm::console::{Console, Rng};
use lodka_vmm::fs::{Fs, Rules};
use lodka_vmm::machine::{Config, Machine, Stop, Stopper};
use lodka_vmm::net::Net;
use lodka_vmm::rosetta;
use lodka_vmm::vsock::{self, Connector, Listener, Vsock};

use crate::dirs::{self, GIB, NO_ROSETTA, Settings, mkdir};
use crate::egress::{self, Egress};
use crate::ports::{ACCEPT_AGAIN, Dial, Ports};
use crate::{bad, gateway, http, share};

/// How often the guest's clock is set from the Mac's; it stands still while the Mac sleeps.
const TIME_EVERY: Duration = Duration::from_secs(30);
/// How long a control line may wait for the guest to take it.
const SEND_WAIT: Duration = Duration::from_secs(1);
/// The VM's lock, which a rebooted VM leaves open for the next one in its process.
const LOCK_FD_VAR: &str = "LODKA_LOCK_FD";
/// The most connections a box's proxy, or its gateway, serves at once: a browser opens 6 a
/// host, a package manager 16 to 50.
const BOX_CONNS: u64 = 512;
/// The longest kernel command line: arm64's COMMAND_LINE_SIZE, less its NUL. The kernel cuts
/// a longer one short.
const CMDLINE_MAX: usize = 2047;

pub fn serve() -> io::Result<()> {
  let t0 = Instant::now();
  // Each connection to a forwarded port takes five files here, whatever the shares.
  lodka_vmm::raise_nofile();
  let signals = block_signals();
  let lock = lock()?;
  // A VM that didn't stop cleanly left its address behind; this one gets a new network.
  dirs::clear_state();
  mkdir(&dirs::data_dir())?;

  // lodka.conf as `lodka start` made it; a reboot's VM loads it.
  let conf = env::var(dirs::SETTINGS_VAR).ok();
  let s = match &conf {
    Some(x) => Settings::parse(x)?,
    None => Settings::load()?,
  };

  // A box's sizes are the defaults, whatever lodka.conf sets for lodka's VM; no Mac folders,
  // and no Rosetta, whose files come over virtio-fs: no file server faces the agent.
  let boxed = dirs::boxed().is_some();
  let s = match boxed {
    true => Settings { shares: vec![], rosetta: false, ..Settings::default() },
    false => s,
  };

  let guest = dirs::guest_dir()?;
  let (disk, blank) = disk(&s)?;
  // Saved by the VM that got both locks: past the disk's, so a `lodka delete` holding it has
  // dropped its sizes before these go in, and the file says what this VM runs with.
  if let Some(x) = conf {
    dirs::save_conf(&x)?;
  }

  let key = key()?;
  let console = Arc::new(Mutex::new(File::create(dirs::console_file())?));

  let mut cmdline =
    "console=hvc0 root=/dev/vda ro rootfstype=erofs init=/sbin/lodka-guest panic=-1".to_string();
  // Freed memory reported in blocks from 16 KiB, the Mac's page, up: the 2 MiB default leaves
  // page cache freed page by page in the guest.
  cmdline += " page_reporting.page_reporting_order=2";
  match env::var_os("LODKA_DEBUG") {
    Some(_) => cmdline += " earlycon=pl011,0x09000000 loglevel=7",
    None => cmdline += " quiet",
  }

  if blank {
    cmdline += " lodka.blank";
  }

  if boxed {
    cmdline += &format!(" {BOX_ARG}");
  }

  let home = share::home()?;
  let shares = share::devices(&s.shares, &home)?;
  fs::write(dirs::shares_file(), share::describe(&s.shares, &home).join("\n") + "\n")?;
  let folders: String = folders(&shares).map(|x| format!("{}\0", x.path.display())).collect();
  fs::write(dirs::folders_file(), folders)?;
  if !shares.is_empty() {
    cmdline += &format!(" {}", share::cmdline(&shares));
  }

  let queues = s.cpus as usize;
  let (rosetta, state) = rosetta(s.rosetta, queues);
  fs::write(dirs::rosetta_file(), format!("{state}\n"))?;
  if rosetta.is_some() {
    cmdline += &format!(" {ROSETTA_ARG}");
  }

  if let Some(x) = zone().map(|x| lodka_proto::zone_arg(&x)).filter(|x| !x.is_empty()) {
    cmdline += &format!(" {x}");
  }

  // Last: the one word the shares may leave no room for.
  let sock = dirs::docker_sock();
  let sock = match sock.to_str().map(lodka_proto::sock_arg) {
    _ if boxed => None,
    _ if holds_a_share(&shares, &sock) => {
      eprintln!("lodka: {}: not in the VM, its folder is shared", sock.display());
      None
    }
    Some(x) if cmdline.len() + 1 + x.len() <= CMDLINE_MAX => {
      cmdline += &format!(" {x}");
      Some(sock)
    }
    _ => {
      eprintln!("lodka: {}: not in the VM, its path is too long", sock.display());
      None
    }
  };

  let memory = s.memory as u64 * GIB;
  let cfg = Config {
    cpus: s.cpus as usize,
    memory,
    kernel: guest.join("Image"),
    cmdline,
    console: console.clone(),
  };
  let mut m = Machine::new(cfg)?;
  let net = if boxed { None } else { Some(Net::start()?) };
  let sizes = format!("lodka: {} cpus, {} GiB memory", s.cpus, s.memory);
  match &net {
    Some(x) => {
      let mac = x.mac.map(|x| format!("{x:02x}")).join(":");
      eprintln!("{sizes}, mac {mac}, mtu {}", x.mtu);
    }
    None => eprintln!("{sizes}, a box: {}", dirs::boxed().unwrap_or_default()),
  }

  let ctl = Arc::new(Control {
    cur: Mutex::default(),
    opened: AtomicU64::new(0),
    ports: Mutex::new(None),
    key,
    t0,
  });
  let mut listeners: HashMap<u32, Listener> = HashMap::new();
  let c = ctl.clone();
  listeners.insert(
    CONTROL_PORT,
    Box::new(move || {
      let (a, b) = vsock::pair()?;
      c.attach(a)?;
      Ok(b)
    }),
  );

  // A box's way out: lodka.conf read for each connection, so a line added counts at once.
  if boxed {
    listeners.insert(
      EGRESS_PORT,
      served("egress", |s| match Settings::load() {
        Ok(x) => Egress::new(&x.allow).serve(s),
        Err(e) => http::refuse(&mut &s, 500, "Internal Server Error", &e.to_string()),
      }),
    );
    listeners.insert(
      GATEWAY_PORT,
      served("gateway", |s| match Settings::load() {
        Ok(x) => gateway::serve(&gateway::apis(&x.keys), &dirs::keys_dir(), s),
        Err(e) => http::refuse(&mut &s, 500, "Internal Server Error", &e.to_string()),
      }),
    );
  }

  let vsock = Vsock::new(listeners)?;
  let conn = vsock.connector();
  // In this order the guest names them: hvc0, then /dev/vda (root) and /dev/vdb (data).
  m.add(Box::new(Console::new(console)?));
  m.add(Box::new(Rng::new()?));
  m.add(Box::new(Blk::new(File::open(guest.join("rootfs.img"))?, true, "lodka-root", 1)?));
  m.add(Box::new(Blk::new(disk, false, "lodka-data", queues)?));
  if let Some(x) = net {
    m.add(Box::new(x));
  }

  m.add(Box::new(vsock));
  // The Mac folders shared, each at its own path, so `docker run -v "$PWD:/app"` works from them.
  for (i, x) in shares.iter().enumerate() {
    let tag = lodka_proto::share_tag(i);
    m.add(Box::new(Fs::new(&tag, &x.root.path, rules(x, &home, sock.as_deref()), queues)?));
  }

  if let Some(x) = rosetta {
    m.add(Box::new(x));
  }

  // What the guest frees goes back to the Mac.
  m.add(Box::new(Balloon::new()?));

  // A box's ports stay in it: dockerd is told they bind, and nothing listens on the Mac.
  if !boxed {
    *ctl.ports.lock().unwrap() = Some(Ports::new(dial(conn.clone())));
  }

  docker(conn)?;
  let c = ctl.clone();
  thread::Builder::new().name("time".into()).spawn(move || {
    loop {
      thread::sleep(TIME_EVERY);
      c.send(&Ctl::now());
    }
  })?;
  watch_signals(signals, ctl, m.stopper())?;

  // The disk is closed when run returns: its flock is gone before the VM's lock, dropped last.
  let stop = m.run()?;
  dirs::clear_state();

  match stop {
    Stop::Poweroff => eprintln!("lodka: powered off"),
    Stop::Reboot => {
      eprintln!("lodka: rebooting");
      return Err(reboot(&lock));
    }
    Stop::Error(e) => return Err(bad(e)),
  }

  Ok(())
}

/// A shared folder's rules, and Docker's socket when it is in the folder, for the guest to put a
/// link to its own there (containers mount the path DOCKER_HOST names): only its name shows,
/// read-only, and the folders on the way, hidden ones too, are walked through, with each link
/// the guest follows on the way.
fn rules(dev: &share::Device, home: &Path, sock: Option<&Path>) -> Rules {
  let mut r = dev.rules(home);
  let walk = sock.map(|x| lodka_proto::walk(x, |x| fs::read_link(x).ok()));
  for (x, shown) in walk.unwrap_or_default() {
    match x.strip_prefix(&dev.root.path) {
      Ok(rel) if shown => r.add(rel, true),
      Ok(rel) => r.way(rel),
      Err(_) => {}
    }
  }

  r
}

/// Whether the folder Docker's socket is in, as its links lead, is a shared folder or holds one,
/// which a tmpfs over it in the guest would hide; the guest can't tell, as a folder shared inside
/// another is a rule of its device.
fn holds_a_share(shares: &[share::Device], sock: &Path) -> bool {
  let end = lodka_proto::walk(sock, |x| fs::read_link(x).ok()).pop();
  let Some(dir) = end.as_ref().and_then(|x| x.0.parent()) else { return false };
  folders(shares).any(|x| x.path.starts_with(dir))
}

/// Each shared folder: the devices' and those inside them.
fn folders(shares: &[share::Device]) -> impl Iterator<Item = &share::Folder> {
  shares.iter().flat_map(|x| std::iter::once(&x.root).chain(&x.inner))
}

/// The Mac's time zone, its IANA name, from where /etc/localtime links to among the zone files:
/// `/var/db/timezone/zoneinfo/Europe/Berlin`.
fn zone() -> Option<String> {
  zone_of(&fs::read_link("/etc/localtime").ok()?).map(String::from)
}

fn zone_of(link: &Path) -> Option<&str> {
  link.to_str()?.rsplit_once("/zoneinfo/").map(|x| x.1)
}

/// Rosetta's folder for the guest, which runs x86-64 images through it, and how `lodka status`
/// puts that.
fn rosetta(on: bool, queues: usize) -> (Option<Fs>, String) {
  if !on {
    return (None, "off".into());
  }

  if !rosetta::installed() {
    return (None, NO_ROSETTA.into());
  }

  match rosetta::share(ROSETTA_TAG, queues) {
    Ok(x) => (Some(x), "on".into()),
    Err(e) => {
      eprintln!("lodka: rosetta: {e}");
      (None, format!("not used: {e}"))
    }
  }
}

/// Runs the next VM in this process with the lock kept open across exec, so it holds on: no
/// `stop` or `delete` gets in between. Returns only when exec fails.
fn reboot(lock: &File) -> io::Error {
  let fd = lock.as_raw_fd();
  // SAFETY: clears close-on-exec on a descriptor of ours.
  if unsafe { libc::fcntl(fd, libc::F_SETFD, 0) } != 0 {
    return io::Error::last_os_error();
  }

  let exe = match env::current_exe() {
    Ok(x) => x,
    Err(e) => return e,
  };

  let mut c = Command::new(exe);
  c.arg("_vm").env_remove(dirs::SETTINGS_VAR).env(LOCK_FD_VAR, fd.to_string()).exec()
}

// MARK: Files

/// Takes the VM's lock, held as long as the process runs, and writes the pid into its file for
/// people; lodka asks the lock.
fn lock() -> io::Result<File> {
  let mut f = match env::var(LOCK_FD_VAR).ok().and_then(|x| x.parse().ok()) {
    // SAFETY: the descriptor the VM before this one in the process left open, with its lock.
    Some(fd) => unsafe { File::from_raw_fd(fd) },
    None => dirs::lock()?.ok_or_else(|| bad("the VM runs already"))?,
  };

  f.set_len(0)?;
  writeln!(f, "{}", std::process::id())?;
  Ok(f)
}

/// The data disk, sparse: it takes on the Mac only what the guest writes, and grows with the
/// setting, never shrinks. A flock keeps it this VM's alone, whatever folders another VM has.
/// Also returns whether it is blank: none of it on the Mac yet.
fn disk(s: &Settings) -> io::Result<(File, bool)> {
  let path = dirs::disk_file();
  let f = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&path)?;
  if !dirs::lock_disk(&f)? {
    return Err(bad(format!("{}: another VM uses it", path.display())));
  }

  // `lodka delete` may have removed the file between the open and the lock.
  let meta = f.metadata()?;
  if fs::metadata(&path).map(|x| x.ino()).ok() != Some(meta.ino()) {
    return Err(bad(format!("{}: deleted as the VM started", path.display())));
  }

  let (have, want, blank) = (meta.len(), s.disk as u64 * GIB, meta.blocks() == 0);
  if have < want {
    f.set_len(want)?;
  } else if have > want {
    eprintln!(
      "lodka: the disk is {} GiB, more than the {} GiB set: disks don't shrink",
      have / GIB,
      s.disk
    );
  }

  Ok((f, blank))
}

/// lodka's SSH key into the guest, made on first use; returns the public half.
fn key() -> io::Result<String> {
  let path = dirs::key_file();
  let public = path.with_extension("pub");
  if !public.exists() {
    let _ = fs::remove_file(&path);
    let st = Command::new("ssh-keygen")
      .args(["-q", "-t", "ed25519", "-N", "", "-C", "lodka", "-f"])
      .arg(&path)
      .stdin(Stdio::null())
      .status()?;
    if !st.success() {
      return Err(bad(format!("ssh-keygen: {st}")));
    }
  }

  Ok(fs::read_to_string(public)?.trim().to_string())
}

// MARK: Docker

/// Docker's socket on the Mac: each connection goes to dockerd's socket in the guest.
fn docker(conn: Connector) -> io::Result<()> {
  let path = dirs::docker_sock();
  let _ = fs::remove_file(&path);
  let l = UnixListener::bind(&path)?;
  thread::Builder::new().name("docker".into()).spawn(move || {
    for x in l.incoming() {
      match x {
        Ok(x) => conn.connect(DOCKER_PORT, x),
        Err(e) => {
          eprintln!("lodka: docker socket: {e}");
          thread::sleep(ACCEPT_AGAIN);
        }
      }
    }
  })?;

  Ok(())
}

/// A listener whose connections are served each on a thread of its own, BOX_CONNS at most: the
/// vsock device's thread calls it, which must not wait. One past them is closed at once.
fn served(name: &'static str, serve: fn(UnixStream) -> io::Result<()>) -> Listener {
  let open = Arc::new(AtomicU64::new(0));
  Box::new(move || {
    let (a, b) = vsock::pair()?;
    if open.fetch_add(1, Ordering::Relaxed) >= BOX_CONNS {
      open.fetch_sub(1, Ordering::Relaxed);
      egress::log(name, &format!("{BOX_CONNS} connections open, one more closed"));
      return Ok(b);
    }

    let done = open.clone();
    let run = move || {
      if let Err(e) = serve(a) {
        egress::log(name, &e.to_string());
      }

      done.fetch_sub(1, Ordering::Relaxed);
    };

    if let Err(e) = thread::Builder::new().name(name.into()).spawn(run) {
      open.fetch_sub(1, Ordering::Relaxed);
      return Err(e);
    }

    Ok(b)
  })
}

/// Each connection to a forwarded port: a vsock stream to the guest that starts with the Mac's
/// address it came to, once the guest took it.
fn dial(conn: Connector) -> Dial {
  Arc::new(move |addr| {
    let (a, mut b) = vsock::pair()?;
    writeln!(b, "{addr}")?;
    conn.dial(FORWARD_PORT, a)?;
    Ok(b)
  })
}

// MARK: Control

struct Control {
  cur: Mutex<Current>,
  /// How many connections the guest opened: each one's number, in the order it opened them.
  opened: AtomicU64,
  /// The guest's ports on the Mac, kept across connections; set before the guest boots, once
  /// the vsock device that dials them is made.
  ports: Mutex<Option<Ports>>,
  key: String,
  t0: Instant,
}

/// The current control connection: its number, and the guest's end until a send to it fails.
#[derive(Default)]
struct Current {
  id: u64,
  out: Option<UnixStream>,
}

impl Control {
  /// Sends a line to the guest; false when no guest is connected. A guest that doesn't take it
  /// within SEND_WAIT loses the connection, half a line and all, and dials again.
  fn send(&self, msg: &Ctl) -> bool {
    let mut cur = self.cur.lock().unwrap();
    let Some(x) = cur.out.as_mut() else { return false };
    if writeln!(x, "{msg}").is_ok() {
      return true;
    }

    let _ = x.shutdown(Shutdown::Both);
    cur.out = None;
    false
  }

  /// Serves a connection the guest opens on a thread of its own, as the current one. The one
  /// before is shut, which ends its thread: one is open at a time, however many the guest
  /// opens. The vsock device's thread calls this, so it never waits for the lock.
  fn attach(self: &Arc<Self>, stream: UnixStream) -> io::Result<()> {
    let id = self.opened.fetch_add(1, Ordering::Relaxed) + 1;
    let c = self.clone();
    thread::Builder::new().name("control".into()).spawn(move || {
      if let Err(e) = c.serve(id, stream) {
        eprintln!("lodka: control: {e}");
      }
    })?;
    Ok(())
  }

  fn serve(&self, id: u64, stream: UnixStream) -> io::Result<()> {
    let out = stream.try_clone()?;
    out.set_write_timeout(Some(SEND_WAIT))?;
    let mut cur = self.cur.lock().unwrap();
    if id < cur.id {
      return Ok(()); // a later one got here first; this one closes as it drops
    }

    if let Some(old) = cur.out.replace(out) {
      let _ = old.shutdown(Shutdown::Both);
    }

    cur.id = id;
    drop(cur);

    self.send(&Ctl::now());
    self.send(&Ctl::Key(self.key.clone()));

    let secs = || self.t0.elapsed().as_secs_f32();
    for line in BufReader::new(stream).lines() {
      let line = line?;
      match Ctl::parse(&line) {
        Some(Ctl::Hello { version }) => eprintln!("lodka: guest {version} up in {:.2}s", secs()),
        Some(Ctl::Addr(ip)) => {
          eprintln!("lodka: guest address {ip}");
          fs::write(dirs::ip_file(), &ip)?;
        }
        Some(Ctl::Docker) => eprintln!("lodka: docker up in {:.2}s", secs()),
        Some(Ctl::Ports(x)) => {
          if let Some(p) = self.ports.lock().unwrap().as_mut() {
            p.update(&x);
          }
        }
        Some(Ctl::Bind(port)) => self.bind(port),
        _ => eprintln!("lodka: control: unexpected {line:?}"),
      }
    }

    Ok(())
  }

  /// Listens on a port Docker publishes and tells the guest whether it does: dockerd waits for
  /// the answer before it starts the container.
  fn bind(&self, port: u16) {
    let error = self.ports.lock().unwrap().as_mut().and_then(|p| p.bind(port).err());
    self.send(&Ctl::Bound { port, error });
  }
}

// MARK: Signals

/// Blocks the signals that stop the VM in every thread made after it, so `watch_signals` gets
/// them all.
fn block_signals() -> libc::sigset_t {
  // SAFETY: plain signal set calls on a local set.
  unsafe {
    let mut set: libc::sigset_t = std::mem::zeroed();
    libc::sigemptyset(&mut set);
    for x in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
      libc::sigaddset(&mut set, x);
    }

    libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
    set
  }
}

/// The first signal asks the guest to power off and stops the VM if it hasn't in a while.
fn watch_signals(set: libc::sigset_t, ctl: Arc<Control>, stopper: Stopper) -> io::Result<()> {
  let run = move || {
    let mut asked = false;
    loop {
      let mut sig = 0;
      // SAFETY: waits for one of the signals in `set`, blocked in every thread.
      unsafe { libc::sigwait(&set, &mut sig) };

      match step(asked, || ctl.send(&Ctl::Poweroff)) {
        Step::Wait => eprintln!("lodka: stopping already"),
        Step::Stop => stopper.stop(Stop::Poweroff),
        Step::Asked => {
          asked = true;
          let stopper = stopper.clone();
          thread::spawn(move || {
            thread::sleep(POWEROFF_WAIT);
            eprintln!("lodka: the guest did not power off, stopping it");
            stopper.stop(Stop::Poweroff);
          });
        }
      }
    }
  };

  thread::Builder::new().name("signals".into()).spawn(run)?;
  Ok(())
}

#[derive(Debug, PartialEq)]
enum Step {
  Asked,
  Stop,
  Wait,
}

/// What a signal does: asks the guest to power off, or stops the VM when it can't be asked. One
/// after the guest was asked waits for it, so a second `lodka stop`, or `lodka delete`, doesn't
/// kill the containers in their stop timeouts: only `lodka stop --force`'s SIGKILL cuts it short.
fn step(asked: bool, ask: impl FnOnce() -> bool) -> Step {
  if asked {
    return Step::Wait;
  }

  if ask() { Step::Asked } else { Step::Stop }
}

#[cfg(test)]
mod tests {
  use std::net::{TcpListener, TcpStream};

  use lodka_vmm::fs::Class;

  use super::*;
  use crate::share::{Device, Folder};

  #[test]
  fn the_socket_keeps_off_a_shared_folder() {
    let home = Path::new("/Users/me");
    let sock = Path::new("/Users/me/.local/state/lodka/docker.sock");
    let dev = |root: &str, inner: &[&str]| Device {
      root: Folder { path: home.join(root), ro: false },
      inner: inner.iter().map(|x| Folder { path: home.join(x), ro: false }).collect(),
    };
    for x in [".local/state/lodka", ".local/state/lodka/x"] {
      assert!(holds_a_share(&[dev("", &[x])], sock), "{x}");
      assert!(holds_a_share(&[dev("", &[]), dev(x, &[])], sock), "{x}");
    }

    for x in [".local/state", ".local/state/lodka2", "Code"] {
      assert!(!holds_a_share(&[dev("", &[x])], sock), "{x}");
    }

    assert!(!holds_a_share(&[dev("", &[])], sock));
  }

  #[test]
  fn a_second_signal_waits_for_the_first() {
    assert_eq!(step(false, || true), Step::Asked);
    assert_eq!(step(false, || false), Step::Stop);
    assert_eq!(step(true, || panic!("asked again")), Step::Wait);
  }

  #[test]
  fn the_socket_shows_in_a_shared_home() {
    let home = Path::new("/Users/me");
    let dev = Device { root: Folder { path: home.into(), ro: false }, inner: vec![] };
    let r = rules(&dev, home, Some(Path::new("/Users/me/.local/state/lodka/docker.sock")));
    let class = |x: &str| r.path(x.as_bytes()).class;
    for x in [".local", ".local/state", ".local/state/lodka"] {
      assert_eq!(class(x), Class::Traverse, "{x}");
    }

    assert_eq!(class(".local/state/lodka/docker.sock"), Class::Ro);
    for x in [".local/state/lodka/lodka.log", ".local/share", ".ssh", "Library"] {
      assert_eq!(class(x), Class::Hidden, "{x}");
    }

    assert_eq!(class("Code"), Class::Rw);

    // Elsewhere: the share as it was.
    for x in ["/private/tmp/x/lodka/docker.sock", "/Users/me2/.local/lodka/docker.sock"] {
      assert_eq!(rules(&dev, home, Some(Path::new(x))).path(b".local").class, Class::Hidden, "{x}");
    }
  }

  /// Links on the way, `~/.local` to `~/.middle` to `~/.final/x/..`: each one shows.
  #[test]
  fn the_socket_shows_through_links() {
    let tmp = env::temp_dir().join(format!("lodka-vm-{}", std::process::id()));
    fs::create_dir_all(tmp.join(".final/x")).unwrap();
    fs::create_dir_all(tmp.join(".final/state/lodka")).unwrap();
    std::os::unix::fs::symlink(".final/x/..", tmp.join(".middle")).unwrap();
    std::os::unix::fs::symlink(tmp.join(".middle"), tmp.join(".local")).unwrap();
    let home = tmp.canonicalize().unwrap();
    let dev = Device { root: Folder { path: home.clone(), ro: false }, inner: vec![] };
    let r = rules(&dev, &home, Some(&tmp.join(".local/state/lodka/docker.sock")));
    let class = |x: &str| r.path(x.as_bytes()).class;
    for x in [".local", ".middle", ".final/state/lodka/docker.sock"] {
      assert_eq!(class(x), Class::Ro, "{x}");
    }

    for x in [".final", ".final/x", ".final/state/lodka"] {
      assert_eq!(class(x), Class::Traverse, "{x}");
    }

    for x in [".final/other", ".final/x/y", ".other"] {
      assert_eq!(class(x), Class::Hidden, "{x}");
    }

    fs::remove_dir_all(&tmp).unwrap();
  }

  #[test]
  fn the_zone_from_its_file() {
    for (link, want) in [
      ("/var/db/timezone/zoneinfo/Europe/Berlin", Some("Europe/Berlin")),
      (
        "/usr/share/zoneinfo/America/Argentina/Buenos_Aires",
        Some("America/Argentina/Buenos_Aires"),
      ),
      ("/var/db/timezone/zoneinfo/UTC", Some("UTC")),
      ("/etc/zone", None),
    ] {
      assert_eq!(zone_of(Path::new(link)), want, "{link}");
    }
  }

  #[test]
  fn answers_a_bind_once_the_port_listens() {
    let _lock = crate::tests::binding();
    let dial: Dial = Arc::new(|_| Ok(UnixStream::pair()?.0));
    let ctl = Arc::new(Control {
      cur: Mutex::default(),
      opened: AtomicU64::new(0),
      ports: Mutex::new(Some(Ports::new(dial))),
      key: "ssh-ed25519 AAAA lodka".into(),
      t0: Instant::now(),
    });
    let (mac, guest) = UnixStream::pair().unwrap();
    ctl.attach(mac).unwrap();
    guest.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut lines = BufReader::new(guest.try_clone().unwrap()).lines();
    let mut ask = |port| {
      writeln!(&guest, "{}", Ctl::Bind(port)).unwrap();
      let mut got = lines.by_ref().map(|x| Ctl::parse(&x.unwrap()));
      got.find(|x| matches!(x, Some(Ctl::Bound { .. }))).flatten()
    };

    // The Mac's port takes connections by the time the answer comes.
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    assert_eq!(ask(port), Some(Ctl::Bound { port, error: None }));
    assert!(TcpStream::connect(("127.0.0.1", port)).is_ok());

    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let Some(Ctl::Bound { error: Some(e), .. }) = ask(port) else { panic!("no refusal") };
    assert!(e.contains("127.0.0.1"), "{e}");
  }
}
