// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! The commands a person runs: start, stop, status, ssh, delete. The VM runs in its own process
//! (`lodka _vm`), which holds a lock on its pid file as long as it runs.

use std::fs::{self, File, OpenOptions};
use std::io::{self, IsTerminal, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use std::{env, thread};

use lodka_proto::POWEROFF_WAIT;
use lodka_vmm::fs::Class;

use crate::dirs::{self, GIB, NO_ROSETTA, Settings, mkdir, running};
use crate::share::{Device, Folder};
use crate::{bad, context, share, ui};

const START_WAIT: Duration = Duration::from_secs(120);
/// How long `stop` waits for the VM: the guest's power off, which waits for the containers' stop
/// timeouts, then the VM's own end.
const STOP_WAIT: Duration = Duration::from_secs(POWEROFF_WAIT.as_secs() + 10);
/// How long a stop goes before `lodka stop` says what it waits for.
const STOP_NOTE: Duration = Duration::from_secs(2);
/// How long `ssh` waits for the guest's address: DHCP gives it a moment after Docker is up.
const ADDR_WAIT: Duration = Duration::from_secs(10);

pub fn start(cpus: Option<u32>, memory: Option<u32>, disk: Option<u32>) -> io::Result<()> {
  // The flags set their lines in lodka.conf, which keeps the rest as the user wrote it.
  let old = dirs::conf()?;
  let conf = dirs::with_sizes(&old, [cpus, memory, disk]);
  let s = Settings::parse(&conf)?;
  if running().is_some() {
    if s != Settings::parse(&old)? {
      return Err(bad("lodka is running: lodka stop first to change its sizes"));
    }

    ui::ok("lodka is running already");
    point_docker(&dirs::docker_sock());
    return Ok(());
  }

  dirs::guest_dir()?;
  share::devices(&s.shares, &share::home()?)?;
  println!("⛵ Starting {}: {}", ui::bold("lodka"), s.sizes());
  launch(Some(&conf))?;
  point_docker(&dirs::docker_sock());
  Ok(())
}

/// Starts the VM's process and waits for its Docker: lodka's VM with lodka.conf's text as
/// `start` makes it, or a box, which takes its settings itself.
pub fn launch(conf: Option<&str>) -> io::Result<()> {
  mkdir(&dirs::state_dir())?;
  let exe = signed()?;
  let log = File::create(dirs::log_file())?;
  let mut child = Command::new(exe);
  child.arg("_vm");
  if let Some(x) = conf {
    child.env(dirs::SETTINGS_VAR, x);
  }

  if let Some(x) = dirs::boxed() {
    child.env(dirs::BOX_VAR, x);
  }

  child.stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log);
  // SAFETY: setsid is async-signal-safe; the VM leaves the terminal's session, so closing the
  // terminal doesn't stop it.
  unsafe {
    child.pre_exec(|| {
      libc::setsid();
      Ok(())
    })
  };

  let mut child = child.spawn()?;

  let t0 = Instant::now();
  while t0.elapsed() < START_WAIT {
    if let Some(st) = child.try_wait()? {
      let log = fs::read_to_string(dirs::log_file()).unwrap_or_default();
      let tail: Vec<&str> = log.lines().rev().take(10).collect();
      let tail: Vec<&str> = tail.into_iter().rev().collect();
      return Err(bad(format!("the VM stopped ({st}):\n{}", tail.join("\n"))));
    }

    if docker_ping() {
      ui::ok(format!("Running in {:.1}s", t0.elapsed().as_secs_f32()));
      return Ok(());
    }

    thread::sleep(Duration::from_millis(100));
  }

  let log = dirs::log_file();
  Err(bad(format!("Docker did not answer in {}s; see {}", START_WAIT.as_secs(), log.display())))
}

/// Makes lodka Docker's current context and says what in this shell still sends Docker elsewhere.
fn point_docker(sock: &Path) {
  if let Err(e) = context::add(sock) {
    ui::warn(format!("the Docker context: {e}; use the socket instead:"));
    println!("  {}", ui::cmd(format!("export DOCKER_HOST=unix://{}", sock.display())));
    return;
  }

  match context::make_current() {
    Ok(()) => ui::ok(format!("Docker context set to {}", ui::bold(context::NAME))),
    Err(e) if e.kind() == io::ErrorKind::NotFound => {
      ui::warn("no Docker CLI to talk to the VM: brew install docker");
    }
    Err(e) => ui::warn(e),
  }

  if let Some(x) = context::overridden(sock) {
    ui::warn(format!("{x} in this shell sends Docker elsewhere: unset {x}"));
  }
}

