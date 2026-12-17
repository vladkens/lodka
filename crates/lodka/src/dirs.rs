// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! lodka's folders, by the XDG Base Directory spec, the files in them, and the VM's settings.

use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{env, fs, io};

use crate::bad;
use crate::share::{self, Share};

pub const GIB: u64 = 1 << 30;

/// The VM's settings: ~/.config/lodka/lodka.conf.
pub fn config_dir() -> PathBuf {
  xdg("XDG_CONFIG_HOME", ".config")
}

/// The VM's disk and lodka's SSH key.
pub fn data_dir() -> PathBuf {
  xdg("XDG_DATA_HOME", ".local/share")
}

/// What the running VM writes: logs, its lock, its address, the Docker socket.
pub fn state_dir() -> PathBuf {
  xdg("XDG_STATE_HOME", ".local/state")
}

fn xdg(var: &str, default: &str) -> PathBuf {
  let home = PathBuf::from(env::var_os("HOME").unwrap_or_default());
  base(env::var_os(var), &home, default).join("lodka")
}

/// The folder an XDG variable names, or its default in the home folder when it is unset, empty
/// or not absolute, which the spec says to ignore.
fn base(var: Option<OsString>, home: &Path, default: &str) -> PathBuf {
  match var.map(PathBuf::from) {
    Some(x) if x.is_absolute() => x,
    _ => home.join(default),
  }
}

/// Makes a folder of lodka's, readable by its owner only.
pub fn mkdir(dir: &Path) -> io::Result<()> {
  fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

pub fn pid_file() -> PathBuf {
  state_dir().join("lodka.pid")
}

/// The VM's lock, a write lock on the pid file: the VM holds it while it runs; None when taken. The
/// file stays (a lock is on a file, not a name), and the holder never opens it again: closing any
/// descriptor of it drops the process's locks.
pub fn lock() -> io::Result<Option<File>> {
  mkdir(&state_dir())?;
  let f = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(pid_file())?;
  let l = whole_file(libc::F_WRLCK);
  // SAFETY: fcntl on an open file with a lock description that outlives the call.
  if unsafe { libc::fcntl(f.as_raw_fd(), libc::F_SETLK, &l) } == 0 {
    return Ok(Some(f));
  }

  let e = io::Error::last_os_error();
  match e.raw_os_error() {
    Some(libc::EAGAIN | libc::EACCES) => Ok(None),
    _ => Err(e),
  }
}

/// The pid of the process that holds the VM's lock, asked of the kernel: the pid file's text
/// is stale for a moment while a new VM takes the lock.
pub fn running() -> Option<i32> {
  let f = File::open(pid_file()).ok()?;
  let mut l = whole_file(libc::F_WRLCK);
  // SAFETY: as in `lock`; F_GETLK fills in `l`.
  if unsafe { libc::fcntl(f.as_raw_fd(), libc::F_GETLK, &mut l) } != 0 {
    return None;
  }

  (l.l_type != libc::F_UNLCK).then_some(l.l_pid)
}

/// The data disk's own lock, a flock: the VM holds it as long as it runs, whatever its other
/// folders, and `lodka delete` while it deletes the disk; false when taken.
pub fn lock_disk(f: &File) -> io::Result<bool> {
  // SAFETY: flock on an open file.
  if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
    return Ok(true);
  }

  let e = io::Error::last_os_error();
  match e.raw_os_error() {
    Some(libc::EWOULDBLOCK) => Ok(false),
    _ => Err(e),
  }
}

fn whole_file(kind: libc::c_short) -> libc::flock {
  // SAFETY: a plain C struct, valid zeroed; a length of 0 locks to the end of the file.
  let mut l: libc::flock = unsafe { std::mem::zeroed() };
  l.l_type = kind;
  l.l_whence = libc::SEEK_SET as libc::c_short;
  l
}

pub fn log_file() -> PathBuf {
  state_dir().join("lodka.log")
}

pub fn console_file() -> PathBuf {
  state_dir().join("console.log")
}

/// Removes what the last VM left behind: its address, its state and, unless kept, the Docker
/// socket. Called with the VM's lock held; the pid file stays, as the lock is on the file, not
/// on its name.
pub fn clear_state(keep_sock: bool) {
  let files =
    [ip_file(), state_file(), shares_file(), folders_file(), rosetta_file(), refused_file()];
  for x in files.into_iter().chain((!keep_sock).then(docker_sock)) {
    let _ = fs::remove_file(x);
  }
}

