// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! `lodka box`: a VM of its own for an agent, one per git repository, with no network card and
//! nothing of the Mac in it. The agent runs in a container there, on a clone of the repository
//! made from a git bundle; `lodka box fetch` brings its branches back as `box/*`. Its requests
//! go out through lodka's proxy (egress.rs), and to a model's API through the key gateway
//! (gateway.rs), which adds the user's key on the Mac.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use lodka_proto::{BOX_ADDR, KEYS_PORT, PROXY_PORT};

use crate::dirs::{self, Settings, mkdir, running};
use crate::gateway::{self, STAND_IN};
use crate::{bad, cli, ui};

/// The agent's container in the box.
const AGENT: &str = "agent";
/// The image it runs, named by a hash of the Dockerfile: a new lodka's makes a new one.
const DOCKERFILE: &str = include_str!("../box/Dockerfile");
/// Where the repository is in the container, and its user.
const WORK: &str = "/work";
const USER: &str = "node";

/// Runs `cmd` in the box's container, or a shell; starts the box, builds its image, makes its
/// container and clones the repository in as needed.
pub fn run(cmd: &[String]) -> io::Result<()> {
  let top = enter()?;
  let state = dirs::state_dir();
  mkdir(&state)?;
  fs::write(state.join("repo"), top.as_os_str().as_bytes())?;
  if running().is_none() {
    dirs::guest_dir()?;
    println!("⛵ Starting a box for {}", ui::bold(ui::tilde(&top)));
    cli::launch(None)?;
  }

  let image = image()?;
  container(&image)?;
  code(&top)?;
  Err(exec(cmd))
}

/// Brings the box's branches into the repository as `box/*`, from a bundle the box makes: no
/// hook or config of the box's reaches the Mac.
pub fn fetch() -> io::Result<()> {
  let top = enter()?;
  if running().is_none() {
    return Err(bad("the box is not running: lodka box starts it"));
  }

  // Only what the box made: the commit it was given is the Mac's.
  let base = fs::read_to_string(dirs::state_dir().join("base")).ok();
  let base = base.map(|x| x.trim().to_string());
  let base = base.filter(|x| in_box(&["cat-file", "-e", &format!("{x}^{{commit}}")]).is_ok());
  let tmp = dirs::state_dir().join("fetch.bundle");
  let mut c = docker();
  c.args(["exec", "-u", USER, "-w", WORK, AGENT, "git", "bundle", "create", "-", "--branches"]);
  if let Some(x) = &base {
    c.args(["--not", x]);
  }

  let out = c.stdout(File::create(&tmp)?).stderr(Stdio::piped()).output()?;
  if !out.status.success() {
    let _ = fs::remove_file(&tmp);
    let err = String::from_utf8_lossy(&out.stderr);
    if err.contains("empty bundle") {
      ui::note("No new commits in the box");
      return Ok(());
    }

    return Err(bad(format!("git bundle in the box: {}", err.trim())));
  }

  // Objects checked as they come, a bundle's too since git 2.46: the box is the agent's.
  let remote = remote(&top);
  let st = Command::new("git")
    .arg("-C")
    .arg(&top)
    .args(["-c", "transfer.fsckObjects=true", "fetch", "--no-tags", "--prune"])
    .arg(&tmp)
    .arg(format!("+refs/heads/*:refs/remotes/{remote}/*"))
    .status();
  let _ = fs::remove_file(&tmp);
  if !st?.success() {
    return Err(bad("git fetch from the box's bundle failed"));
  }

  if in_box(&["status", "--porcelain"]).is_ok_and(|x| !x.is_empty()) {
    ui::note("The box has changes not committed: only commits come back");
  }

  ui::ok(format!("The box's branches are {remote}/* here: git merge {remote}/<branch>"));
  Ok(())
}

/// Where a box's branches go: `box/*`, or `box-NAME/*` for a linked worktree, whose refs are
/// its main checkout's and another box's.
fn remote(top: &Path) -> String {
  let mut c = Command::new("git");
  c.arg("-C").arg(top).args([
    "rev-parse",
    "--path-format=absolute",
    "--git-dir",
    "--git-common-dir",
  ]);
  let dirs = output(c).unwrap_or_default();
  let mut it = dirs.lines();
  match it.next() == it.next() {
    true => "box".into(),
    false => format!("box-{}", dirs::boxed().unwrap_or_default()),
  }
}