/// Asks the guest to power off; `force` kills the VM, which leaves its address and Docker socket
/// for the next start to remove.
pub fn stop(force: bool) -> io::Result<()> {
  let Some(pid) = running() else {
    ui::note(format!(
      "{} is not running",
      if dirs::boxed().is_some() { "The box" } else { "lodka" }
    ));
    return Ok(());
  };

  let sig = if force { libc::SIGKILL } else { libc::SIGTERM };
  // SAFETY: a signal to the VM's process, whose lock proves it is ours and alive.
  if unsafe { libc::kill(pid, sig) } != 0 {
    return Err(io::Error::last_os_error());
  }

  // A second stop, or `lodka delete`, waits for the first: the VM ignores its SIGTERM.
  let t0 = Instant::now();
  let mut told = force;
  while running().is_some() {
    if !told && t0.elapsed() > STOP_NOTE {
      ui::note(format!("Waiting for the containers to stop; {} --force kills the VM", cmd("stop")));
      told = true;
    }

    if t0.elapsed() > STOP_WAIT {
      let wait = STOP_WAIT.as_secs();
      let force = cmd("stop");
      return Err(bad(format!("the VM did not stop in {wait}s: {force} --force kills it")));
    }

    thread::sleep(Duration::from_millis(50));
  }

  ui::ok(format!("Stopped in {:.1}s", t0.elapsed().as_secs_f32()));
  Ok(())
}

/// lodka's command for this VM: `lodka box stop` for a box.
fn cmd(name: &str) -> String {
  match dirs::boxed() {
    Some(_) => format!("lodka box {name}"),
    None => format!("lodka {name}"),
  }
}

/// The VM's state and settings, a field a line, then the boxes'.
pub fn status() -> io::Result<()> {
  vm_status()?;
  boxes();
  Ok(())
}

/// Each box: its state and repository, by its name.
fn boxes() {
  let Ok(list) = fs::read_dir(dirs::boxes_dir()) else { return };
  let mut rows: Vec<(String, String)> = list
    .flatten()
    .map(|x| {
      let dir = x.path();
      let repo = fs::read_to_string(dir.join("repo")).unwrap_or_default();
      let state = match dirs::running_at(&dir.join("lodka.pid")) {
        Some(_) => ui::green("running"),
        None => ui::dim("stopped"),
      };

      let home = env::var("HOME").unwrap_or_default();
      let repo = match repo.strip_prefix(&home) {
        Some(rest) if !home.is_empty() && rest.starts_with('/') => format!("~{rest}"),
        _ => repo,
      };

      (x.file_name().to_string_lossy().into_owned(), format!("{state} {repo}"))
    })
    .collect();
  rows.sort();
  for (name, what) in rows {
    println!("  {} {name} {what}", ui::dim(format!("{:<8}", "box")));
  }
}

