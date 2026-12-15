// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! PID 1 of lodka's VM: mounts the file systems (a read-only erofs root, the data disk at
//! /var/lib), sets the Mac's time zone, puts dockerd's settings and the CAs from the Mac in place
//! (files.rs), starts the network, sshd and dockerd and keeps them running, reaps orphans, and
//! talks to lodka on the Mac over vsock, which brings the Mac's SSH agent too. Trims its page
//! cache when idle, and powers the VM off when lodka asks, or asks it to sleep and nothing runs
//! (idle.rs). Takes containers' connections to the Mac's address to its localhost (mac.rs). Run
//! by dockerd, it is its userland proxy for a published port (proxy.rs).

mod agent;
mod files;
mod idle;
mod mac;
mod proxy;
mod sys;
mod trim;
mod udp;

use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use std::{fs, io, thread};

use lodka_proto::{DOCKERD_STOP_WAIT, POWEROFF_WAIT};
use sys::mount;

const DATA_DEV: &str = "/dev/vdb";
/// The Mac's /tmp and /var/folders, which the guest's lead to where they are shared.
const MAC_TMP: &str = "/private/tmp";
const VAR_FOLDERS: &str = "/var/folders";
/// This binary, which dockerd runs as its userland proxy.
const SELF: &str = "/sbin/lodka-guest";
const HOST_KEY: &str = "/var/lib/lodka/ssh/ssh_host_ed25519_key";
const PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// How long dockerd waits for the guest's DNS from DHCP: vmnet's interface may come up after the
/// guest boots.
const DNS_WAIT: Duration = Duration::from_secs(10);
/// The open files PID 1 may have: four for each connection lodka forwards (agent.rs), thousands
/// under load; the kernel starts it with 1024.
const FILES: u64 = 1 << 20;
/// The limit PID 1 started with, which the services get back unless they have one of their own.
static FIRST_FILES: OnceLock<libc::rlimit> = OnceLock::new();
/// Set once the VM powers off: services that exit are no longer started again.
pub static STOPPING: AtomicBool = AtomicBool::new(false);
/// How long the processes left after dockerd get to end when the VM powers off.
const REST_WAIT: Duration = Duration::from_secs(5);
/// How long the processes killed then get to end, and what they wrote to reach the data disk and
/// NFS and SMB servers.
const KILL_WAIT: Duration = Duration::from_secs(2);
/// How long the processes stuck on an NFS or SMB server get to end once it's cut off.
const CUT_WAIT: Duration = Duration::from_secs(1);
/// How long the data disk's trim gets as the VM powers off.
const TRIM_WAIT: Duration = Duration::from_secs(1);
// The guest powers off within the time lodka gives it.
const _: () = assert!(
  DOCKERD_STOP_WAIT.as_secs()
    + REST_WAIT.as_secs()
    + KILL_WAIT.as_secs()
    + CUT_WAIT.as_secs()
    + TRIM_WAIT.as_secs()
    < POWEROFF_WAIT.as_secs()
);
/// How long dockerd may take to make its socket.
const DOCKER_SOCK_WAIT: Duration = Duration::from_secs(60);
/// The zone files, from Alpine's tzdata.
const ZONEINFO: &str = "/usr/share/zoneinfo";

macro_rules! log {
  ($($arg:tt)*) => { eprintln!("lodka-guest: {}", format!($($arg)*)) };
}
pub(crate) use log;

fn main() {
  if std::process::id() != 1 {
    proxy::main();
  }

  // SAFETY: setting the environment before any thread starts.
  unsafe { std::env::set_var("PATH", PATH) };
  match sys::set_files(FILES) {
    Ok(x) => _ = FIRST_FILES.set(x),
    Err(e) => log!("{e}"),
  }

  watch_signals();
  if let Err(e) = boot() {
    log!("boot failed: {e}");
    thread::sleep(Duration::from_secs(1));
    sys::poweroff(false);
  }

  let agent = agent::agent_socket().inspect_err(|e| log!("{}: {e}", agent::AGENT_SOCK)).ok();

  for &(name, cmd, files, oom) in SERVICES {
    // dockerd after DHCP, as Docker's systemd unit after network-online.target: a pull right
    // after `lodka start` looks its registry up with resolv.conf, and the containers dockerd
    // starts at once get a copy of it.
    if name == "dockerd" {
      if !wait_dns(DNS_WAIT) {
        log!("no DNS from DHCP in {}s, dockerd starts without it", DNS_WAIT.as_secs());
      }

      // With its DNS, DHCP gave the Mac's address: host.docker.internal, dockerd's host-gateway.
      match mac::start() {
        Ok(()) => files::add_gateway(),
        Err(e) => log!("{}: {e}", mac::NAME),
      }

      files::check(cmd);
    }

    start(name, cmd, files, oom);
  }

  agent::start(agent);
  trim::start();
  reap();
}

// MARK: Boot

const NOSUID: libc::c_ulong = libc::MS_NOSUID;
const NODEV: libc::c_ulong = libc::MS_NODEV;
const NOEXEC: libc::c_ulong = libc::MS_NOEXEC;