/// git in the box's /work, as the agent's user.
fn in_box(args: &[&str]) -> io::Result<String> {
  let mut c = docker();
  c.args(["exec", "-u", USER, "-w", WORK, AGENT, "git"]).args(args);
  output(c)
}

pub fn stop(name: Option<&str>, force: bool) -> io::Result<()> {
  pick(name)?;
  cli::stop(force)
}

/// Deletes the box: its disk with the agent's work, its state.
pub fn delete(name: Option<&str>, force: bool) -> io::Result<()> {
  let top = pick(name)?;
  let (data, state) = (dirs::data_dir(), dirs::state_dir());
  if !data.exists() && !state.exists() {
    ui::note("No box for this repository");
    return Ok(());
  }

  if !force {
    if !io::stdin().is_terminal() {
      return Err(bad("box delete: this deletes the agent's work not fetched; add --force"));
    }

    let name = dirs::boxed().unwrap_or_default();
    let ask = format!("Delete the box {name} of {} with all in it?", ui::tilde(&top));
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
    cli::stop(false)?;
  }

  // Under the VM's lock and the disk's: a box starting now fails, or starts after, anew. The
  // pid file, which holds the lock, goes last.
  let lock = dirs::lock()?.ok_or_else(|| bad("box delete: the box started again"))?;
  let disk = match dirs::disk_file().exists() {
    true => Some(OpenOptions::new().read(true).write(true).open(dirs::disk_file())?),
    false => None,
  };

  if let Some(x) = &disk
    && !dirs::lock_disk(x)?
  {
    return Err(bad("box delete: a VM uses the disk"));
  }

  // The data folder may be the state folder, with the pid file, when the XDG folders are one.
  if data != state && data.exists() {
    fs::remove_dir_all(&data)?;
  }

  for x in fs::read_dir(&state)?.flatten().filter(|x| x.path() != dirs::pid_file()) {
    let path = x.path();
    let _ = if path.is_dir() { fs::remove_dir_all(path) } else { fs::remove_file(path) };
  }

  fs::remove_file(dirs::pid_file())?;
  let _ = fs::remove_dir(&state);
  drop(lock);
  ui::ok("Deleted the box");
  Ok(())
}

/// Sets the key for an API, from stdin: hidden on a terminal; nothing removes it.
pub fn key(name: &str) -> io::Result<()> {
  let apis = gateway::apis(&Settings::load()?.keys);
  if !apis.iter().any(|x| x.name == name) {
    let names: Vec<&str> = apis.iter().map(|x| x.name.as_str()).collect();
    let names = names.join(", ");
    return Err(bad(format!("no API {name}: {names}, or a key line in lodka.conf")));
  }

  let key =
    if io::stdin().is_terminal() { ask_hidden(&format!("{name}'s key: "))? } else { read_all()? };
  let key = key.trim();
  let dir = dirs::keys_dir();
  let path = dir.join(name);
  if key.is_empty() {
    match fs::remove_file(&path) {
      Ok(()) => ui::ok(format!("Removed the key for {name}")),
      Err(e) if e.kind() == io::ErrorKind::NotFound => ui::note(format!("No key for {name}")),
      Err(e) => return Err(e),
    }

    return Ok(());
  }

  if !gateway::valid_key(key) {
    return Err(bad("a key is printable ASCII with no spaces"));
  }

  mkdir(&dir)?;
  fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
  let tmp = path.with_extension("new");
  let _ = fs::remove_file(&tmp);
  let mut f = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
  f.write_all(format!("{key}\n").as_bytes())?;
  fs::rename(&tmp, &path)?;
  let n = key.len();
  ui::ok(format!("Saved the key for {name}, {n} characters: a box's requests to it get it now"));
  if name == "anthropic" && !key.starts_with("sk-ant-") {
    ui::warn("not an Anthropic key: an API key or claude setup-token's token starts sk-ant-");
  }

  Ok(())
}

/// The repository's top folder, as the box is for it; sets lodka's folders to the box's.
fn enter() -> io::Result<PathBuf> {
  let out =
    Command::new("git").args(["rev-parse", "--show-toplevel"]).stderr(Stdio::null()).output();
  let out = out.map_err(|e| bad(format!("git: {e}")))?;
  if !out.status.success() {
    return Err(bad("lodka box runs in a git repository, which the box gets a clone of: git init"));
  }

  let top = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim_end_matches('\n'));
  dirs::set_box(&name(&top));
  Ok(top)
}