/// The VM's state and settings; the shares as the running VM has them, saved when it started.
fn vm_status() -> io::Result<()> {
  let s = Settings::load()?;
  let field = |name: &str, value: &str| println!("  {} {value}", ui::dim(format!("{name:<8}")));
  let pid = running();
  match pid {
    Some(pid) => {
      let up = fs::metadata(dirs::pid_file()).and_then(|x| x.modified()).ok();
      let up = up.and_then(|x| x.elapsed().ok()).map(|x| format!(", up {}", ui::span(x)));
      let pid = ui::dim(format!("pid {pid}{}", up.unwrap_or_default()));
      println!("{} {} {pid}", ui::green("●"), ui::bold("running"));
    }
    None => println!("{} {}", ui::dim("○"), ui::bold("stopped")),
  }

  let used = fs::metadata(dirs::disk_file()).map(|x| x.blocks() * 512).unwrap_or(0) as f64;
  field("cpus", &s.cpus.to_string());
  field("memory", &format!("{} GiB", s.memory));
  field("disk", &format!("{} GiB, {:.1} GiB used", s.disk, used / GIB as f64));

  let home = share::home().unwrap_or_default();
  let shares = pid.and_then(|_| fs::read_to_string(dirs::shares_file()).ok());
  let shares = match shares {
    Some(x) => x.lines().map(String::from).collect(),
    None => share::describe(&s.shares, &home),
  };

  let home = home.to_string_lossy().into_owned();
  for line in shares {
    let x = line.strip_prefix("share: ").unwrap_or(&line);
    let x = match x.strip_prefix(home.as_str()) {
      Some(rest) if !home.is_empty() && (rest.is_empty() || rest.starts_with([',', '/'])) => {
        format!("~{rest}")
      }
      _ => x.to_string(),
    };

    field("share", &x);
  }

  let rosetta = pid.and_then(|_| fs::read_to_string(dirs::rosetta_file()).ok());
  let rosetta = match rosetta {
    Some(x) => x.trim().to_string(),
    None if !s.rosetta => "off".into(),
    None if lodka_vmm::rosetta::installed() => "on".into(),
    None => NO_ROSETTA.into(),
  };

  match rosetta.as_str() {
    "on" => field("rosetta", &rosetta),
    "off" => field("rosetta", &ui::dim(rosetta)),
    _ => field("rosetta", &ui::yellow(rosetta)),
  }

  if pid.is_none() {
    return Ok(());
  }

  let sock = dirs::docker_sock();
  let ip = fs::read_to_string(dirs::ip_file()).unwrap_or_else(|_| "not known yet".into());
  field("docker", &if docker_ping() { ui::green("up") } else { ui::yellow("not up yet") });
  field("socket", &format!("unix://{}", sock.display()));
  field("address", ip.trim());
  match context::current() {
    Some(x) if x == context::NAME => field("context", &format!("{x}, current")),
    Some(x) => {
      let fix = format!("{x}, not {}: docker context use {}", context::NAME, context::NAME);
      field("context", &ui::yellow(fix));
    }
    None => field("context", &ui::yellow("no Docker CLI: brew install docker")),
  }

  if let Some(x) = context::overridden(&sock) {
    ui::warn(format!("{x} in this shell sends Docker elsewhere: unset {x}"));
  }

  Ok(())
}

/// A login shell in the VM, or a command in one; in the Mac's current folder when the VM has it.
pub fn ssh(cmd: &[String]) -> io::Result<()> {
  if running().is_none() {
    return Err(bad("lodka is not running: lodka start"));
  }

  let dir = env::current_dir().ok().and_then(|x| in_vm(&x));

  let t0 = Instant::now();
  let ip = loop {
    match fs::read_to_string(dirs::ip_file()) {
      Ok(x) => break x,
      Err(_) if t0.elapsed() < ADDR_WAIT => thread::sleep(Duration::from_millis(100)),
      Err(_) => return Err(bad("the VM has no address on the network")),
    }
  };

  let mut c = Command::new("ssh");
  c.arg("-i").arg(dirs::key_file());
  for x in [
    "StrictHostKeyChecking=no",
    "UserKnownHostsFile=/dev/null",
    "LogLevel=ERROR",
    "IdentitiesOnly=yes",
    "AddKeysToAgent=no",
  ] {
    c.args(["-o", x]);
  }

  if cmd.is_empty() {
    c.arg("-t");
  }

  c.arg(format!("root@{}", ip.trim())).arg("--").arg(remote(dir.as_deref(), cmd));
  Err(c.exec())
}

/// The Mac's folder `dir` when the VM has it at the same path: in a folder the running VM shares,
/// and neither hidden there nor only walked through to a rule. One gone since leaves the shell in
/// its home.
fn in_vm(dir: &Path) -> Option<String> {
  let home = share::home().ok()?;
  let folders = fs::read_to_string(dirs::folders_file()).ok()?;
  let folders: Vec<PathBuf> = folders.split_terminator('\0').map(PathBuf::from).collect();
  if !visible(&folders, &home, dir) {
    return None;
  }

  dir.to_str().map(String::from)
}