/// The kernel's file systems and the ones in memory: source, target, type, flags, options.
const MOUNTS: &[(&str, &str, &str, libc::c_ulong, &str)] = &[
  ("proc", "/proc", "proc", NOSUID | NODEV | NOEXEC, ""),
  ("sysfs", "/sys", "sysfs", NOSUID | NODEV | NOEXEC, ""),
  ("cgroup2", "/sys/fs/cgroup", "cgroup2", NOSUID | NODEV | NOEXEC, "nsdelegate"),
  ("devpts", "/dev/pts", "devpts", NOSUID | NOEXEC, "newinstance,ptmxmode=0666,mode=0620,gid=5"),
  ("shm", "/dev/shm", "tmpfs", NOSUID | NODEV, "mode=1777"),
  ("tmpfs", "/run", "tmpfs", NOSUID | NODEV, "mode=0755"),
  ("tmpfs", "/tmp", "tmpfs", NOSUID | NODEV, "mode=1777"),
  ("tmpfs", "/opt", "tmpfs", NOSUID | NODEV, "mode=0755"), // containerd wants /opt/containerd
];

fn boot() -> io::Result<()> {
  let _ = mount("devtmpfs", "/dev", "devtmpfs", NOSUID, "mode=0755"); // the kernel may have mounted it
  for &(src, dst, kind, flags, data) in MOUNTS {
    mount(src, dst, kind, flags, data)?;
  }

  for (link, to) in [("fd", ""), ("stdin", "/0"), ("stdout", "/1"), ("stderr", "/2")] {
    let _ = symlink(format!("/proc/self/fd{to}"), format!("/dev/{link}"));
  }

  // /etc stays writable over the read-only root, in memory: resolv.conf, hosts, keys.
  for x in ["/run/lodka/etc/upper", "/run/lodka/etc/work"] {
    fs::create_dir_all(x)?;
  }

  mount(
    "overlay",
    "/etc",
    "overlay",
    0,
    "lowerdir=/etc,upperdir=/run/lodka/etc/upper,workdir=/run/lodka/etc/work",
  )?;

  sys::sethostname("lodka")?;
  fs::write("/etc/hostname", "lodka\n")?;
  let hosts = fs::read_to_string("/etc/hosts").unwrap_or_default();
  fs::write("/etc/hosts", format!("{hosts}127.0.1.1\tlodka\n"))?;
  if let Err(e) = zone() {
    log!("time zone: {e}");
  }

  for (key, value) in SYSCTLS {
    if let Err(e) = fs::write(format!("/proc/sys/{}", key.replace('.', "/")), value) {
      log!("sysctl {key}: {e}");
    }
  }

  var()?;
  let tops = shares();
  // On the tops while they can be written: the socket's folders where no share has them.
  docker_link();
  seal(&tops);
  rosetta();
  files::receive();
  host_key()?;
  run("ip", &["link", "set", "lo", "up"])?;
  run("ip", &["link", "set", "eth0", "up"])?;
  Ok(())
}

/// /var in memory, with the data disk at /var/lib: Docker's images, containers and volumes,
/// the SSH host key and root's home. The disk gets a file system on first boot and grows with
/// its device.
fn var() -> io::Result<()> {
  mount("tmpfs", "/var", "tmpfs", NOSUID | NODEV, "mode=0755")?;
  for x in ["lib", "log", "cache", "spool", "empty"] {
    fs::create_dir_all(format!("/var/{x}"))?;
  }

  fs::create_dir_all("/var/tmp")?;
  fs::set_permissions("/var/tmp", fs::Permissions::from_mode(0o1777))?;
  fs::create_dir_all("/run/lock")?;
  symlink("/run", "/var/run")?;
  symlink("/run/lock", "/var/lock")?;

  if !sys::is_ext4(DATA_DEV)? {
    if !blank_disk() {
      let msg = "the data disk has data but no ext4 file system; lodka delete makes a new disk";
      return Err(io::Error::other(msg));
    }

    log!("making the data disk's file system");
    // Lazy init: the disk is a sparse file, zeroes cost nothing to read back.
    let opts = "lazy_itable_init=1,lazy_journal_init=1,nodiscard";
    run("mkfs.ext4", &["-q", "-F", "-m", "0", "-L", "lodka-data", "-E", opts, DATA_DEV])?;
  }

  // discard: space Docker frees goes back to the Mac at once.
  mount(DATA_DEV, "/var/lib", "ext4", libc::MS_NOATIME, "discard")?;
  if let Err(e) = sys::grow_ext4("/var/lib", DATA_DEV) {
    log!("{e}");
  }

  // NFS 4's client name is the host name, the same on every lodka, without this: a server takes
  // two Macs for one client restarting and drops the first's opens and locks.
  let id = sys::ext4_uuid(DATA_DEV);
  if let Err(e) = id.and_then(|x| fs::write("/sys/fs/nfs/net/nfs_client/identifier", x)) {
    log!("NFS client id: {e}");
  }

  // root's home keeps what a person leaves there.
  fs::create_dir_all("/var/lib/lodka/root")?;
  mount("/var/lib/lodka/root", "/root", "", libc::MS_BIND, "")
}