/// The box of this name, as `lodka status` lists it, or else the repository's here; its
/// repository's top folder. Sets lodka's folders to the box's.
fn pick(name: Option<&str>) -> io::Result<PathBuf> {
  let Some(name) = name else { return enter() };
  let dir = dirs::boxes_dir().join(name);
  if !dir.is_dir() {
    return Err(bad(format!("no box {name}: lodka status lists them")));
  }

  dirs::set_box(name);
  Ok(PathBuf::from(fs::read_to_string(dir.join("repo")).unwrap_or_default()))
}

/// A box's name: its repository's folder's, and a hash of its path, which tells two of a name
/// apart.
fn name(top: &Path) -> String {
  let folder = top.file_name().map(|x| x.to_string_lossy().to_lowercase()).unwrap_or_default();
  let folder: String =
    folder.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
  let folder: String = folder.trim_matches('-').chars().take(24).collect();
  let folder = folder.trim_end_matches('-');
  let folder = if folder.is_empty() { "repo" } else { folder };
  format!("{folder}-{:08x}", fnv(top.as_os_str().as_bytes()) as u32)
}

/// FNV-1a, 64 bits: http://www.isthe.com/chongo/tech/comp/fnv/
fn fnv(bytes: &[u8]) -> u64 {
  bytes.iter().fold(0xcbf29ce484222325, |h, &b| (h ^ b as u64).wrapping_mul(0x100000001b3))
}

// MARK: Docker

/// The Docker CLI on the box's socket, with a config folder of the box's own: the user's
/// `~/.docker/config.json` would send their registries' credentials with each build. Its
/// plugins, buildx among them, from where Docker Desktop, OrbStack and Homebrew put them.
fn docker() -> Command {
  let config = dirs::state_dir().join("docker");
  let home = std::env::var("HOME").unwrap_or_default();
  let plugins = [
    format!("{home}/.docker/cli-plugins"),
    "/opt/homebrew/lib/docker/cli-plugins".into(),
    "/usr/local/lib/docker/cli-plugins".into(),
  ];
  let text = format!("{{\"cliPluginsExtraDirs\": {plugins:?}}}\n");
  if fs::read_to_string(config.join("config.json")).ok().as_deref() != Some(&text) {
    let _ = mkdir(&config).and_then(|()| fs::write(config.join("config.json"), &text));
  }

  let mut c = Command::new("docker");
  c.arg("-H").arg(format!("unix://{}", dirs::docker_sock().display())).env("DOCKER_CONFIG", config);
  for x in ["DOCKER_HOST", "DOCKER_CONTEXT", "DOCKER_TLS_VERIFY", "DOCKER_CERT_PATH"] {
    c.env_remove(x);
  }

  c
}

/// A command's output, trimmed; an error with what it said when it fails.
fn output(mut c: Command) -> io::Result<String> {
  let out = c.stdin(Stdio::null()).output()?;
  if !out.status.success() {
    return Err(bad(String::from_utf8_lossy(&out.stderr).trim().to_string()));
  }

  Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn status(mut c: Command) -> io::Result<()> {
  let st = c.status()?;
  if !st.success() {
    return Err(bad(format!("{c:?}: {st}")));
  }

  Ok(())
}

/// The image's tag, built in the box when it has none: its RUN steps reach the proxy at the
/// box's address, where a container on Docker's bridge finds it.
fn image() -> io::Result<String> {
  let tag = format!("lodka-box:{:08x}", fnv(DOCKERFILE.as_bytes()) as u32);
  let mut c = docker();
  c.args(["image", "inspect", "--format", "{{.Id}}", &tag]);
  if output(c).is_ok() {
    return Ok(tag);
  }

  ui::note(format!("Building the box's image {tag}, once"));
  let proxy = format!("http://{BOX_ADDR}:{PROXY_PORT}");
  let mut c = docker();
  c.args(["build", "-t", &tag]);
  for x in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
    c.args(["--build-arg", &format!("{x}={proxy}")]);
  }

  c.args(["--build-arg", "NO_PROXY=localhost,127.0.0.1", "-"]).stdin(Stdio::piped());
  let mut child = c.spawn()?;
  child.stdin.take().map(|mut x| x.write_all(DOCKERFILE.as_bytes())).transpose()?;
  let st = child.wait()?;
  if !st.success() {
    return Err(bad(format!("docker build: {st}")));
  }

  Ok(tag)
}