/// Whether the guest sees `dir` in one of the shared `folders`: a folder inside another is a rule
/// of it, which shows it whatever the outer one hides, as a folder of its own does.
fn visible(folders: &[PathBuf], home: &Path, dir: &Path) -> bool {
  folders.iter().any(|x| {
    let dev = Device { root: Folder { path: x.clone(), ro: false }, inner: Vec::new() };
    let class = dir.strip_prefix(x).map(|rel| dev.rules(home).path(rel.as_os_str().as_bytes()));
    matches!(class.map(|x| x.class), Ok(Class::Rw | Class::Ro))
  })
}

/// What ssh runs in the guest: a login shell, as `limactl shell` starts one, so the profile and
/// its aliases count for a command too (ssh joins its words with spaces); in `dir` if it's there.
fn remote(dir: Option<&str>, cmd: &[String]) -> String {
  let cd = dir.map(|x| format!("cd -- {} 2>/dev/null; ", quote(x))).unwrap_or_default();
  let run = if cmd.is_empty() { String::new() } else { format!(" -c {}", quote(&cmd.join(" "))) };
  format!(r#"{cd}exec "$SHELL" -l{run}"#)
}

/// A word for sh, in single quotes, which keep everything but a quote: that as '\''.
fn quote(s: &str) -> String {
  format!("'{}'", s.replace('\'', r"'\''"))
}

pub fn delete(force: bool) -> io::Result<()> {
  if !force {
    if !io::stdin().is_terminal() {
      return Err(bad("delete: this deletes all images, containers and volumes; add --force"));
    }

    let ask = "Delete the VM's disk with all images, containers and volumes, and its sizes?";
    print!("{} {} [y/N] ", ui::yellow("?"), ui::bold(ask));
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    if !matches!(line.trim(), "y" | "Y" | "yes") {
      ui::note("Nothing deleted");
      return Ok(());
    }
  }

  if running().is_some() {
    stop(false)?;
  }

  // Under the disk's lock, opened as the VM opens it, so one that makes the disk now waits;
  // removed last, after the key. Only lodka's files: the folder may be the state's too.
  mkdir(&dirs::data_dir())?;
  let path = dirs::disk_file();
  let had = path.exists();
  let disk = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&path)?;
  if !dirs::lock_disk(&disk)? {
    return Err(bad("delete: a VM uses the disk"));
  }

  // The sizes go while the disk is there: a VM starting now finds it locked, and one that makes
  // a new disk saves its own after. They come back if the disk stays.
  let old = dirs::conf()?;
  let conf = dirs::without(&old, &dirs::SIZES);
  dirs::save_conf(&conf)?;
  let key = dirs::key_file();
  for x in [key.with_extension("pub"), key, path] {
    match fs::remove_file(x) {
      Err(e) if e.kind() != io::ErrorKind::NotFound => {
        dirs::save_conf(&old)?;
        return Err(e);
      }
      _ => {}
    }
  }

  if had {
    ui::ok("Deleted the VM's disk");
  } else {
    ui::note("No VM to delete");
  }

  // Last, so a lodka.conf that doesn't parse fails the delete only once the disk is gone.
  ui::note(format!("The next start: {}", Settings::parse(&conf)?.sizes()));
  Ok(())
}

// MARK: Helpers

const ENTITLEMENTS: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>com.apple.security.hypervisor</key><true/>
<key>com.apple.security.virtualization</key><true/>
</dict></plist>
"#;

/// The VM's process needs Hypervisor.framework (the hypervisor entitlement) and a vmnet
/// network without root (the virtualization one): lodka signs itself ad hoc with both the first
/// time, a copy signed and then renamed over the binary. Returns the binary's path.
fn signed() -> io::Result<PathBuf> {
  let exe = std::env::current_exe()?.canonicalize()?;
  let out =
    Command::new("codesign").args(["-d", "--entitlements", "-", "--xml"]).arg(&exe).output()?;
  let have = String::from_utf8_lossy(&out.stdout);
  if have.contains("com.apple.security.hypervisor")
    && have.contains("com.apple.security.virtualization")
  {
    return Ok(exe);
  }

  let plist = dirs::state_dir().join("entitlements.plist");
  fs::write(&plist, ENTITLEMENTS)?;
  let copy = exe.with_extension(format!("signing{}", std::process::id()));
  fs::copy(&exe, &copy)?;
  // Its "replacing existing signature" line only when it fails.
  let out = Command::new("codesign")
    .args(["--force", "--sign", "-", "--entitlements"])
    .arg(&plist)
    .arg(&copy)
    .output()?;
  let _ = fs::remove_file(&plist);
  if !out.status.success() {
    let _ = fs::remove_file(&copy);
    let err = String::from_utf8_lossy(&out.stderr);
    return Err(bad(format!("codesign {}: {}", exe.display(), err.trim())));
  }

  fs::rename(&copy, &exe)?;
  ui::ok("Signed lodka for Hypervisor.framework and vmnet, once per install");
  Ok(exe)
}

