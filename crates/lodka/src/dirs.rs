// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! lodka's folders, by the XDG Base Directory spec, the files in them, and the VM's settings.

use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::{env, fmt, fs, io};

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

/// Removes what the last VM left behind: its address and the Docker socket. Called with the
/// VM's lock held; the pid file stays, as the lock is on the file, not on its name.
pub fn clear_state() {
  for x in [ip_file(), docker_sock(), shares_file(), folders_file(), rosetta_file()] {
    let _ = fs::remove_file(x);
  }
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

/// The guest's address, written once its DHCP lease is known.
pub fn ip_file() -> PathBuf {
  state_dir().join("ip")
}

pub fn docker_sock() -> PathBuf {
  state_dir().join("docker.sock")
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

/// How `lodka start` gives the VM its settings, which the VM saves once it holds the lock.
pub const SETTINGS_VAR: &str = "LODKA_SETTINGS";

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
}

impl Default for Settings {
  /// 2 CPUs and 4 GiB: enough for a developer's containers, and all a runaway one takes from the
  /// Mac; a big build gets more with `--cpus` and `--memory`. The home and the temp folders,
  /// Rosetta.
  fn default() -> Settings {
    Settings { cpus: 2, memory: 4, disk: 64, shares: Share::defaults(), rosetta: true }
  }
}

impl Settings {
  fn path() -> PathBuf {
    config_dir().join("lodka.conf")
  }

  /// The saved settings, defaults for what is not saved.
  pub fn load() -> io::Result<Settings> {
    match fs::read_to_string(Settings::path()) {
      Ok(x) => Settings::parse(&x),
      Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Settings::default()),
      Err(e) => Err(e),
    }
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
        x => return Err(bad(format!("lodka.conf: unknown setting {x}"))),
      }
    }

    // No share line: the defaults.
    if !shares.is_empty() {
      s.shares = share::parse(&shares)?;
    }

    Ok(s)
  }

  /// Saves them whole: a reader never sees half the file.
  pub fn save(&self) -> io::Result<()> {
    mkdir(&config_dir())?;
    let tmp = Settings::path().with_extension("conf.new");
    fs::write(&tmp, self.to_string())?;
    fs::rename(tmp, Settings::path())
  }
}

impl fmt::Display for Settings {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    writeln!(f, "# lodka's VM; memory and disk in GiB")?;
    writeln!(f, "cpus = {}\nmemory = {}\ndisk = {}", self.cpus, self.memory, self.disk)?;
    writeln!(f, "# Mac folders in the VM: share = PATH or PATH:ro, a line each, or share = none")?;
    if self.shares.is_empty() {
      writeln!(f, "share = none")?;
    }

    for x in &self.shares {
      writeln!(f, "share = {x}")?;
    }

    writeln!(f, "# x86-64 images through Rosetta, when the Mac has it: true or false")?;
    writeln!(f, "rosetta = {}", self.rosetta)
  }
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

    let s = Settings::parse("# c\ncpus = 3\n\nmemory=6\n").unwrap();
    assert_eq!((s.cpus, s.memory, s.disk), (3, 6, 64));
    assert_eq!(s.shares, Share::defaults());
    let wrong = ["cpus", "cpus = 0", "cpus = x", "swap = 1", "share =", "share = none\nshare = ~"];
    for x in wrong.into_iter().chain(["rosetta = 1", "rosetta = off", "rosetta ="]) {
      assert!(Settings::parse(x).is_err(), "{x}");
    }

    let s = Settings::parse("share = ~/Code\nshare = /Volumes/a b:ro\n").unwrap();
    let ro = |path: &str| Share { path: path.into(), ro: true };
    assert_eq!(s.shares, [Share { path: "~/Code".into(), ro: false }, ro("/Volumes/a b")]);
    assert!(Settings::parse("share = none").unwrap().shares.is_empty());
    assert!(s.rosetta && !Settings::parse("rosetta = false").unwrap().rosetta);

    for (shares, rosetta) in [(vec![], false), (vec![Share::home(), ro("~/.config")], true)] {
      let s = Settings { cpus: 2, memory: 6, disk: 20, shares, rosetta };
      assert_eq!(Settings::parse(&s.to_string()).unwrap(), s);
    }
  }
}