/// The running VM's state, a word, as `lodka status` shows it: `up` once dockerd answers in the
/// guest, `asleep` while the VM sleeps; none while it boots.
pub fn state_file() -> PathBuf {
  state_dir().join("state")
}

pub const UP: &str = "up";
pub const ASLEEP: &str = "asleep";

/// Whether the running VM sleeps.
pub fn asleep() -> bool {
  fs::read_to_string(state_file()).is_ok_and(|x| x.trim() == ASLEEP)
}

/// What the running VM shares, as `lodka status` shows it: lodka.conf may have changed since.
pub fn shares_file() -> PathBuf {
  state_dir().join("shares")
}

/// The Mac folders the running VM shares, as it found them, each ended by a NUL, which no path
/// has: lodka.conf and links on the way may have changed since.
pub fn folders_file() -> PathBuf {
  state_dir().join("folders")
}

/// Whether the running VM has Rosetta, as `lodka status` shows it.
pub fn rosetta_file() -> PathBuf {
  state_dir().join("rosetta")
}

/// What `lodka status` says of Rosetta when the Mac has none: x86-64 images don't run then.
pub const NO_ROSETTA: &str = "not installed: softwareupdate --install-rosetta";

/// Why dockerd refused the daemon.json the running VM has, as `lodka start` and `lodka status`
/// say it: dockerd runs with lodka's defaults then.
pub fn refused_file() -> PathBuf {
  state_dir().join("refused")
}

/// The guest's address, written once its DHCP lease is known.
pub fn ip_file() -> PathBuf {
  state_dir().join("ip")
}

pub fn docker_sock() -> PathBuf {
  state_dir().join("docker.sock")
}

/// What the person chose in the terminal UI that its next run keeps (tui/choices.rs), beside
/// lodka.conf: the UI writes it, lodka.conf is the person's.
pub fn ui_file() -> PathBuf {
  config_dir().join("ui.conf")
}

/// The Mac's SSH agent that containers get: the `SSH_AUTH_SOCK` of the last `lodka start`, as its
/// bytes. The VM reads it at each connection to the agent, so it holds across a sleep, a wake
/// and a reboot, and a `lodka start` while the VM runs gives the VM that shell's agent.
pub fn agent_file() -> PathBuf {
  state_dir().join("agent")
}

/// The SSH agent `lodka start` saved, if any.
pub fn agent() -> Option<PathBuf> {
  read_agent(&agent_file())
}

/// Saves the SSH agent of `lodka start`'s shell, `SSH_AUTH_SOCK`, for the VM; none, or a path
/// that isn't absolute, leaves the VM none.
pub fn save_agent(sock: Option<OsString>) -> io::Result<()> {
  write_agent(&agent_file(), sock)
}

fn read_agent(path: &Path) -> Option<PathBuf> {
  let x = PathBuf::from(OsString::from_vec(fs::read(path).ok()?));
  x.is_absolute().then_some(x)
}

fn write_agent(path: &Path, sock: Option<OsString>) -> io::Result<()> {
  let Some(sock) = sock.map(PathBuf::from).filter(|x| x.is_absolute()) else {
    return match fs::remove_file(path) {
      Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
      _ => Ok(()),
    };
  };

  // Through a rename, from a file of this process's own: the VM reads it at any time, and two
  // `lodka start` may write it at once.
  let tmp = path.with_extension(format!("new{}", std::process::id()));
  fs::write(&tmp, sock.as_os_str().as_bytes())?;
  fs::rename(tmp, path)
}

pub fn disk_file() -> PathBuf {
  data_dir().join("data.img")
}

pub fn key_file() -> PathBuf {
  data_dir().join("id_ed25519")
}

/// The guest's kernel (`Image`) and root file system (`rootfs.img`): from $LODKA_GUEST, next
/// to an installed binary (../share/lodka), or in a checkout (target/<profile>/../../guest/out).
pub fn guest_dir() -> io::Result<PathBuf> {
  if let Some(x) = env::var_os("LODKA_GUEST") {
    return Ok(PathBuf::from(x));
  }

  let exe = env::current_exe()?.canonicalize()?;
  let bin = exe.parent().unwrap_or(Path::new("/"));
  [bin.join("../share/lodka"), bin.join("../../guest/out")]
    .into_iter()
    .find(|x| x.join("Image").exists() && x.join("rootfs.img").exists())
    .ok_or_else(|| {
      bad("no guest files (Image, rootfs.img): build them with make images or set LODKA_GUEST")
    })
}