/// The Mac's folders lodka shares, each at its Mac path from the kernel command line, over a
/// small tmpfs on /Users, /Volumes and /private, which `seal` makes read-only: Docker fails on a
/// path outside them, where it made an empty folder. The Mac's side refuses what is hidden or
/// read-only, even to root here. Each file shows whoever asks as its owner, and macOS checks
/// access as the Mac user (`caller_owns`, guest/patches); no setuid file there runs as root.
fn shares() -> Vec<String> {
  let paths = lodka_proto::shares(&cmdline());
  let within =
    |x: &[String], top: &str| x.iter().any(|x| x == top || x.starts_with(&format!("{top}/")));
  let mut tops = Vec::new();
  for top in ["/Users", "/Volumes", "/private"] {
    if !within(&paths, top) {
      continue;
    }

    match mount("tmpfs", top, "tmpfs", NOSUID | NODEV, "mode=0755,size=1m") {
      Ok(()) => tops.push(top.to_string()),
      Err(e) => log!("{top}: {e}"),
    }
  }

  let mut mounted = Vec::new();
  for (i, path) in paths.iter().enumerate() {
    let tag = lodka_proto::share_tag(i);
    if let Err(e) = mount(&tag, path, "virtiofs", NOSUID | NODEV, "caller_owns") {
      log!("{path}: {e}");
      continue;
    }

    mounted.push(path.clone());

    // Readahead past the kernel's 128 KiB, which halves a sequential read's speed: four 1 MiB
    // requests in flight.
    let Ok(dev) = fs::metadata(path).map(|x| x.dev()) else { continue };
    let bdi = format!("/sys/class/bdi/{}:{}/read_ahead_kb", libc::major(dev), libc::minor(dev));
    if let Err(e) = fs::write(&bdi, "4096") {
      log!("{bdi}: {e}");
    }
  }

  for (path, to) in tmp_binds(&mounted) {
    if let Err(e) = mount(path, &to, "", libc::MS_BIND, "") {
      log!("{to}: {e}");
    }
  }

  let folders = format!("/private{VAR_FOLDERS}");
  if within(&mounted, &folders)
    && let Err(e) = symlink(&folders, VAR_FOLDERS)
  {
    log!("{VAR_FOLDERS}: {e}");
  }

  tops
}

/// Tmpfs mounts read-only: the shares' tops, the socket's.
fn seal(tops: &[String]) {
  for top in tops {
    if let Err(e) =
      mount("tmpfs", top, "tmpfs", libc::MS_REMOUNT | libc::MS_RDONLY | NOSUID | NODEV, "")
    {
      log!("{top}: {e}");
    }
  }
}

/// The shared folders bound on /tmp, and where: the Mac's /tmp leads into /private, and the VM's
/// does where the Mac's is shared (`-v /tmp/x`); else it stays the VM's, which programs here write
/// to, with the folders shared from the Mac's at their names (`share = /tmp/proj`).
fn tmp_binds(paths: &[String]) -> Vec<(&str, String)> {
  let to = |x: &str| match x.strip_prefix(MAC_TMP)? {
    "" => Some("/tmp".to_string()),
    x if x.starts_with('/') => Some(format!("/tmp{x}")),
    _ => None,
  };

  paths.iter().filter_map(|x| Some((x.as_str(), to(x)?))).collect()
}

/// binfmt_misc's entry for x86-64 ELF files, Apple's magic and mask, its escapes left for the
/// kernel to read. F opens Rosetta now, for an exec in any container whatever its mounts; C gives
/// a setuid program its file's credentials; P keeps argv[0], a login shell's `-bash` (`su -`).
const ROSETTA_BINFMT: &str = concat!(
  r":rosetta:M::",
  r"\x7fELF\x02\x01\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x02\x00\x3e\x00:",
  r"\xff\xff\xff\xff\xff\xfe\xfe\x00\xff\xff\xff\xff\xff\xff\xff\xff\xfe\xff\xff\xff:",
  "/mnt/rosetta/rosetta:PCF",
);
/// prctl's PR_SET_MEM_MODEL (guest/patches): x86's memory ordering for a thread, which Rosetta
/// asks for.
const PR_SET_MEM_MODEL: libc::c_int = 0x4d4d_444c;