/// Whether Docker answers on its socket on the Mac.
fn docker_ping() -> bool {
  let ping = || -> io::Result<bool> {
    let mut s = UnixStream::connect(dirs::docker_sock())?;
    s.set_read_timeout(Some(Duration::from_secs(2)))?;
    s.write_all(b"GET /_ping HTTP/1.1\r\nHost: docker\r\nConnection: close\r\n\r\n")?;
    let mut rep = Vec::new();
    s.read_to_end(&mut rep)?;
    Ok(rep.starts_with(b"HTTP/1.1 200"))
  };

  ping().unwrap_or(false)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn stop_waits_for_the_containers() {
    // dockerd gets what systemd gives it on Linux; each waits longer than what it waits for.
    assert!(lodka_proto::DOCKERD_STOP_WAIT >= Duration::from_secs(90));
    assert!(POWEROFF_WAIT > lodka_proto::DOCKERD_STOP_WAIT && STOP_WAIT > POWEROFF_WAIT);
  }

  #[test]
  fn ssh_opens_only_in_folders_the_vm_has() {
    let home = Path::new("/Users/me");
    let folders = [home.into(), PathBuf::from("/Users/me/.config/gh")];
    for x in ["/Users/me", "/Users/me/Code/a b", "/Users/me/.config/gh", "/Users/me/Code/.git"] {
      assert!(visible(&folders, home, Path::new(x)), "{x}");
    }

    for x in [
      "/Users/me/Library/Caches",
      "/Users/me/.ssh",
      "/Users/me/.config",
      "/Users/me2",
      "/private/tmp",
      "/usr/bin",
      "/",
    ] {
      assert!(!visible(&folders, home, Path::new(x)), "{x}");
    }
  }

  #[test]
  fn ssh_quotes_for_sh() {
    let _lock = crate::tests::spawning();
    for x in ["plain", "it's", "a b", "Проекты", "$HOME `id` \\ \"q\" *", "two\nlines", ""] {
      let out = Command::new("/bin/sh").arg("-c").arg(format!("printf %s {}", quote(x))).output();
      assert_eq!(String::from_utf8(out.unwrap().stdout).unwrap(), x);
    }

    assert_eq!(remote(None, &[]), r#"exec "$SHELL" -l"#);
    let cmd = ["ls".to_string(), "-l".into()];
    let want = r#"cd -- '/Users/me/it'\''s' 2>/dev/null; exec "$SHELL" -l -c 'ls -l'"#;
    assert_eq!(remote(Some("/Users/me/it's"), &cmd), want);
  }

  /// Run by sh as sshd runs it: in the folder when it's there, else where the shell started.
  #[test]
  fn ssh_runs_in_the_folder() {
    let _lock = crate::tests::spawning();
    let tmp =
      env::temp_dir().canonicalize().unwrap().join(format!("lodka-ssh-{}", std::process::id()));
    let dir = tmp.join("it's a dir ж");
    fs::create_dir_all(&dir).unwrap();
    let pwd = |at: &Path| {
      let cmd = ["pwd".to_string()];
      let mut c = Command::new("/bin/sh");
      c.arg("-c").arg(remote(at.to_str(), &cmd)).current_dir(&tmp);
      let out = c.env("SHELL", "/bin/sh").env("HOME", &tmp).output().unwrap();
      String::from_utf8(out.stdout).unwrap()
    };

    assert_eq!(pwd(&dir), format!("{}\n", dir.display()));
    assert_eq!(pwd(&tmp.join("gone")), format!("{}\n", tmp.display()));
    fs::remove_dir_all(&tmp).unwrap();
  }
}