// MARK: Settings

/// How `lodka start` gives the VM lodka.conf's text, which the VM saves once it holds the lock.
pub const SETTINGS_VAR: &str = "LODKA_SETTINGS";
/// How `lodka start` gives the VM the files for the guest it read (dockerd.rs), packed.
pub const FILES_VAR: &str = "LODKA_FILES";
/// The files a VM ran with, packed, which it keeps through a reboot when it can't read them again.
pub const OLD_FILES_VAR: &str = "LODKA_OLD_FILES";
/// The sizes lodka.conf can have, which `lodka start` sets and `lodka delete` drops.
pub const SIZES: [&str; 3] = ["cpus", "memory", "disk"];
/// The comments of a lodka.conf saved by lodka 0.1 and 0.2, which wrote every setting, defaults
/// too; the first is its first line.
const OLD: [&str; 3] = [
  "# lodka's VM; memory and disk in GiB",
  "# Mac folders in the VM: share = PATH or PATH:ro, a line each, or share = none",
  "# x86-64 images through Rosetta, when the Mac has it: true or false",
];

#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
  pub cpus: u32,
  /// GiB
  pub memory: u32,
  /// GiB, the most the data disk grows to; it takes only what the guest writes.
  pub disk: u32,
  /// The Mac folders in the VM, exactly these; none for `share = none`.
  pub shares: Vec<Share>,
  /// x86-64 images run through Rosetta, when the Mac has it.
  pub rosetta: bool,
  /// How long the VM idles before it sleeps; None: never.
  pub sleep: Option<Duration>,
  /// dockerd's own traffic through the Mac's proxy (proxy.rs).
  pub proxy: bool,
}

impl Default for Settings {
  /// 2 CPUs and 4 GiB: enough for a developer's containers, and all a runaway one takes from the
  /// Mac; a big build gets more with `--cpus` and `--memory`. The home and the temp folders,
  /// Rosetta. Sleep after a minute idle: a wake takes about a second.
  fn default() -> Settings {
    let (sleep, shares) = (Some(Duration::from_secs(60)), Share::defaults());
    Settings { cpus: 2, memory: 4, disk: 64, shares, rosetta: true, sleep, proxy: true }
  }
}

impl Settings {
  /// The settings lodka.conf has, defaults for the rest.
  pub fn load() -> io::Result<Settings> {
    Settings::parse(&conf()?)
  }

  pub fn parse(text: &str) -> io::Result<Settings> {
    let mut s = Settings::default();
    let mut shares = Vec::new();
    for line in text.lines().map(str::trim).filter(|x| !x.is_empty() && !x.starts_with('#')) {
      let (key, value) = line.split_once('=').ok_or_else(|| bad(format!("lodka.conf: {line}")))?;
      let value = value.trim();
      let number = || match value.parse() {
        Ok(0) | Err(_) => Err(bad(format!("lodka.conf: not a positive number: {line}"))),
        Ok(x) => Ok(x),
      };

      match key.trim() {
        "cpus" => s.cpus = number()?,
        "memory" => s.memory = number()?,
        "disk" => s.disk = number()?,
        "share" => shares.push(value),
        "rosetta" => {
          s.rosetta = match value {
            "true" => true,
            "false" => false,
            _ => return Err(bad(format!("lodka.conf: true or false: {line}"))),
          }
        }
        "proxy" => {
          s.proxy = match value {
            "true" => true,
            "false" => false,
            _ => return Err(bad(format!("lodka.conf: true or false: {line}"))),
          }
        }
        "sleep" => {
          let why = || bad(format!("lodka.conf: a time as 30s, 5m or 1h, or off: {line}"));
          s.sleep = sleep(value).ok_or_else(why)?;
        }
        x => return Err(bad(format!("lodka.conf: unknown setting {x}"))),
      }
    }

    // No share line: the defaults.
    if !shares.is_empty() {
      s.shares = share::parse(&shares)?;
    }

    Ok(s)
  }