/// x86-64 programs through Rosetta, when lodka shares its folder: mounted at /mnt/rosetta, its
/// binary their interpreter.
fn rosetta() {
  if !flag(lodka_proto::ROSETTA_ARG) {
    return;
  }

  let register = || -> io::Result<()> {
    let ro = libc::MS_RDONLY | NOSUID | NODEV;
    mount(lodka_proto::ROSETTA_TAG, "/mnt/rosetta", "virtiofs", ro, "")?;
    let binfmt = "/proc/sys/fs/binfmt_misc";
    mount("binfmt_misc", binfmt, "binfmt_misc", NOSUID | NODEV | NOEXEC, "")?;
    fs::write(format!("{binfmt}/register"), ROSETTA_BINFMT)
  };

  if let Err(e) = register() {
    log!("rosetta: {e}");
    return;
  }

  // SAFETY: switches this thread to x86's ordering and back, which the kernel refuses where it
  // can't; nothing runs on it in between.
  let tso = unsafe { libc::prctl(PR_SET_MEM_MODEL, 1, 0, 0, 0) == 0 };
  // SAFETY: as above.
  unsafe { libc::prctl(PR_SET_MEM_MODEL, 0, 0, 0, 0) };
  if !tso {
    log!("rosetta: no x86 memory ordering here, multithreaded x86-64 programs may fail");
  }
}

/// The Mac's time zone, which lodka names at boot, as Docker Desktop's VM has it: /etc/localtime
/// a link to its file and /etc/timezone its name, as Alpine's setup-timezone makes them, there
/// before dockerd starts a container that mounts them. UTC when lodka names no zone tzdata has.
fn zone() -> io::Result<()> {
  let cmdline = cmdline();
  let zone = match lodka_proto::zone(&cmdline) {
    Some(x) if Path::new(ZONEINFO).join(x).is_file() => x,
    Some(x) => {
      log!("time zone {x}: not in {ZONEINFO}, UTC instead");
      "UTC"
    }
    None => "UTC",
  };

  let _ = fs::remove_file("/etc/localtime");
  symlink(format!("{ZONEINFO}/{zone}"), "/etc/localtime")?;
  fs::write("/etc/timezone", format!("{zone}\n"))
}

/// Docker's socket on the Mac at its path in the guest too, a link to dockerd's: a container that
/// mounts the path DOCKER_HOST names (Testcontainers' Ryuk) gets the VM's Docker. A link, as a
/// restarted dockerd makes its socket anew.
fn docker_link() {
  let Some(path) = lodka_proto::sock(&cmdline()) else { return };
  if let Err(e) = link_sock(Path::new(&path), Path::new(agent::DOCKER_SOCK)) {
    log!("{path}: {e}");
  }
}

/// A tmpfs made read-only as this drops, however what was made on it went.
struct Sealed(String);

impl Drop for Sealed {
  fn drop(&mut self) {
    seal(std::slice::from_ref(&self.0));
  }
}

/// A link at `path` to `to`, in its folder as the Mac's links lead, made the guest's own: a tmpfs
/// over the Mac's one lodka shows in a share, or folders made on the guest's file systems, with a
/// tmpfs over an empty read-only one (/private, /Users with nothing shared). Either tmpfs is
/// read-only once the link is on it: a container's `-v` there fails, as elsewhere outside a share.
fn link_sock(path: &Path, to: &Path) -> io::Result<()> {
  let normal = path.components().skip(1).all(|x| matches!(x, Component::Normal(_)));
  let name = path.file_name().filter(|_| path.is_absolute() && normal);
  let dir = path.parent().filter(|x| *x != Path::new("/"));
  let (Some(name), Some(dir)) = (name, dir) else {
    return Err(io::Error::other("not a socket's path"));
  };

  // The kernel looks up a folder the path leaves by `..` too: it must be there.
  let mut walk = lodka_proto::walk(dir, |x| fs::read_link(x).ok());
  if let Some((x, _)) = walk.iter().find(|x| !x.1 && !x.0.is_dir()) {
    return Err(io::Error::other(format!("{}: no such folder on the way", x.display())));
  }

  let dir = walk.pop().map_or(dir.into(), |x| x.0);
  let mut top = dir.as_path();
  while !top.is_dir() {
    top = top.parent().unwrap_or(Path::new("/"));
  }

  let opts = "mode=0755,size=64k";
  let tmpfs = |x: &Path| mount("tmpfs", &x.to_string_lossy(), "tmpfs", NOSUID | NODEV, opts);
  let (mac, ro) = sys::mac_or_ro(&top.to_string_lossy())?;
  let mut _sealed = None;
  if mac {
    let dev = |x: &Path| fs::metadata(x).map(|x| x.dev());
    if top != dir {
      return Err(io::Error::other("lodka shows no such folder of the Mac's"));
    }

    if dev(&dir)? != dev(dir.parent().unwrap_or(&dir))? {
      return Err(io::Error::other(format!("{} is a shared folder", dir.display())));
    }

    tmpfs(&dir)?;
    _sealed = Some(Sealed(dir.to_string_lossy().into_owned()));
  } else if ro {
    if fs::read_dir(top)?.next().is_some() {
      return Err(io::Error::other(format!("{} is read-only", top.display())));
    }

    tmpfs(top)?;
    _sealed = Some(Sealed(top.to_string_lossy().into_owned()));
  }

  // A link left from a boot before, on the data disk at /var/lib, goes; nothing else does.
  let at = dir.join(name);
  fs::create_dir_all(&dir)?;
  if fs::symlink_metadata(&at).is_ok_and(|x| x.is_symlink()) {
    fs::remove_file(&at)?;
  }

  symlink(to, &at)?;
  if fs::read_link(path).is_ok_and(|x| x == to) {
    return Ok(());
  }

  let _ = fs::remove_file(&at);
  Err(io::Error::other(format!("made at {}, not found here", at.display())))
}