/// The agent's container, running `image`: on the VM's network, where the proxy and the gateway
/// are at 127.0.0.1, with the box's Docker socket; its home and /work volumes, so what the agent
/// installed and its work stay when a new image makes a new container.
fn container(image: &str) -> io::Result<()> {
  let mut c = docker();
  c.args(["inspect", "--format", "{{.Config.Image}} {{.State.Running}}", AGENT]);
  if let Ok(x) = output(c) {
    match x.split_once(' ') {
      Some((have, running)) if have == image => {
        if running != "true" {
          let mut c = docker();
          c.args(["start", AGENT]).stdout(Stdio::null());
          status(c)?;
        }

        return Ok(());
      }
      _ => {
        let mut c = docker();
        c.args(["rm", "-f", AGENT]).stdout(Stdio::null());
        status(c)?;
      }
    }
  }

  let proxy = format!("http://127.0.0.1:{PROXY_PORT}");
  let mut c = docker();
  c.args([
    "run",
    "-d",
    "--name",
    AGENT,
    "--network",
    "host",
    "--init",
    "--restart",
    "unless-stopped",
  ]);
  c.args(["-v", "/run/docker.sock:/var/run/docker.sock", "-v", "home:/home/node"]);
  c.args(["-v", &format!("work:{WORK}")]);
  for x in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
    c.args(["-e", &format!("{x}={proxy}")]);
  }

  let no_proxy = format!("localhost,127.0.0.1,::1,{BOX_ADDR}");
  c.args(["-e", &format!("NO_PROXY={no_proxy}"), "-e", &format!("no_proxy={no_proxy}")]);
  // Node's fetch and http through the proxy too; no agent's own updates or reports.
  c.args(["-e", "NODE_USE_ENV_PROXY=1", "-e", "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1"]);
  c.args([image, "sleep", "infinity"]).stdout(Stdio::null());
  status(c)
}

/// The repository's current branch, cloned into /work when it has no repository yet.
fn code(top: &Path) -> io::Result<()> {
  let mut c = docker();
  c.args(["exec", AGENT, "test", "-e", &format!("{WORK}/.git")]);
  if c.stdout(Stdio::null()).stderr(Stdio::null()).status()?.success() {
    return Ok(());
  }

  let git = |args: &[&str]| {
    let mut c = Command::new("git");
    c.arg("-C").arg(top).args(args);
    output(c)
  };

  // Not --short, which says heads/NAME when a tag is NAME too.
  let head = git(&["symbolic-ref", "-q", "HEAD"]).ok();
  let branch = head.as_deref().and_then(|x| x.strip_prefix("refs/heads/")).map(String::from);
  // A repository with no commit yet gets an empty one, on its branch.
  let base = git(&["rev-parse", "--verify", "-q", "HEAD"]).ok().filter(|x| !x.is_empty());
  match &base {
    Some(x) => clone(top, x, branch.as_deref())?,
    None => {
      in_box(&["init", "-q", "-b", branch.as_deref().unwrap_or("main")])?;
    }
  }

  for x in ["user.name", "user.email"] {
    if let Some(v) = git(&["config", x]).ok().filter(|v| !v.is_empty()) {
      in_box(&["config", x, &v])?;
    }
  }

  match (&base, branch.as_deref()) {
    (Some(_), Some(x)) => ui::ok(format!("Cloned {x} into the box's {WORK}")),
    (Some(_), None) => ui::ok(format!("Cloned HEAD into the box's {WORK} as the branch box")),
    (None, x) => ui::ok(format!(
      "Made an empty repository in the box's {WORK}, on {}: this one has no commit yet",
      x.unwrap_or("main")
    )),
  }

  if git(&["status", "--porcelain"]).is_ok_and(|x| !x.is_empty()) {
    ui::note("Changes not committed here stay on the Mac: the box gets only commits");
  }

  Ok(())
}

