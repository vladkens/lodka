// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! The process that runs the VM (`lodka _vm`, started by `lodka start`): makes the disk, the SSH
//! key and the network on first use, boots the guest, serves Docker's socket and the control
//! channel, forwards the guest's ports to the Mac's localhost and containers' connections to the
//! Mac's address the other way, joins the guest's connections to the Mac's SSH agent, and powers
//! the guest off cleanly on SIGTERM. Tells the guest at boot the Mac's time zone and where its
//! Docker socket is, and gives it dockerd's settings and certificates.
//! Puts the VM to sleep once the guest idles a while: the guest powers off, and this process
//! runs again as a sleeper that holds the VM's lock, disk and Docker socket, and runs the VM
//! again at the socket's next connection.

use std::collections::HashMap;
use std::ffi::CStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::net::{Ipv4Addr, Shutdown};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use std::{env, thread};

use lodka_proto::{
  AGENT_PORT, CONTROL_PORT, Ctl, DOCKER_PORT, FILES_PORT, FORWARD_PORT, HOST_PORT, POWEROFF_WAIT,
  Port, Proto, ROSETTA_ARG, ROSETTA_TAG, Route,
};
use lodka_vmm::balloon::Balloon;
use lodka_vmm::blk::Blk;
use lodka_vmm::console::{Console, Rng};
use lodka_vmm::fs::{Fs, Rules};
use lodka_vmm::machine::{Config, Machine, Stop, Stopper};
use lodka_vmm::net::{self, Net};
use lodka_vmm::rosetta;
use lodka_vmm::vsock::{self, Connector, Listener, Vsock};

use crate::dirs::{self, GIB, NO_ROSETTA, Settings, mkdir};
use crate::ports::{self, ACCEPT_AGAIN, Dial, Ports};
use crate::{bad, dockerd, share, vpn};

/// How often the guest's clock is set from the Mac's; it stands still while the Mac sleeps.
const TIME_EVERY: Duration = Duration::from_secs(30);
/// How long a control line may wait for the guest to take it.
const SEND_WAIT: Duration = Duration::from_secs(1);
/// How long Docker's socket holds connections for dockerd to answer in a new guest: past it,
/// they get dockerd's errors rather than wait for good.
const DOCKER_WAIT: Duration = Duration::from_secs(60);
/// The descriptors a `lodka _vm` leaves open for the next one in its process (`Kept`).
const KEPT_VAR: &str = "LODKA_KEPT";
/// Set for the next `lodka _vm` to sleep.
const ASLEEP_VAR: &str = "LODKA_ASLEEP";
/// The longest kernel command line: arm64's COMMAND_LINE_SIZE, less its NUL. The kernel cuts
/// a longer one short.
const CMDLINE_MAX: usize = 2047;