/// Whether lodka says the data disk is blank, none of it on the Mac yet: a disk only gets a file
/// system then, as one with a damaged file system may still hold data.
fn blank_disk() -> bool {
  flag("lodka.blank")
}

/// Whether the kernel command line has this word, a flag lodka sets.
fn flag(x: &str) -> bool {
  cmdline().split_whitespace().any(|w| w == x)
}

fn cmdline() -> String {
  fs::read_to_string("/proc/cmdline").unwrap_or_default()
}

/// sshd's host key, made on the first boot and synced at once: a VM stopped before the guest
/// wrote it back left it empty, and sshd down on every boot after.
fn host_key() -> io::Result<()> {
  if fs::metadata(HOST_KEY).is_ok_and(|x| x.len() > 0) {
    return Ok(());
  }

  let public = format!("{HOST_KEY}.pub");
  fs::create_dir_all("/var/lib/lodka/ssh")?;
  let _ = fs::remove_file(HOST_KEY);
  let _ = fs::remove_file(&public);
  run("ssh-keygen", &["-q", "-t", "ed25519", "-N", "", "-f", HOST_KEY])?;
  for x in [HOST_KEY, &public] {
    fs::File::open(x)?.sync_all()?;
  }

  Ok(())
}

/// Runs a command to its end; only while booting, before the reaper takes every exit.
fn run(cmd: &str, args: &[&str]) -> io::Result<()> {
  let st = Command::new(cmd).args(args).stdin(Stdio::null()).status()?;
  match st.success() {
    true => Ok(()),
    false => Err(io::Error::other(format!("{cmd}: {st}"))),
  }
}

const SYSCTLS: &[(&str, &str)] = &[
  ("fs.inotify.max_user_watches", "1048576"),
  ("fs.inotify.max_user_instances", "8192"),
  ("net.core.somaxconn", "4096"),
  ("net.ipv4.ip_forward", "1"),
  // dockerd binds a port published on one of the Mac's own addresses (`-p 192.168.1.20:8080:80`)
  // in the guest, which hasn't it; the Mac listens there (proxy.rs). Set before dockerd starts,
  // the containers it starts at once keep their ports.
  ("net.ipv4.ip_nonlocal_bind", "1"),
  ("net.ipv6.ip_nonlocal_bind", "1"),
  // Some networks drop full-size packets without telling (seen on a link with a 1420 MTU):
  // TCP lowers its segment size once it sees them lost.
  ("net.ipv4.tcp_mtu_probing", "1"),
  ("vm.max_map_count", "1048576"),
  // Compaction moves pages into memory given back to the Mac, which takes it again; it runs
  // once after a trim instead (trim.rs).
  ("vm.compaction_proactiveness", "0"),
  ("kernel.panic", "-1"),
];

// MARK: Services

/// The services running now: pid and name.
static RUNNING: Mutex<Vec<(u32, &str)>> = Mutex::new(Vec::new());

/// The services running now, by pid and name.
pub fn services() -> Vec<(u32, &'static str)> {
  RUNNING.lock().unwrap().clone()
}

/// Name, command line, the open files it may have when more than the kernel's default, and its
/// oom_score_adj, which its children keep: the lower, the later the kernel kills it when memory
/// runs out; a container's is 0.
const SERVICES: &[(&str, &[&str], Option<u64>, i32)] = &[
  // Never: a new udhcpc starts by taking eth0's address away.
  (
    "udhcpc",
    &["udhcpc", "-f", "-i", "eth0", "-s", "/usr/lib/lodka/udhcpc.sh", "-x", "hostname:lodka"],
    None,
    -1000,
  ),
  // sshd lowers itself to -1000 and gives its sessions back their 0.
  ("sshd", &["/usr/sbin/sshd", "-D", "-e"], None, 0),
  // As Docker's systemd unit, and so its containerd, shims and proxies; containers get 0 from
  // dockerd. Its socket lodka's, as the unit's `-H fd://`; lodka-guest its userland proxy: the
  // Mac listens on a port before its container starts. The rest is in daemon.json (files.rs).
  (
    "dockerd",
    &["dockerd", "-H", "unix:///run/docker.sock", "--userland-proxy-path", SELF],
    Some(1 << 20),
    -500,
  ),
];