  /// As `lodka start` and `lodka delete` say them.
  pub fn sizes(&self) -> String {
    format!("{} CPUs, {} GiB memory, {} GiB disk", self.cpus, self.memory, self.disk)
  }
}

/// `sleep`'s value: `off`, or seconds, minutes or hours, `30s`, `5m`, `1h`.
fn sleep(value: &str) -> Option<Option<Duration>> {
  if value == "off" {
    return Some(None);
  }

  let unit = match value.chars().last()? {
    's' => 1,
    'm' => 60,
    'h' => 3600,
    _ => return None,
  };

  let n: u64 = value[..value.len() - 1].parse().ok().filter(|x| *x > 0)?;
  Some(Some(Duration::from_secs(n.checked_mul(unit)?)))
}

pub fn conf_file() -> PathBuf {
  config_dir().join("lodka.conf")
}

/// lodka.conf's text: what the user chose, by hand or with `lodka start`'s flags, so a default
/// changed by a new lodka reaches them; empty with no file. One saved by lodka 0.1 or 0.2 comes
/// without the defaults it wrote (`migrate`).
pub fn conf() -> io::Result<String> {
  match fs::read_to_string(conf_file()) {
    Ok(x) => Ok(migrate(&x)),
    Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(String::new()),
    Err(e) => Err(e),
  }
}

/// Saves lodka.conf's text when it differs from the file's, whole: a reader never sees half the
/// file. Never makes one to hold nothing.
pub fn save_conf(text: &str) -> io::Result<()> {
  save(&conf_file(), text)
}

fn save(path: &Path, text: &str) -> io::Result<()> {
  match fs::read_to_string(path) {
    Ok(x) if x == text => return Ok(()),
    Err(e) if e.kind() == io::ErrorKind::NotFound && text.is_empty() => return Ok(()),
    _ => {}
  }

  mkdir(path.parent().unwrap_or(Path::new("/")))?;
  let tmp = path.with_extension("conf.new");
  fs::write(&tmp, text)?;
  fs::rename(tmp, path)
}

/// The text with the sizes `lodka start` was given, the rest as it is.
pub fn with_sizes(text: &str, sizes: [Option<u32>; 3]) -> String {
  let given = SIZES.into_iter().zip(sizes).filter_map(|(name, x)| Some((name, x?)));
  given.fold(text.into(), |text, (name, x)| set(&text, name, x))
}

/// A `key = value` line's key and value; None for a comment or a blank line.
pub fn entry(line: &str) -> Option<(&str, &str)> {
  let line = line.trim();
  if line.starts_with('#') {
    return None;
  }

  line.split_once('=').map(|(k, v)| (k.trim(), v.trim()))
}

fn key(line: &str) -> Option<&str> {
  entry(line).map(|x| x.0)
}

/// The text with `key = value` in place of the key's first line and without its others, or at
/// the end when it has none.
fn set(text: &str, name: &str, value: u32) -> String {
  let mut out = String::new();
  let mut done = false;
  for line in text.lines() {
    if key(line) != Some(name) {
      out += &format!("{line}\n");
    } else if !done {
      out += &format!("{name} = {value}\n");
      done = true;
    }
  }

  if !done {
    out += &format!("{name} = {value}\n");
  }

  out
}

/// The text without the lines of these keys; as it is when it has none.
pub fn without(text: &str, names: &[&str]) -> String {
  let named = |x: &&str| key(x).is_some_and(|x| names.contains(&x));
  if !text.lines().any(|x| named(&x)) {
    return text.into();
  }

  text.lines().filter(|x| !named(x)).map(|x| format!("{x}\n")).collect()
}