pub fn serve() -> io::Result<()> {
  let t0 = Instant::now();
  // Each connection to a forwarded port takes five files here, whatever the shares.
  lodka_vmm::raise_nofile();
  let signals = block_signals();
  let mut kept = Kept::take()?;
  if env::var_os(ASLEEP_VAR).is_some() {
    return asleep(kept);
  }

  // A VM that didn't stop cleanly left its address behind; this one gets a new network.
  let first = kept.docker.is_none();
  dirs::clear_state(!first);
  mkdir(&dirs::data_dir())?;

  // lodka.conf as `lodka start` made it; a reboot's VM loads it. A wake gets what the VM had.
  let given = env::var(dirs::SETTINGS_VAR).ok();
  let conf = match &given {
    Some(x) => x.clone(),
    None => dirs::conf()?,
  };

  let s = Settings::parse(&conf)?;
  // The guest's files as `lodka start` read them; a reboot's VM reads them again, or keeps those
  // it ran with: a file half edited, say, doesn't end the VM.
  let files: Arc<str> = match env::var(dirs::FILES_VAR) {
    Ok(x) => x.into(),
    Err(_) => match (dockerd::load(), env::var(dirs::OLD_FILES_VAR)) {
      (Ok((files, notes)), _) => {
        notes.iter().for_each(|x| eprintln!("lodka: {x}"));
        files.into()
      }
      (Err(e), Ok(old)) => {
        eprintln!("lodka: {e}; the VM keeps the files it ran with");
        old.into()
      }
      (Err(e), Err(_)) => return Err(e),
    },
  };

  let guest = dirs::guest_dir()?;
  let (disk, blank) = disk(&s, kept.disk.take())?;
  kept.disk = Some(disk.try_clone()?);
  // Saved by the VM that got both locks: past the disk's, so a `lodka delete` holding it has
  // dropped its sizes before these go in, and the file says what this VM runs with. Once, at
  // the start: the file may have changed by hand since.
  if let Some(x) = given.filter(|_| first) {
    dirs::save_conf(&x)?;
  }

  // Connections wait in its queue until the guest's dockerd answers.
  let sock = dirs::docker_sock();
  let docker = match kept.docker.take() {
    Some(x) => x,
    None => {
      let _ = fs::remove_file(&sock);
      UnixListener::bind(&sock)?
    }
  };

  kept.docker = Some(docker.try_clone()?);

  let key = key()?;
  let console = Arc::new(Mutex::new(File::create(dirs::console_file())?));

  let mut cmdline =
    "console=hvc0 root=/dev/vda ro rootfstype=erofs init=/sbin/lodka-guest panic=-1".to_string();
  // Freed memory reported in blocks from 16 KiB, the Mac's page, up: the 2 MiB default leaves
  // page cache freed page by page in the guest.
  cmdline += " page_reporting.page_reporting_order=2";
  // RCU's grace periods expedited: each iptables change waits for one, which takes some 5 ms at
  // 1000 Hz and under 1 ms expedited. On M2, dockerd's start 0.55 s → 0.26 s, a container's
  // `docker run` in the guest 155 ms → 140 ms.
  cmdline += " rcupdate.rcu_expedited=1";
  // What the kernel takes at boot and writes, so the Mac's for good, cut where nothing uses it:
  // - the DMA bounce buffer: 64 MiB once RAM passes 4 GiB, and virtio, without
  //   VIRTIO_F_ACCESS_PLATFORM, never bounces; 1 MiB keeps kmalloc's small caches, which the kernel
  //   drops without one;
  // - the linear map in 4 KiB pages, 2 MiB per GiB of RAM, which `rodata=full` (the default) needs
  //   to make the aliases of read-only vmalloc memory read-only too: 2 MiB blocks;
  // - the dentry and inode hash tables, sized by RAM (12 MiB for 8 GiB): 3 MiB.
  cmdline += " swiotlb=512 rodata=noalias dhash_entries=262144 ihash_entries=131072";
  match env::var_os("LODKA_DEBUG") {
    Some(_) => cmdline += " earlycon=pl011,0x09000000 loglevel=7",
    None => cmdline += " quiet",
  }

  if blank {
    cmdline += " lodka.blank";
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
  let sock = match sock.to_str().map(lodka_proto::sock_arg) {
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
  let net = Net::start(m.stopper())?;
  let (mac, net_mtu) = (net.mac.map(|x| format!("{x:02x}")).join(":"), net.mtu);
  eprintln!("lodka: {} cpus, {} GiB memory, mac {mac}, mtu {net_mtu}", s.cpus, s.memory);

  let ctl = Arc::new(Control {
    cur: Mutex::default(),
    opened: AtomicU64::new(0),
    ports: Mutex::new(None),
    mtu: AtomicU16::new(net_mtu),
    vpn: Mutex::default(),
    guest: Mutex::default(),
    key,
    t0,
    gate: Gate::new(s.sleep),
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
  listeners.insert(HOST_PORT, reach(ctl.clone()));

  listeners.insert(AGENT_PORT, Box::new(agent));
  listeners.insert(FILES_PORT, give_once(files.clone()));
  let vsock = Vsock::new(listeners)?;
  let conn = vsock.connector();

  // In this order the guest names them: hvc0, then /dev/vda (root) and /dev/vdb (data).
  m.add(Box::new(Console::new(console)?));
  m.add(Box::new(Rng::new()?));
  m.add(Box::new(Blk::new(File::open(guest.join("rootfs.img"))?, true, "lodka-root", 1)?));
  m.add(Box::new(Blk::new(disk, false, "lodka-data", queues)?));
  m.add(Box::new(net));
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

  *ctl.ports.lock().unwrap() = Some(Ports::new(dial(conn.clone())));
  serve_docker(docker, conn, ctl.clone())?;
  let c = ctl.clone();
  thread::Builder::new().name("time".into()).spawn(move || {
    loop {
      thread::sleep(TIME_EVERY);
      c.send(&Ctl::now());
    }
  })?;
  let (c, stopper) = (ctl.clone(), m.stopper());
  thread::Builder::new().name("sleep".into()).spawn(move || watch(&c, &stopper))?;
  let (c, most) = (ctl.clone(), net_mtu);
  thread::Builder::new().name("routes".into()).spawn(move || c.follow_routes(most))?;
  watch_signals(signals, ctl.clone(), m.stopper())?;

  // The machine's disk is closed when run returns; its flock stays with the copy kept, which
  // goes before the VM's lock, dropped last, or into the next VM of the process.
  let stop = m.run()?;
  match stop {
    Stop::Poweroff if ctl.gate.sleeps() => {
      eprintln!("lodka: asleep");
      return Err(kept.exec(Next::Sleep(&conf, &files)));
    }
    Stop::Poweroff => eprintln!("lodka: powered off"),
    Stop::Reboot => {
      eprintln!("lodka: rebooting");
      return Err(kept.exec(Next::Reboot(&files)));
    }
    Stop::Error(e) => {
      dirs::clear_state(false);
      return Err(bad(e));
    }
  }

  dirs::clear_state(false);
  Ok(())
}

/// The VM asleep: no guest, and the VM's lock, data disk and Docker socket held. The socket's
/// first connection wakes it, the VM run again in this process with the settings it started
/// with; a signal ends it, as `lodka stop` asks.
fn asleep(kept: Kept) -> io::Result<()> {
  let _ = fs::remove_file(dirs::ip_file());
  fs::write(dirs::state_file(), format!("{}\n", dirs::ASLEEP))?;
  let docker = kept.docker.as_ref().ok_or_else(|| bad("asleep with no Docker socket"))?;
  if !woken(docker.as_raw_fd())? {
    dirs::clear_state(false);
    return Ok(());
  }

  eprintln!("lodka: waking up");
  Err(kept.exec(Next::Wake))
}

/// Waits for a connection on the listener `fd`, true, or one of the signals that stop the VM,
/// false. They are blocked: kqueue sees them sent all the same, and one sent as the sleeper wakes
/// stays pending for the VM after it, which stops then.
fn woken(fd: RawFd) -> io::Result<bool> {
  let ev = |ident: usize, filter: i16| libc::kevent {
    ident,
    filter,
    flags: libc::EV_ADD,
    fflags: 0,
    data: 0,
    udata: std::ptr::null_mut(),
  };

  let mut changes = vec![ev(fd as usize, libc::EVFILT_READ)];
  changes.extend(STOP_SIGNALS.map(|x| ev(x as usize, libc::EVFILT_SIGNAL)));
  // SAFETY: a kqueue of our own, closed as `kq` drops; kevent reads `changes` and writes at most
  // one event into `got`.
  unsafe {
    let kq = libc::kqueue();
    if kq < 0 {
      return Err(io::Error::last_os_error());
    }

    let kq = std::os::fd::OwnedFd::from_raw_fd(kq);
    let n = changes.len() as i32;
    let none = std::ptr::null();
    if libc::kevent(kq.as_raw_fd(), changes.as_ptr(), n, std::ptr::null_mut(), 0, none) < 0 {
      return Err(io::Error::last_os_error());
    }

    // Sent before kqueue watched for it.
    if stop_pending() {
      return Ok(false);
    }

    let mut got = ev(0, 0);
    loop {
      match libc::kevent(kq.as_raw_fd(), std::ptr::null(), 0, &mut got, 1, none) {
        1 => return Ok(got.filter == libc::EVFILT_READ && !stop_pending()),
        n if n < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted => {
          return Err(io::Error::last_os_error());
        }
        _ => {}
      }
    }
  }
}

/// The guest's files to the first connection, PID 1's as it boots; refused to any after, as
/// no process the guest runs later may read registries' keys past their 0600. Sent from a thread
/// of its own: the vsock device's waits for no one.
fn give_once(files: Arc<str>) -> Listener {
  let mut files = Some(files);
  Box::new(move || {
    let f = files.take().ok_or_else(|| io::Error::from(io::ErrorKind::ConnectionRefused))?;
    let (mut a, b) = vsock::pair()?;
    thread::Builder::new().name("files".into()).spawn(move || a.write_all(f.as_bytes()))?;
    Ok(b)
  })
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

// MARK: Files

/// What `lodka _vm` keeps open across exec into the next one in its process: the VM's lock, held
/// all along, so no `stop` or `delete` gets in between; the data disk, whose flock keeps a VM of
/// other folders off it; and Docker's socket, with the connections waiting on it.
struct Kept {
  disk: Option<File>,
  docker: Option<UnixListener>,
  /// Last, as the fields drop in order: `lodka stop` returns once the lock is free, and a
  /// `start` or `delete` after it takes the disk.
  lock: File,
}

/// What the next `lodka _vm` in the process does.
#[derive(Debug, PartialEq)]
enum Next<'a> {
  /// Boots the VM again, with lodka.conf and the guest's files as they are now; these, the files
  /// it ran with, when those can't be read.
  Reboot(&'a str),
  /// Sleeps, then wakes with this lodka.conf's text and these files for the guest: those the VM
  /// ran with.
  Sleep(&'a str, &'a str),
  /// Boots the VM again, with the settings it slept with.
  Wake,
}

impl Kept {
  /// What the process before this one kept, or the VM's lock taken now, at a start. Writes the
  /// pid into the lock's file for people, its time when this process began; lodka asks the lock.
  fn take() -> io::Result<Kept> {
    let fds = env::var(KEPT_VAR).unwrap_or_default();
    let fds: Vec<RawFd> = fds.split(',').filter_map(|x| x.parse().ok()).collect();
    let k = match fds[..] {
      // SAFETY: the descriptors the process before this one left open for this one, each once.
      [lock, disk, docker] => unsafe {
        let (disk, docker) = (File::from_raw_fd(disk), UnixListener::from_raw_fd(docker));
        Kept { lock: File::from_raw_fd(lock), disk: Some(disk), docker: Some(docker) }
      },
      _ => {
        let lock = dirs::lock()?.ok_or_else(|| bad("the VM runs already"))?;
        Kept { lock, disk: None, docker: None }
      }
    };

    // At the file's start: a kept descriptor's offset is past what the process before wrote.
    k.lock.set_len(0)?;
    k.lock.write_all_at(format!("{}\n", std::process::id()).as_bytes(), 0)?;
    Ok(k)
  }

  /// Runs the next `lodka _vm` in this process with what is kept open. Returns only when exec
  /// fails, as when `brew upgrade` took this binary away.
  fn exec(&self, next: Next) -> io::Error {
    let (disk, docker) = match (&self.disk, &self.docker) {
      (Some(disk), Some(docker)) => (disk.as_raw_fd(), docker.as_raw_fd()),
      _ => return bad("the disk and Docker's socket aren't open yet"),
    };

    let fds = [self.lock.as_raw_fd(), disk, docker];
    for x in fds {
      // SAFETY: clears close-on-exec on a descriptor of ours.
      if unsafe { libc::fcntl(x, libc::F_SETFD, 0) } != 0 {
        return io::Error::last_os_error();
      }
    }

    let exe = match env::current_exe() {
      Ok(x) => x,
      Err(e) => return e,
    };

    let mut c = Command::new(&exe);
    let fds: Vec<String> = fds.iter().map(|x| x.to_string()).collect();
    c.arg("_vm").env(KEPT_VAR, fds.join(","));
    match next {
      // One copy of the files at a time: the environment has to stay under 1 MiB (dockerd.rs).
      Next::Reboot(files) => c
        .env_remove(dirs::SETTINGS_VAR)
        .env_remove(dirs::FILES_VAR)
        .env_remove(ASLEEP_VAR)
        .env(dirs::OLD_FILES_VAR, files),
      Next::Sleep(conf, files) => c
        .env(ASLEEP_VAR, "1")
        .env(dirs::SETTINGS_VAR, conf)
        .env(dirs::FILES_VAR, files)
        .env_remove(dirs::OLD_FILES_VAR),
      Next::Wake => c.env_remove(ASLEEP_VAR).env_remove(dirs::OLD_FILES_VAR),
    };

    let e = c.exec();
    io::Error::new(e.kind(), format!("{}: {e}; lodka start runs the VM again", exe.display()))
  }
}

/// The data disk, sparse: it takes on the Mac only what the guest writes, and grows with the
/// setting, never shrinks. A flock keeps it this VM's alone, whatever folders another VM has;
/// `kept` holds it already. Also returns whether it is blank: none of it on the Mac yet.
fn disk(s: &Settings, kept: Option<File>) -> io::Result<(File, bool)> {
  let path = dirs::disk_file();
  let f = match kept {
    Some(x) => x,
    None => OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&path)?,
  };

  if !dirs::lock_disk(&f)? {
    return Err(bad(format!("{}: another VM uses it", path.display())));
  }

  // `lodka delete` may have removed the file between the open and the lock.
  let meta = f.metadata()?;
  if fs::metadata(&path).map(|x| x.ino()).ok() != Some(meta.ino()) {
    return Err(bad(format!("{}: deleted as the VM started", path.display())));
  }

  if let Err(e) = keep_from_backups(&f) {
    eprintln!("lodka: {}: not kept from Time Machine: {e}", path.display());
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

/// Time Machine's sticky exclusion as `tmutil addexclusion` writes it: a binary plist of the
/// string `com.apple.backupd`.
const NO_BACKUP: (&CStr, &[u8]) = (
  c"com.apple.metadata:com_apple_backup_excludeItem",
  b"bplist00\x5f\x10\x11com.apple.backupd\x08\0\0\0\0\0\0\x01\x01\0\0\0\0\0\0\0\x01\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\x1c",
);
/// lodka has kept the disk out of backups once.
const NO_BACKUP_SET: (&CStr, &[u8]) = (c"dev.lodka.no-backup", b"1");

/// Keeps the disk out of Time Machine, as Docker Desktop and OrbStack keep theirs: it changes
/// all the time, and what pulls and builds made comes back with them. Once per disk, and marked:
/// `tmutil removeexclusion` on it keeps it in backups for good.
fn keep_from_backups(f: &File) -> io::Result<()> {
  let fd = f.as_raw_fd();
  // SAFETY: asks an open file for an attribute's size, into no buffer.
  if unsafe { libc::fgetxattr(fd, NO_BACKUP_SET.0.as_ptr(), std::ptr::null_mut(), 0, 0, 0) } >= 0 {
    return Ok(());
  }

  for (name, value) in [NO_BACKUP, NO_BACKUP_SET] {
    // SAFETY: sets an attribute of an open file from a buffer of `value.len()` bytes.
    let rc =
      unsafe { libc::fsetxattr(fd, name.as_ptr(), value.as_ptr().cast(), value.len(), 0, 0) };
    if rc != 0 {
      return Err(io::Error::last_os_error());
    }
  }

  Ok(())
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

/// Docker's socket on the Mac: each connection the gate lets through goes to dockerd's socket in
/// the guest; the others wait in the socket's queue, not taken.
fn serve_docker(l: UnixListener, conn: Connector, ctl: Arc<Control>) -> io::Result<()> {
  l.set_nonblocking(true)?;
  let mut waiting = libc::pollfd { fd: l.as_raw_fd(), events: libc::POLLIN, revents: 0 };
  thread::Builder::new().name("docker".into()).spawn(move || {
    loop {
      // SAFETY: polls one descriptor of ours.
      if unsafe { libc::poll(&mut waiting, 1, -1) } < 0 {
        continue; // EINTR
      }

      match ctl.gate.pass(|| l.accept()) {
        Ok((x, _)) => conn.connect(DOCKER_PORT, x),
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {} // gone before it was taken
        Err(e) => {
          eprintln!("lodka: docker socket: {e}");
          thread::sleep(ACCEPT_AGAIN);
        }
      }
    }
  })?;

  Ok(())
}

/// Each connection to a forwarded port, or a UDP port's datagrams: a vsock stream to the guest
/// that starts with the Mac's address they came to, once the guest took it.
fn dial(conn: Connector) -> Dial {
  Arc::new(move |proto, addr| {
    let (a, mut b) = vsock::pair()?;
    writeln!(b, "{}", lodka_proto::forward_line(proto, addr))?;
    conn.dial(FORWARD_PORT, a)?;
    Ok(b)
  })
}

/// Each connection a container makes to the Mac's address, which the guest opens: on a thread of
/// its own to the Mac's localhost.
fn reach(c: Arc<Control>) -> Listener {
  Box::new(move || {
    let (a, b) = vsock::pair()?;
    let c = c.clone();
    let run = move || {
      if let Err(e) = ports::reach(a, |ip| c.is_vpn(ip)) {
        eprintln!("lodka: host.docker.internal: {e}");
      }
    };
    thread::Builder::new().spawn(run)?;
    Ok(b)
  })
}

// MARK: SSH agent

/// The Mac's SSH agent for a connection the guest opens to its socket in the VM: the one the last
/// `lodka start` saved, connected to anew each time, so an agent that went away and came back at
/// its path answers again. Why it can't goes to the log once, until that changes.
fn agent() -> io::Result<UnixStream> {
  static SAID: Mutex<String> = Mutex::new(String::new());
  let res = match dirs::agent() {
    Some(x) => UnixStream::connect(&x).map_err(|e| bad(format!("{}: {e}", x.display()))),
    None => Err(bad("lodka start had no SSH_AUTH_SOCK")),
  };

  let why = res.as_ref().err().map(|e| e.to_string()).unwrap_or_default();
  let mut said = SAID.lock().unwrap_or_else(PoisonError::into_inner);
  if *said != why {
    if !why.is_empty() {
      eprintln!("lodka: ssh agent: {why}");
    }

    *said = why;
  }

  res
}

// MARK: Sleep

/// Docker's socket and the VM's sleep: the socket lets connections through to the guest once
/// dockerd answers there, and not while the VM goes to sleep or stops. The VM goes to sleep once
/// the guest has idled, and no connection has come, for the time set.
struct Gate {
  st: Mutex<GateState>,
  cond: Condvar,
  /// How long the VM idles before it sleeps; None: never.
  after: Option<Duration>,
}

#[derive(Debug, Default)]
struct GateState {
  /// dockerd answers in the guest, or didn't in DOCKER_WAIT.
  docker: bool,
  /// When the guest was asked to sleep, until it says it's busy or connects again.
  sleeping: Option<Instant>,
  /// The guest said it powers off to sleep, or was stopped for not doing so.
  going: bool,
  /// The guest is off and the process goes to sleep: a signal now is the sleeper's.
  asleep: bool,
  stopping: bool,
  /// Since when the guest has said it idles.
  idle: Option<Instant>,
  /// When a connection last went through.
  last: Option<Instant>,
}

impl GateState {
  fn open(&self) -> bool {
    self.docker && self.sleeping.is_none() && !self.stopping
  }

  /// When the watch acts next: dockerd's wait over, the guest late to power off, sleep due.
  fn next(&self, boot: Instant, after: Option<Duration>) -> Option<Instant> {
    if !self.docker {
      Some(boot + DOCKER_WAIT)
    } else if let Some(x) = self.sleeping.filter(|_| !self.stopping) {
      Some(x + POWEROFF_WAIT)
    } else {
      after.and_then(|x| self.due(x))
    }
  }

  /// When the VM goes to sleep: `after` past both the guest's idle and the last connection.
  fn due(&self, after: Duration) -> Option<Instant> {
    if !self.open() {
      return None;
    }

    let idle = self.idle?;
    self.last.map_or(idle, |x| x.max(idle)).checked_add(after)
  }
}

impl Gate {
  fn new(after: Option<Duration>) -> Gate {
    Gate { st: Mutex::default(), cond: Condvar::new(), after }
  }

  fn lock(&self) -> MutexGuard<'_, GateState> {
    self.st.lock().unwrap()
  }

  /// Waits until the gate is open, then lets a connection through with `take`.
  fn pass<T>(&self, take: impl FnOnce() -> T) -> T {
    let mut st = self.lock();
    while !st.open() {
      st = self.cond.wait(st).unwrap();
    }

    st.last = Some(Instant::now());
    take()
  }

  fn change(&self, f: impl FnOnce(&mut GateState)) {
    f(&mut self.lock());
    self.cond.notify_all();
  }

  /// The guest's `idle` or `busy`. A `busy` that crossed a `sleep` keeps the gate closed: the
  /// guest answers the `sleep` after it, as things are then.
  fn idle(&self, idle: bool) {
    self.change(|st| match idle {
      true => _ = st.idle.get_or_insert_with(Instant::now),
      false => st.idle = None,
    });
  }

  /// The guest's `awake`, its no to a `sleep`: the gate opens, and the idle counts anew.
  fn awake(&self) {
    self.change(|st| (st.idle, st.sleeping) = (None, None));
  }

  /// Whether the powered off guest went to sleep, not to stop: the process sleeps then.
  fn sleeps(&self) -> bool {
    let mut st = self.lock();
    st.asleep = st.going && !st.stopping;
    st.asleep
  }

  /// A signal to stop: no sleep from now on; true if the process sleeps already.
  fn stop(&self) -> bool {
    let mut st = self.lock();
    st.stopping = true;
    self.cond.notify_all();
    st.asleep
  }
}

/// Opens Docker's socket if dockerd hasn't answered in DOCKER_WAIT, and asks the guest to sleep
/// once due. A guest that doesn't power off in POWEROFF_WAIT then is stopped, as at `lodka stop`.
fn watch(ctl: &Control, stopper: &Stopper) {
  let (gate, boot) = (&ctl.gate, Instant::now());
  let mut st = gate.lock();
  loop {
    let Some(next) = st.next(boot, gate.after) else {
      st = gate.cond.wait(st).unwrap();
      continue;
    };

    let now = Instant::now();
    if now < next {
      st = gate.cond.wait_timeout(st, next - now).unwrap().0;
      continue;
    }

    if !st.docker {
      eprintln!("lodka: dockerd did not answer in {}s", DOCKER_WAIT.as_secs());
      st.docker = true;
      gate.cond.notify_all();
    } else if st.sleeping.is_some() {
      eprintln!("lodka: the guest did not power off to sleep, stopping it");
      st.going = true;
      stopper.stop(Stop::Poweroff);
      return;
    } else {
      // Closed before the guest is asked: no connection goes to a guest going to sleep.
      st.sleeping = Some(now);
      drop(st);
      if !ctl.send(&Ctl::Sleep) {
        gate.change(|st| st.sleeping = None);
      }

      st = gate.lock();
    }
  }
}

// MARK: Control

struct Control {
  cur: Mutex<Current>,
  /// How many connections the guest opened: each one's number, in the order it opened them.
  opened: AtomicU64,
  /// The guest's ports on the Mac, kept across connections; set before the guest boots, once
  /// the vsock device that dials them is made.
  ports: Mutex<Option<Ports>>,
  /// The guest's MTU: the Mac's route's, at most the one it started with.
  mtu: AtomicU16,
  /// The Mac's routes into a VPN, which the guest sends TCP to through lodka.
  vpn: Mutex<Vec<Route>>,
  /// The guest's address on vmnet's network, once it says.
  guest: Mutex<Option<Ipv4Addr>>,
  key: String,
  t0: Instant,
  gate: Gate,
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
    self.send_with(|| msg.clone())
  }

  /// As `send`, with the line made under the connection's lock: one made from a value that
  /// changes meanwhile goes after any made from the value before.
  fn send_with(&self, msg: impl FnOnce() -> Ctl) -> bool {
    let mut cur = self.cur.lock().unwrap();
    let Some(x) = cur.out.as_mut() else { return false };
    if writeln!(x, "{}", msg()).is_ok() {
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
    // A `sleep` asked on the connection before may not have reached the guest, which now says
    // whether it idles again.
    self.gate.change(|st| st.sleeping = st.sleeping.filter(|_| st.going));

    self.send(&Ctl::now());
    self.send(&Ctl::Key(self.key.clone()));
    self.send_with(|| Ctl::Mtu(self.mtu.load(Ordering::Relaxed)));
    self.send_with(|| Ctl::Vpn(self.vpn.lock().unwrap().clone()));

    let secs = || self.t0.elapsed().as_secs_f32();
    for line in BufReader::new(stream).lines() {
      let line = line?;
      match Ctl::parse(&line) {
        Some(Ctl::Hello { version }) => eprintln!("lodka: guest {version} up in {:.2}s", secs()),
        Some(Ctl::Addr(ip)) => {
          eprintln!("lodka: guest address {ip}");
          fs::write(dirs::ip_file(), &ip)?;
          *self.guest.lock().unwrap() = ip.parse().ok();
        }
        Some(Ctl::Refused(why)) => refused(&why)?,
        Some(Ctl::Docker) => self.docker_up(secs())?,
        Some(Ctl::Idle) => self.gate.idle(true),
        Some(Ctl::Busy) => self.gate.idle(false),
        Some(Ctl::Sleep) => self.gate.change(|st| st.going = true),
        Some(Ctl::Awake) => self.gate.awake(),
        Some(Ctl::Ports(proto, x)) => {
          if let Some(p) = self.ports.lock().unwrap().as_mut() {
            p.update(proto, &x);
          }
        }
        Some(Ctl::Bind(proto, port)) => self.bind(proto, port),
        _ => eprintln!("lodka: control: unexpected {line:?}"),
      }
    }

    Ok(())
  }

  /// Tells the guest the Mac's routes as they change: the routes into a VPN, which vmnet's NAT
  /// doesn't reach, and the MTU of the Mac's route, at most `most`, the one it started with: vmnet
  /// sends bigger packets on whole, and a VPN's smaller MTU loses them without a word.
  fn follow_routes(&self, most: u16) {
    let mut check = || {
      let mtu = net::mtu_now(most);
      if self.mtu.swap(mtu, Ordering::Relaxed) != mtu {
        eprintln!("lodka: mtu {mtu}, the Mac's route's");
        self.send_with(|| Ctl::Mtu(self.mtu.load(Ordering::Relaxed)));
      }

      let routes = vpn_routes();
      let mut cur = self.vpn.lock().unwrap();
      if *cur != routes {
        let list: Vec<_> = routes.iter().map(|x| x.to_string()).collect();
        eprintln!("lodka: vpn routes: [{}], TCP to them through lodka", list.join(" "));
        *cur = routes;
        drop(cur);
        self.send_with(|| Ctl::Vpn(self.vpn.lock().unwrap().clone()));
      }
    };

    check();
    if let Err(e) = net::watch_routes(&mut check) {
      eprintln!("lodka: the Mac's routes: {e}; the guest's MTU and VPN routes stay");
    }
  }

  /// Whether lodka connects to `ip` for the guest: an address in a VPN's route it told the guest,
  /// outside vmnet's network (a /24), which the guest reaches itself.
  fn is_vpn(&self, ip: Ipv4Addr) -> bool {
    let guest = *self.guest.lock().unwrap();
    vpn::is_reachable(ip)
      && !guest.is_some_and(|g| Route::new(g, 24).contains(ip))
      && self.vpn.lock().unwrap().iter().any(|x| x.contains(ip))
  }

  /// dockerd answers in the guest: the gate opens, and `lodka status` says so.
  fn docker_up(&self, secs: f32) -> io::Result<()> {
    eprintln!("lodka: docker up in {secs:.2}s");
    fs::write(dirs::state_file(), format!("{}\n", dirs::UP))?;
    self.gate.change(|st| st.docker = true);
    Ok(())
  }

  /// Listens on a port Docker publishes and tells the guest whether it does: dockerd waits for
  /// the answer before it starts the container.
  fn bind(&self, proto: Proto, port: Port) {
    let error = self.ports.lock().unwrap().as_mut().and_then(|p| p.bind(proto, port).err());
    self.send(&Ctl::Bound { proto, port, error });
  }
}

/// The Mac's routes into a VPN now; none when the table can't be read, which the log says.
fn vpn_routes() -> Vec<Route> {
  vpn::routes().unwrap_or_else(|e| {
    eprintln!("lodka: the Mac's routes: {e}");
    Vec::new()
  })
}

/// dockerd refused the daemon.json it got and runs with lodka's defaults: `lodka start` and
/// `lodka status` say why. Before dockerd answers, so before `lodka start` sees it.
fn refused(why: &str) -> io::Result<()> {
  eprintln!("lodka: dockerd refused daemon.json, runs without it: {why}");
  fs::write(dirs::refused_file(), format!("{why}\n"))
}

// MARK: Signals

/// The signals that stop the VM.
const STOP_SIGNALS: [libc::c_int; 3] = [libc::SIGTERM, libc::SIGINT, libc::SIGHUP];

/// Blocks the signals that stop the VM in every thread made after it, so `watch_signals` gets
/// them all. The next `lodka _vm` in the process starts with them blocked, and one sent between
/// the two pending.
fn block_signals() -> libc::sigset_t {
  // SAFETY: plain signal set calls on a local set.
  unsafe {
    let mut set: libc::sigset_t = std::mem::zeroed();
    libc::sigemptyset(&mut set);
    for x in STOP_SIGNALS {
      libc::sigaddset(&mut set, x);
    }

    libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
    set
  }
}

/// Whether a signal that stops the VM was sent and not taken yet.
fn stop_pending() -> bool {
  // SAFETY: sigpending fills a local set.
  unsafe {
    let mut set: libc::sigset_t = std::mem::zeroed();
    libc::sigpending(&mut set);
    STOP_SIGNALS.iter().any(|&x| libc::sigismember(&set, x) == 1)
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

      // Not to sleep then: the guest may be powering off for one already, and takes this as it.
      // Past the sleep's start, the signal is sent again, to stay pending for the sleeper.
      if ctl.gate.stop() {
        // SAFETY: a signal to this process, which every thread blocks.
        unsafe { libc::kill(libc::getpid(), sig) };
        return;
      }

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
  use std::io::Read;
  use std::net::{Ipv4Addr, TcpListener, TcpStream, UdpSocket};

  use lodka_vmm::fs::Class;

  use super::*;
  use crate::share::{Device, Folder};

  fn xattr(path: &Path, name: &CStr) -> Option<Vec<u8>> {
    let path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    let mut buf = vec![0u8; 256];
    // SAFETY: reads an attribute into a buffer of `buf.len()` bytes.
    let n = unsafe {
      libc::getxattr(path.as_ptr(), name.as_ptr(), buf.as_mut_ptr().cast(), buf.len(), 0, 0)
    };
    (n >= 0).then(|| buf[..n as usize].to_vec())
  }

  /// The disk is kept from Time Machine as `tmutil addexclusion` keeps a file, once: taken back
  /// into backups, it stays there.
  #[test]
  fn the_disk_is_kept_from_backups_once() {
    let _lock = crate::tests::spawning();
    let dir = std::env::temp_dir().join(format!("lodka-backup-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let (ours, theirs) = (dir.join("ours"), dir.join("theirs"));
    let f = File::create(&ours).unwrap();
    File::create(&theirs).unwrap();
    keep_from_backups(&f).unwrap();
    let st = Command::new("tmutil").arg("addexclusion").arg(&theirs).status().unwrap();
    assert!(st.success());
    let excluded = xattr(&theirs, NO_BACKUP.0).unwrap();
    assert_eq!(xattr(&ours, NO_BACKUP.0).unwrap(), excluded);

    // What `tmutil removeexclusion` does, which takes a second.
    // SAFETY: removes an attribute of a file this test owns.
    assert_eq!(unsafe { libc::fremovexattr(f.as_raw_fd(), NO_BACKUP.0.as_ptr(), 0) }, 0);
    keep_from_backups(&f).unwrap();
    assert_eq!(xattr(&ours, NO_BACKUP.0), None);
    fs::remove_dir_all(&dir).unwrap();
  }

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
  fn sleep_is_due_after_the_idle_and_the_last_connection() {
    let (boot, after, s) = (Instant::now(), Duration::from_secs(60), Duration::from_secs);
    let mut st = GateState::default();
    assert_eq!(st.next(boot, Some(after)), Some(boot + DOCKER_WAIT));

    st.docker = true;
    assert_eq!(st.next(boot, Some(after)), None, "not idle");
    st.idle = Some(boot + s(5));
    assert_eq!(st.next(boot, Some(after)), Some(boot + s(65)));
    assert_eq!(st.next(boot, None), None, "sleep off");
    st.last = Some(boot + s(30));
    assert_eq!(st.next(boot, Some(after)), Some(boot + s(90)));
    st.last = Some(boot + s(1));
    assert_eq!(st.next(boot, Some(after)), Some(boot + s(65)));

    st.sleeping = Some(boot + s(65));
    assert_eq!(st.next(boot, Some(after)), Some(boot + s(65) + POWEROFF_WAIT));
    st.stopping = true;
    assert_eq!(st.next(boot, Some(after)), None, "stopping: the signal's watch stops it");
  }

  #[test]
  fn only_awake_opens_the_gate_after_a_sleep() {
    let gate = Gate::new(Some(Duration::from_secs(60)));
    gate.change(|st| (st.docker, st.sleeping) = (true, Some(Instant::now())));
    gate.idle(false);
    gate.idle(true);
    assert!(!gate.lock().open(), "a busy that crossed the sleep");
    gate.awake();
    let st = gate.lock();
    assert!(st.open() && st.idle.is_none());
  }

  #[test]
  fn the_files_go_once() {
    let mut give = give_once("daemon.json 2\n{}".into());
    let mut got = String::new();
    give().unwrap().read_to_string(&mut got).unwrap();
    assert_eq!(got, "daemon.json 2\n{}");
    assert!(give().is_err(), "a second connection");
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
  fn tells_a_guest_its_mtu_and_vpn_routes() {
    let ctl = Arc::new(Control {
      cur: Mutex::default(),
      opened: AtomicU64::new(0),
      ports: Mutex::new(None),
      mtu: AtomicU16::new(1380),
      vpn: Mutex::new(vec!["10.0.0.0/8".parse().unwrap()]),
      guest: Mutex::default(),
      key: "ssh-ed25519 AAAA lodka".into(),
      t0: Instant::now(),
      gate: Gate::new(None),
    });
    let (mac, guest) = UnixStream::pair().unwrap();
    ctl.attach(mac).unwrap();
    guest.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut lines = BufReader::new(guest).lines().map(|x| Ctl::parse(&x.unwrap()));
    let first: Vec<_> = lines.by_ref().take(4).collect();
    assert!(first.contains(&Some(Ctl::Mtu(1380))), "{first:?}");
    assert!(first.contains(&Some(Ctl::Vpn(vec!["10.0.0.0/8".parse().unwrap()]))), "{first:?}");

    // lodka connects to a told route's address alone, outside the guest's network.
    assert!(ctl.is_vpn(Ipv4Addr::new(10, 1, 2, 3)));
    assert!(!ctl.is_vpn(Ipv4Addr::new(8, 8, 8, 8)));
    *ctl.guest.lock().unwrap() = Some(Ipv4Addr::new(10, 1, 2, 2));
    assert!(!ctl.is_vpn(Ipv4Addr::new(10, 1, 2, 3)));

    // A change after: the next line.
    ctl.mtu.store(1280, Ordering::Relaxed);
    assert!(ctl.send(&Ctl::Mtu(1280)));
    assert_eq!(lines.next(), Some(Some(Ctl::Mtu(1280))));
  }

  #[test]
  fn answers_a_bind_once_the_port_listens() {
    let _lock = crate::tests::binding();
    let dial: Dial = Arc::new(|_, _| Ok(UnixStream::pair()?.0));
    let ctl = Arc::new(Control {
      cur: Mutex::default(),
      opened: AtomicU64::new(0),
      ports: Mutex::new(Some(Ports::new(dial))),
      mtu: AtomicU16::new(1400),
      vpn: Mutex::default(),
      guest: Mutex::default(),
      key: "ssh-ed25519 AAAA lodka".into(),
      t0: Instant::now(),
      gate: Gate::new(None),
    });
    let (mac, guest) = UnixStream::pair().unwrap();
    ctl.attach(mac).unwrap();
    guest.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut lines = BufReader::new(guest.try_clone().unwrap()).lines();
    let mut ask = |proto, port: Port| {
      writeln!(&guest, "{}", Ctl::Bind(proto, port)).unwrap();
      let mut got = lines.by_ref().map(|x| Ctl::parse(&x.unwrap()));
      got.find(|x| matches!(x, Some(Ctl::Bound { .. }))).flatten()
    };

    // The Mac's port takes connections by the time the answer comes.
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let bound = |proto, port| Some(Ctl::Bound { proto, port, error: None });
    assert_eq!(ask(Proto::Tcp, port.into()), bound(Proto::Tcp, port.into()));
    assert!(TcpStream::connect(("127.0.0.1", port)).is_ok());

    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let Some(Ctl::Bound { error: Some(e), .. }) = ask(Proto::Tcp, port.into()) else {
      panic!("no refusal")
    };
    assert!(e.contains("127.0.0.1"), "{e}");

    // On an address of the Mac's, there alone; on one it hasn't (TEST-NET-1), a refusal.
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let at = Port { ip: Some(Ipv4Addr::LOCALHOST.into()), num: port };
    assert_eq!(ask(Proto::Tcp, at), bound(Proto::Tcp, at));
    assert!(TcpStream::connect(("127.0.0.1", port)).is_ok());
    assert!(TcpListener::bind(("::1", port)).is_ok(), "not on ::1");
    let at = Port { ip: Some(Ipv4Addr::new(192, 0, 2, 1).into()), num: port };
    let Some(Ctl::Bound { error: Some(e), .. }) = ask(Proto::Tcp, at) else { panic!("no refusal") };
    assert_eq!(e, format!("the Mac's 192.0.2.1:{port}: the Mac has no such address"));

    // A UDP port: its socket is bound by the time the answer comes, or the Mac's holds it.
    let port = UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    assert_eq!(ask(Proto::Udp, port.into()), bound(Proto::Udp, port.into()));
    assert!(UdpSocket::bind(("127.0.0.1", port)).is_err());
    let taken = UdpSocket::bind("0.0.0.0:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let Some(Ctl::Bound { proto: Proto::Udp, error: Some(e), .. }) = ask(Proto::Udp, port.into())
    else {
      panic!("no refusal")
    };
    assert!(e.contains(&format!("127.0.0.1:{port}/udp")), "{e}");
  }
}