fn start(name: &'static str, cmd: &[&str], files: Option<u64>, oom: i32) {
  let files = files.map(|n| libc::rlimit { rlim_cur: n, rlim_max: n });
  let files = files.or(FIRST_FILES.get().copied());
  // dockerd's socket from a dockerd before, which it makes anew.
  let old_sock =
    (name == "dockerd").then(|| fs::metadata(agent::DOCKER_SOCK).map(|x| x.ino()).ok());
  let mut c = Command::new(cmd[0]);
  // Temp files in the VM's own /var/tmp: /tmp may be the Mac's, and dockerd mounts image layers
  // in a temp folder.
  c.args(&cmd[1..]).stdin(Stdio::null()).env("TMPDIR", "/var/tmp");

  let score = format!("{oom}\n");
  let unset = format!("lodka-guest: {name}: oom_score_adj {oom} not set\n");
  // SAFETY: between fork and exec, calls that touch only the child and allocate nothing: it gets
  // no signals blocked (PID 1 blocks those it waits for, and a child keeps the mask), its open
  // files' limit and its OOM score, from strings made before the fork, or a line on the console.
  unsafe {
    c.pre_exec(move || {
      let mut set: libc::sigset_t = std::mem::zeroed();
      libc::sigemptyset(&mut set);
      libc::pthread_sigmask(libc::SIG_SETMASK, &set, std::ptr::null_mut());
      if let Some(x) = files {
        libc::setrlimit(libc::RLIMIT_NOFILE, &x);
      }

      let fd = libc::open(c"/proc/self/oom_score_adj".as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
      if fd < 0 || libc::write(fd, score.as_ptr().cast(), score.len()) < 0 {
        libc::write(libc::STDERR_FILENO, unset.as_ptr().cast(), unset.len());
      }

      if fd >= 0 {
        libc::close(fd);
      }

      Ok(())
    })
  };

  // Under the lock, so the reaper can't take the child for a stranger before it is listed, and
  // a shutdown, which sets STOPPING before it looks, sees every service started.
  let mut list = RUNNING.lock().unwrap();
  if STOPPING.load(Ordering::Acquire) {
    return;
  }

  match c.spawn() {
    Ok(x) => {
      list.push((x.id(), name));
      if let Some(old) = old_sock {
        open_docker_sock(x.id(), old);
      }
    }
    Err(e) => {
      log!("{name}: {e}, starting it again");
      again(name);
    }
  }
}

/// Opens the socket dockerd `pid` makes, not the `old` one, to every user, as Docker Desktop does:
/// a container that mounts it may run as `-u 1000` or its image's own user. dockerd makes it 0660
/// before it starts the containers it restarts, which take it at once; this sees it within ms.
fn open_docker_sock(pid: u32, old: Option<u64>) {
  let open = move || {
    let t0 = Instant::now();
    while t0.elapsed() < DOCKER_SOCK_WAIT && services().contains(&(pid, "dockerd")) {
      // 0 until dockerd sets its mode, after it binds.
      let made = fs::metadata(agent::DOCKER_SOCK).ok().filter(|x| x.mode() & 0o777 != 0);
      if made.is_some_and(|x| Some(x.ino()) != old) {
        let all = fs::Permissions::from_mode(0o666);
        if let Err(e) = fs::set_permissions(agent::DOCKER_SOCK, all) {
          log!("{}: {e}", agent::DOCKER_SOCK);
        }

        return;
      }

      thread::sleep(Duration::from_millis(2));
    }
  };

  if let Err(e) = thread::Builder::new().spawn(open) {
    log!("{}: {e}", agent::DOCKER_SOCK);
  }
}

/// Waits up to `wait` for a nameserver in resolv.conf, which udhcpc's hook writes.
fn wait_dns(wait: Duration) -> bool {
  let t0 = Instant::now();
  loop {
    let conf = fs::read_to_string("/etc/resolv.conf").unwrap_or_default();
    if conf.lines().any(|x| x.starts_with("nameserver")) {
      return true;
    }

    if t0.elapsed() >= wait {
      return false;
    }

    thread::sleep(Duration::from_millis(5));
  }
}

/// Starts a service again in a second.
fn again(name: &'static str) {
  thread::spawn(move || {
    thread::sleep(Duration::from_secs(1));
    if let Some(&(_, cmd, files, oom)) = SERVICES.iter().find(|x| x.0 == name) {
      start(name, cmd, files, oom);
    }
  });
}

/// Waits for every process that ends, as PID 1 must; starts a service again a second after it
/// exits.
fn reap() -> ! {
  loop {
    let mut status = 0;
    // SAFETY: waits for any child.
    let pid = unsafe { libc::waitpid(-1, &mut status, 0) };
    if pid <= 0 {
      thread::sleep(Duration::from_millis(100));
      continue;
    }

    let mut list = RUNNING.lock().unwrap();
    let Some(i) = list.iter().position(|x| x.0 == pid as u32) else { continue };
    let (_, name) = list.remove(i);
    drop(list);
    if STOPPING.load(Ordering::Acquire) {
      continue;
    }

    if name == "dockerd" {
      files::exited(agent::docker_answered());
    }

    log!("{name} exited ({status:#x}), starting it again");
    again(name);
  }
}

/// busybox's reboot, halt and poweroff ask init with SIGTERM, SIGUSR1 and SIGUSR2. Blocked here
/// before any other thread starts, so in all of them: the kernel then queues them for PID 1,
/// which it otherwise spares the signals it has no handler for.
fn watch_signals() {
  // SAFETY: plain signal set calls on a local set.
  let set = unsafe {
    let mut set: libc::sigset_t = std::mem::zeroed();
    libc::sigemptyset(&mut set);
    for x in [libc::SIGTERM, libc::SIGUSR1, libc::SIGUSR2] {
      libc::sigaddset(&mut set, x);
    }

    libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
    set
  };

  thread::spawn(move || {
    let mut sig = 0;
    // SAFETY: waits for one of the signals in `set`, blocked in every thread.
    unsafe { libc::sigwait(&set, &mut sig) };
    shutdown(sig == libc::SIGTERM);
  });
}

/// Stops every process, then powers the VM off or restarts it. dockerd goes first, alone, and
/// gets DOCKERD_STOP_WAIT: it stops the containers, each within its own stop timeout, then
/// containerd and its shims, which outlive a SIGTERM of their own. The rest get REST_WAIT.
pub fn shutdown(restart: bool) -> ! {
  // A second call, as lodka's power off during a sleep's, waits for the first's end.
  if STOPPING.swap(true, Ordering::AcqRel) {
    loop {
      thread::park();
    }
  }

  log!("{}", if restart { "rebooting" } else { "powering off" });
  let t0 = Instant::now();
  let running = |name| RUNNING.lock().unwrap().iter().find(|x| x.1 == name).map(|x| x.0);
  if let Some(pid) = running("dockerd") {
    // SAFETY: a signal to a child of ours, not reaped yet.
    unsafe { libc::kill(pid as i32, libc::SIGTERM) };
  }

  while t0.elapsed() < DOCKERD_STOP_WAIT && running("dockerd").is_some() {
    thread::sleep(Duration::from_millis(50));
  }

  // SAFETY: signals every process but PID 1.
  unsafe { libc::kill(-1, libc::SIGTERM) };
  let t1 = Instant::now();
  while t1.elapsed() < REST_WAIT && !sys::others().is_empty() {
    thread::sleep(Duration::from_millis(50));
  }

  let left = sys::others();
  if !left.is_empty() {
    log!("still running after {:.0}s, killed: {}", t0.elapsed().as_secs_f32(), left.join(", "));
  }

  // SAFETY: as above.
  unsafe { libc::kill(-1, libc::SIGKILL) };
  // Before the cut, what the killed processes wrote goes out, NFS's commits too, which a kill
  // doesn't wait for: a live server gets it, a gone one holds this sync until the cut.
  // SAFETY: flushes the file systems.
  let synced = thread::spawn(|| unsafe { libc::sync() });
  let t1 = Instant::now();
  while t1.elapsed() < KILL_WAIT && (!sys::others().is_empty() || !synced.is_finished()) {
    thread::sleep(Duration::from_millis(10));
  }

  cut_network_mounts();
  let t1 = Instant::now();
  while t1.elapsed() < CUT_WAIT && !sys::others().is_empty() {
    thread::sleep(Duration::from_millis(10));
  }

  unmount_data();
  sys::poweroff(restart)
}

/// Cuts NFS and SMB off, whose server may be gone, as a container's own NFS server stops with the
/// others: a process writing to one outlives SIGKILL, and the last sync waits for the server past
/// lodka's POWEROFF_WAIT. Each NFS superblock's `shutdown` (Linux 6.8) fails its calls with EIO,
/// then and later, those dockerd detached (moby/sys's `Unmount`) too. SMB's shutdown fails the
/// writes it hasn't sent, retried ones too, and a forced unmount wakes those waiting.
fn cut_network_mounts() {
  for x in fs::read_dir("/sys/fs/nfs").into_iter().flatten().flatten() {
    let knob = x.path().join("shutdown");
    if knob.exists()
      && let Err(e) = fs::write(&knob, "1")
    {
      log!("{}: {e}", knob.display());
    }
  }

  let info = fs::read("/proc/self/mountinfo").unwrap_or_default();
  for (path, kind) in sys::network_mounts(&String::from_utf8_lossy(&info)) {
    if matches!(kind.as_str(), "cifs" | "smb3")
      && let Err(e) = sys::smb_shutdown(&path)
    {
      log!("{e}");
    }

    if let Err(e) = sys::umount_force(&path) {
      log!("{e}");
    }
  }
}

/// Closes the data disk's journal, so the next boot replays none: unmounts the disk's other
/// mounts (Docker's root, bound onto itself, and /root) and what is below them, makes it
/// read-only, which closes the journal even if a mount stays, gives its free space back to the
/// Mac, then unmounts /var/lib.
fn unmount_data() {
  let dev = match fs::metadata("/var/lib") {
    Ok(x) => format!("{}:{}", libc::major(x.dev()), libc::minor(x.dev())),
    Err(e) => {
      log!("/var/lib: {e}");
      return;
    }
  };

  // Rounds until one unmounts nothing: a mount on top of another hides the ones below it.
  let info = fs::read("/proc/self/mountinfo").unwrap_or_default();
  let mut left = sys::mounts_of(&String::from_utf8_lossy(&info), &dev, "/var/lib");
  while !left.is_empty() {
    let mut errors = Vec::new();
    let before = left.len();
    left.retain(|x| sys::umount(x).map_err(|e| errors.push(e)).is_err());
    if left.len() == before {
      errors.iter().for_each(|e| log!("{e}"));
      break;
    }
  }

  // ext4 discards what a commit frees from a worker that gives up once an unmount starts: the
  // space Docker freed in the seconds before a stop stayed in the Mac's file. A trim sends it.
  let ro = sys::remount_ro("/var/lib");
  for x in [ro, sys::trim("/var/lib", TRIM_WAIT), sys::umount("/var/lib")] {
    if let Err(e) = x {
      log!("{e}");
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  /// The magic and mask as binfmt_misc reads them, and an ELF header's first 20 bytes.
  fn matches(header: &[u8]) -> bool {
    let fields: Vec<&str> = ROSETTA_BINFMT.split(':').collect();
    assert_eq!((fields.len(), fields[1], fields[2], fields[7]), (8, "rosetta", "M", "PCF"));
    // Unquoted as the kernel does: `\xHH` a byte, any other character itself.
    let bytes = |x: &str| -> Vec<u8> {
      let (mut out, mut s) = (Vec::new(), x.as_bytes());
      while let Some(&b) = s.first() {
        match s.strip_prefix(b"\\x") {
          Some(hex) => {
            out.push(u8::from_str_radix(std::str::from_utf8(&hex[..2]).unwrap(), 16).unwrap());
            s = &hex[2..];
          }
          None => {
            out.push(b);
            s = &s[1..];
          }
        }
      }

      out
    };
    let (magic, mask) = (bytes(fields[4]), bytes(fields[5]));
    assert_eq!((magic.len(), mask.len()), (20, 20));
    (0..20).all(|i| (header[i] ^ magic[i]) & mask[i] == 0)
  }

  /// On the guest's own file systems: the folders made, the link to the socket. Runs in the VM.
  #[test]
  fn the_socket_links_in_the_guests_folders() {
    let tmp = std::env::temp_dir().join(format!("lodka-sock-{}", std::process::id()));
    let path = tmp.join("it's a dir ж/lodka/docker.sock");
    link_sock(&path, Path::new("/run/docker.sock")).unwrap();
    assert_eq!(fs::read_link(&path).unwrap(), Path::new("/run/docker.sock"));

    // Through a link to a folder that isn't there: made where it leads.
    symlink(tmp.join("away"), tmp.join("link")).unwrap();
    link_sock(&tmp.join("link/lodka/docker.sock"), Path::new("/run/docker.sock")).unwrap();
    let made = tmp.join("away/lodka/docker.sock");
    assert_eq!(fs::read_link(made).unwrap(), Path::new("/run/docker.sock"));
    // A folder left by `..` that isn't there: the kernel finds nothing past it.
    symlink("missing/../away2", tmp.join("link2")).unwrap();
    assert!(link_sock(&tmp.join("link2/docker.sock"), Path::new("/run/docker.sock")).is_err());
    for x in ["", "docker.sock", "/", "/x/../docker.sock", "/docker.sock"] {
      assert!(link_sock(Path::new(x), Path::new("/run/docker.sock")).is_err(), "{x}");
    }

    fs::remove_dir_all(&tmp).unwrap();
  }

  #[test]
  fn binfmt_takes_x86_64_elf_only() {
    // ELF64, little-endian, version 1, then e_type and e_machine.
    let elf = |abi: u8, kind: u8, machine: u8| {
      let mut h = [0u8; 20];
      h[..8].copy_from_slice(&[0x7f, b'E', b'L', b'F', 2, 1, 1, abi]);
      h[16..20].copy_from_slice(&[kind, 0, machine, 0]);
      h
    };

    for (abi, kind) in [(0, 2), (0, 3), (3, 2)] {
      assert!(matches(&elf(abi, kind, 0x3e)), "x86-64, abi {abi}, type {kind}");
    }

    assert!(!matches(&elf(0, 2, 0xb7)), "arm64");
    assert!(!matches(&elf(0, 1, 0x3e)), "a relocatable object");
  }

  /// /tmp is the Mac's where it is shared; else the VM's, which containerd makes its mounts in
  /// (compat.py's P11b with `share = none`), with the folders shared from it.
  #[test]
  fn tmp_is_the_macs_only_where_shared() {
    let paths = |x: &[&str]| x.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let all = paths(&["/Users/u", "/private/tmp", "/private/var/folders/x/y/T"]);
    assert_eq!(tmp_binds(&all), [("/private/tmp", "/tmp".to_string())]);

    let some = paths(&["/Users/u", "/private/tmp/proj", "/private/tmpx"]);
    assert_eq!(tmp_binds(&some), [("/private/tmp/proj", "/tmp/proj".to_string())]);
    assert!(tmp_binds(&paths(&["/Users/u"])).is_empty());
    assert!(tmp_binds(&[]).is_empty());
  }
}