/// Clones the commit `base` into /work, from a bundle with the branch, and keeps it as the one
/// `fetch` starts from.
fn clone(top: &Path, base: &str, branch: Option<&str>) -> io::Result<()> {
  let tmp = dirs::state_dir().join("code.bundle");
  let mut c = Command::new("git");
  // By its ref: a short name may be a file's or a tag's too.
  let refs = branch.map(|x| format!("refs/heads/{x}"));
  c.arg("-C").arg(top).args(["bundle", "create"]).arg(&tmp).arg("HEAD").args(refs);
  output(c)?;

  fs::set_permissions(&tmp, fs::Permissions::from_mode(0o644))?;
  let bundle = "/tmp/lodka.bundle";
  let mut c = docker();
  c.arg("cp").arg(&tmp).arg(format!("{AGENT}:{bundle}"));
  let res = output(c);
  let _ = fs::remove_file(&tmp);
  res?;

  let mut c = docker();
  c.args(["exec", "-u", USER, AGENT, "git", "clone", "-q"]);
  if let Some(x) = branch {
    c.args(["-b", x]);
  }

  c.args([bundle, WORK]);
  output(c)?;
  in_box(&["remote", "remove", "origin"])?;
  // A detached HEAD gets a branch, which `fetch` brings back.
  if branch.is_none() {
    in_box(&["switch", "-q", "-c", "box"])?;
  }

  let mut c = docker();
  c.args(["exec", "-u", "root", AGENT, "rm", "-f", bundle]);
  output(c)?;
  fs::write(dirs::state_dir().join("base"), format!("{base}\n"))
}

/// Runs the command in the container, in /work, with the gateway's addresses and stand-ins for
/// the keys the user set. Returns only when it can't.
fn exec(cmd: &[String]) -> io::Error {
  let apis = match Settings::load() {
    Ok(s) => gateway::apis(&s.keys),
    Err(e) => return e,
  };

  let mut c = docker();
  c.args(["exec", "-i", "-u", USER, "-w", WORK]);
  if io::stdin().is_terminal() && io::stdout().is_terminal() {
    c.arg("-t");
  }

  let keys = dirs::keys_dir();
  for (k, v) in key_env(&apis, |x| gateway::key(&keys, x)) {
    c.args(["-e", &format!("{k}={v}")]);
  }

  if let Ok(x) = std::env::var("COLORTERM") {
    c.args(["-e", &format!("COLORTERM={x}")]);
  }

  c.arg(AGENT);
  match cmd.is_empty() {
    true => c.arg("bash"),
    false => c.args(cmd),
  };

  c.exec()
}

/// The variables that send an agent's requests to the gateway, for each API the user has a key
/// for: its base URL, and a stand-in where the agent looks for the key.
fn key_env(apis: &[gateway::Api], key: impl Fn(&str) -> Option<String>) -> Vec<(String, String)> {
  let mut out = Vec::new();
  for api in apis {
    let Some(k) = key(&api.name) else { continue };

    let url = format!("http://127.0.0.1:{KEYS_PORT}/{}", api.name);
    let upper = api.name.to_ascii_uppercase().replace('-', "_");
    let (base, url, key) = match api.name.as_str() {
      "anthropic" if k.starts_with("sk-ant-oat") => {
        ("ANTHROPIC_BASE_URL".into(), url, "CLAUDE_CODE_OAUTH_TOKEN".into())
      }
      "anthropic" => ("ANTHROPIC_BASE_URL".into(), url, "ANTHROPIC_API_KEY".into()),
      "openai" => ("OPENAI_BASE_URL".into(), format!("{url}/v1"), "OPENAI_API_KEY".into()),
      "gemini" => ("GOOGLE_GEMINI_BASE_URL".into(), url, "GEMINI_API_KEY".into()),
      _ => (format!("{upper}_BASE_URL"), url, format!("{upper}_API_KEY")),
    };

    out.push((base, url));
    out.push((key, STAND_IN.to_string()));
  }

  out
}

// MARK: Terminal

/// Reads a key on the terminal, a `*` shown for each character, so a paste shows its length.
fn ask_hidden(prompt: &str) -> io::Result<String> {
  eprint!("{prompt}");
  let fd = io::stdin().as_raw_fd();
  // SAFETY: a plain C struct, filled by tcgetattr.
  let mut old: libc::termios = unsafe { std::mem::zeroed() };
  // SAFETY: the terminal's settings read and set on stdin, a terminal; restored below.
  if unsafe { libc::tcgetattr(fd, &mut old) } != 0 {
    return Err(io::Error::last_os_error());
  }

  // Byte by byte, nothing echoed; Ctrl-C a byte too, so the settings always come back.
  let mut raw = old;
  raw.c_lflag &= !(libc::ECHO | libc::ICANON | libc::ISIG);
  raw.c_cc[libc::VMIN] = 1;
  raw.c_cc[libc::VTIME] = 0;
  // SAFETY: as above.
  unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw) };
  let res = masked(&mut io::stdin().lock(), &mut io::stderr());
  // SAFETY: as above.
  unsafe { libc::tcsetattr(fd, libc::TCSANOW, &old) };
  eprintln!();
  res
}