/// A lodka.conf saved by lodka 0.1 or 0.2, known by its first line, without what they wrote
/// whatever the user chose: the comments, `rosetta = true`, and `share = ~` alone. The sizes
/// stay: a default saved can't be told from a choice, and shrinking a VM is the worse mistake.
fn migrate(text: &str) -> String {
  if text.lines().next() != Some(OLD[0]) {
    return text.into();
  }

  let shares: Vec<_> = text.lines().filter_map(entry).filter(|x| x.0 == "share").collect();
  let only_home = shares == [("share", "~")];
  // The last `rosetta` line counts.
  let rosetta = text.lines().rev().filter_map(entry).find(|x| x.0 == "rosetta");
  let rosetta_on = rosetta == Some(("rosetta", "true"));
  let keep = text.lines().filter(|x| match entry(x) {
    _ if OLD.contains(&x.trim()) => false,
    Some(("rosetta", _)) => !rosetta_on,
    Some(("share", _)) => !only_home,
    _ => true,
  });
  keep.map(|x| format!("{x}\n")).collect()
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn xdg_base() {
    let home = Path::new("/Users/me");
    assert_eq!(base(None, home, ".config"), Path::new("/Users/me/.config"));
    assert_eq!(base(Some("".into()), home, ".config"), Path::new("/Users/me/.config"));
    assert_eq!(base(Some("rel".into()), home, ".config"), Path::new("/Users/me/.config"));
    assert_eq!(base(Some("/x".into()), home, ".config"), Path::new("/x"));
  }

  #[test]
  fn settings() {
    let s = Settings::parse("").unwrap();
    assert_eq!((s.cpus, s.memory, s.disk), (2, 4, 64));
    assert_eq!(s.sizes(), "2 CPUs, 4 GiB memory, 64 GiB disk");

    let s = Settings::parse("# c\ncpus = 3\n\nmemory=6\n").unwrap();
    assert_eq!((s.cpus, s.memory, s.disk), (3, 6, 64));
    assert_eq!(s.shares, Share::defaults());
    let wrong = ["cpus", "cpus = 0", "cpus = x", "swap = 1", "share =", "share = none\nshare = ~"];
    for x in wrong.into_iter().chain(["rosetta = 1", "rosetta = off", "rosetta ="]) {
      assert!(Settings::parse(x).is_err(), "{x}");
    }

    let sleep = |x: &str| Settings::parse(&format!("sleep = {x}")).map(|s| s.sleep);
    assert_eq!(Settings::parse("").unwrap().sleep, Some(Duration::from_secs(60)));
    for (x, secs) in [("30s", Some(30)), ("5m", Some(300)), ("1h", Some(3600)), ("off", None)] {
      assert_eq!(sleep(x).unwrap(), secs.map(Duration::from_secs), "{x}");
    }

    for x in ["", "5", "0s", "-1m", "1.5m", "5 m", "m", "1d", "on", "99999999999999999999h"] {
      assert!(sleep(x).is_err(), "{x}");
    }

    let s = Settings::parse("share = ~/Code\nshare = /Volumes/a b:ro\n").unwrap();
    let ro = |path: &str| Share { path: path.into(), ro: true };
    assert_eq!(s.shares, [Share { path: "~/Code".into(), ro: false }, ro("/Volumes/a b")]);
    assert!(Settings::parse("share = none").unwrap().shares.is_empty());
    assert!(s.rosetta && !Settings::parse("rosetta = false").unwrap().rosetta);
    assert!(s.proxy && !Settings::parse("proxy = false").unwrap().proxy);
    assert!(Settings::parse("proxy = off").is_err());
  }

  #[test]
  fn conf_lines() {
    // No flag, the text as it is; a flag sets its line, keeping the rest as written.
    let text = "# mine\nshare = ~/Code\n cpus=3 \ncpus = 5\nrosetta = false";
    for (name, value, want) in [
      ("memory", 8, "# mine\nshare = ~/Code\n cpus=3 \ncpus = 5\nrosetta = false\nmemory = 8\n"),
      ("cpus", 6, "# mine\nshare = ~/Code\ncpus = 6\nrosetta = false\n"),
    ] {
      assert_eq!(set(text, name, value), want, "{name}");
    }

    assert_eq!(set("", "disk", 100), "disk = 100\n");
    assert_eq!(with_sizes(text, [None; 3]), text);
    assert_eq!(with_sizes("", [Some(3), None, Some(9)]), "cpus = 3\ndisk = 9\n");
    assert_eq!(set("# cpus = 1\n", "cpus", 2), "# cpus = 1\ncpus = 2\n");
    assert_eq!(without(text, &SIZES), "# mine\nshare = ~/Code\nrosetta = false\n");
    assert_eq!(without("cpus = 1\nmemory = 2\ndisk = 3\n", &SIZES), "");
    assert_eq!(without("share = ~", &SIZES), "share = ~");
  }

  #[test]
  fn saves_the_agent_of_lodka_start() {
    let dir = env::temp_dir().join(format!("lodka-agent-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("agent");
    let odd = "/Users/me/Library/Group Containers/2BUA8C4S2C.com.1password/t/agent.sock\nж";
    for x in ["/private/tmp/com.apple.launchd.x/Listeners", odd] {
      write_agent(&path, Some(x.into())).unwrap();
      assert_eq!(read_agent(&path), Some(PathBuf::from(x)));
    }

    // None, or one ssh would find from the folder it runs in: the VM gets none.
    for x in [None, Some(""), Some("agent.sock")] {
      write_agent(&path, Some("/x".into())).unwrap();
      write_agent(&path, x.map(OsString::from)).unwrap();
      assert!(!path.exists() && read_agent(&path).is_none(), "{x:?}");
    }

    write_agent(&path, None).unwrap();
    fs::remove_dir_all(&dir).unwrap();
  }

  #[test]
  fn saves_only_a_change() {
    let dir = env::temp_dir().join(format!("lodka-conf-{}", std::process::id()));
    let path = dir.join("lodka.conf");
    save(&path, "").unwrap();
    assert!(!dir.exists());

    save(&path, "cpus = 3\n").unwrap();
    let t0 = fs::metadata(&path).unwrap().modified().unwrap();
    save(&path, "cpus = 3\n").unwrap();
    assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), t0);

    save(&path, "").unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "");
    fs::remove_dir_all(&dir).unwrap();
  }

  #[test]
  fn migrates_what_lodka_0_2_saved() {
    let v02 = |sizes: &str, shares: &str, rosetta: &str| {
      format!("{}\n{sizes}{}\n{shares}{rosetta}", OLD[0], OLD[1])
    };
    let rosetta = format!("{}\nrosetta = true\n", OLD[2]);
    for (old, want) in [
      // 0.1's defaults on a 10-CPU Mac: the sizes stay.
      (
        v02("cpus = 10\nmemory = 8\ndisk = 64\n", "share = ~\n", &rosetta),
        "cpus = 10\nmemory = 8\ndisk = 64\n",
      ),
      // 0.1's, with no rosetta line.
      (
        v02("cpus = 8\nmemory = 8\ndisk = 64\n", "share = ~\n", ""),
        "cpus = 8\nmemory = 8\ndisk = 64\n",
      ),
      // Shares and Rosetta chosen: kept.
      (
        v02(
          "cpus = 2\nmemory = 4\ndisk = 64\n",
          "share = ~\nshare = ~/.config/gh:ro\n",
          &format!("{}\nrosetta = false\n", OLD[2]),
        ),
        "cpus = 2\nmemory = 4\ndisk = 64\nshare = ~\nshare = ~/.config/gh:ro\nrosetta = false\n",
      ),
      (
        v02("cpus = 2\nmemory = 4\ndisk = 64\n", "share = none\n", &rosetta),
        "cpus = 2\nmemory = 4\ndisk = 64\nshare = none\n",
      ),
      (
        v02("cpus = 2\nmemory = 4\ndisk = 64\n", "share = ~/Code\n", &rosetta),
        "cpus = 2\nmemory = 4\ndisk = 64\nshare = ~/Code\n",
      ),
      // Two rosetta lines, the last counting: gone when it's on, kept when it's off.
      (
        v02("cpus = 2\nmemory = 4\ndisk = 64\n", "", "rosetta = false\nrosetta = true\n"),
        "cpus = 2\nmemory = 4\ndisk = 64\n",
      ),
      (
        v02("cpus = 2\nmemory = 4\ndisk = 64\n", "", "rosetta = true\nrosetta = false\n"),
        "cpus = 2\nmemory = 4\ndisk = 64\nrosetta = true\nrosetta = false\n",
      ),
      // A comment of the user's and a read-only home: kept.
      (
        v02("cpus = 2\n# mine\nmemory = 4\ndisk = 64\n", "share = ~:ro\n", &rosetta),
        "cpus = 2\n# mine\nmemory = 4\ndisk = 64\nshare = ~:ro\n",
      ),
    ] {
      assert_eq!(migrate(&old), want, "{old}");
      assert_eq!(migrate(want), want, "{want}");
    }

    // Written by hand: as it is, though it says what lodka 0.2 did.
    let mine = "cpus = 10\nshare = ~\n# x86-64 images through Rosetta, when the Mac has it: true or false\nrosetta = true\n";
    assert_eq!(migrate(mine), mine);
  }
}