/// A line typed or pasted, a `*` written for each character; Backspace takes one back, and
/// escape sequences (arrows, a bracketed paste's marks) are dropped.
fn masked(r: &mut impl BufRead, out: &mut impl Write) -> io::Result<String> {
  let mut key = String::new();
  let mut bytes = r.bytes();
  while let Some(x) = bytes.next() {
    match x? {
      b'\r' | b'\n' | 4 => break, // Enter, Ctrl-D
      3 => return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled")), // Ctrl-C
      0x7f | 8 if key.pop().is_some() => out.write_all(b"\x08 \x08")?,
      0x1b => {
        if let Some(Ok(b'[')) = bytes.next() {
          for x in bytes.by_ref() {
            if (0x40..=0x7e).contains(&x?) {
              break;
            }
          }
        }
      }
      x @ 0x20..0x7f => {
        key.push(x as char);
        out.write_all(b"*")?;
      }
      _ => {}
    }

    out.flush()?;
  }

  Ok(key)
}

fn read_all() -> io::Result<String> {
  let mut x = String::new();
  io::stdin().read_to_string(&mut x)?;
  Ok(x)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_key_typed_shows_stars() {
    let mut out = Vec::new();
    let key = masked(&mut &b"ab\x7fc\x1b[200~d\x1b[201~\rnext"[..], &mut out).unwrap();
    assert_eq!(key, "acd");
    assert_eq!(out, b"**\x08 \x08**");

    let mut out = Vec::new();
    assert_eq!(masked(&mut &b"\x7fx"[..], &mut out).unwrap(), "x");
    assert_eq!(out, b"*");
    assert!(masked(&mut &b"ab\x03"[..], &mut Vec::new()).is_err());
  }

  #[test]
  fn a_box_by_its_repository() {
    for (path, want) in [
      ("/Users/me/Code/lodka", "lodka-"),
      ("/Users/me/Code/My Repo.rs", "my-repo-rs-"),
      ("/Users/me/Code/проект", "repo-"),
      ("/Users/me/Code/a-very-long-name-of-a-repository-indeed", "a-very-long-name-of-a-re-"),
      ("/Users/me/Code/_x_", "x-"),
    ] {
      let got = name(Path::new(path));
      assert!(got.starts_with(want) && got.len() == want.len() + 8, "{path}: {got}");
      assert!(got.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'));
    }

    assert_ne!(name(Path::new("/a/lodka")), name(Path::new("/b/lodka")));
    assert_eq!(name(Path::new("/a/lodka")), name(Path::new("/a/lodka")));
    assert_eq!(fnv(b""), 0xcbf29ce484222325);
    assert_eq!(fnv(b"a"), 0xaf63dc4c8601ec8c);
  }

  #[test]
  fn keys_set_are_stand_ins() {
    let apis = gateway::apis(&[gateway::Api::parse("my-llm https://llm.example.com/v1").unwrap()]);
    let keys = |name: &str| match name {
      "anthropic" => Some("sk-ant-oat01-secret".to_string()),
      "gemini" => None,
      _ => Some("secret".into()),
    };
    let env = key_env(&apis, keys);
    let want = [
      ("ANTHROPIC_BASE_URL", "http://127.0.0.1:3129/anthropic"),
      ("CLAUDE_CODE_OAUTH_TOKEN", "lodka"),
      ("OPENAI_BASE_URL", "http://127.0.0.1:3129/openai/v1"),
      ("OPENAI_API_KEY", "lodka"),
      ("MY_LLM_BASE_URL", "http://127.0.0.1:3129/my-llm"),
      ("MY_LLM_API_KEY", "lodka"),
    ];
    assert_eq!(env, want.map(|(k, v)| (k.to_string(), v.to_string())));
    assert!(env.iter().all(|x| !x.1.contains("secret")));

    let env = key_env(&apis, |_| Some("sk-ant-api03-x".into()));
    assert!(env.contains(&("ANTHROPIC_API_KEY".into(), "lodka".into())));
  }
}
