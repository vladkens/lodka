// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! The files lodka gives the guest at boot, put where they are read before dockerd starts:
//! dockerd's daemon.json, the root CAs the VM trusts, registries' certificates. A daemon.json
//! of the user's that dockerd refuses gives way to lodka's defaults, and lodka is told why. Once
//! DHCP gave the Mac's address, daemon.json makes it dockerd's `host-gateway` (mac.rs).

use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use lodka_proto::FILES_PORT;

use crate::sys::{self, mount};
use crate::{NODEV, NOSUID, log, mac, run};

const DAEMON_JSON: &str = "/etc/docker/daemon.json";
/// Where Alpine's `update-ca-certificates` takes local root CAs from, on the read-only root.
const CA_DIR: &str = "/usr/local/share/ca-certificates";
const CERTS_D: &str = "/etc/docker/certs.d";
/// How long the guest waits for lodka's files, which it sends at once.
const FILES_WAIT: Duration = Duration::from_secs(5);
/// The start of dockerd's error about its config file, which names the guest's path.
const DOCKERD_SAYS: &str =
  "unable to configure the Docker daemon with file /etc/docker/daemon.json: ";
/// dockerd's exits before Docker first answers that give the user's daemon.json up: one may be
/// a crash of its own.
const EARLY_EXITS: u32 = 2;
/// daemon.json's key for the address `host-gateway` means, and its older one-address form: a
/// daemon.json that sets either keeps its own.
const GATEWAY: &str = "host-gateway-ips";
const GATEWAY_KEYS: [&str; 2] = [GATEWAY, "host-gateway-ip"];

/// daemon.json is the user's, for `check`.
static USERS: AtomicBool = AtomicBool::new(false);
/// Why dockerd refused the user's daemon.json, for lodka.
static REFUSED: OnceLock<String> = OnceLock::new();
/// dockerd's exits before Docker first answered, with the user's daemon.json.
static EXITS: AtomicU32 = AtomicU32::new(0);

/// Takes lodka's files and puts them in place; daemon.json is lodka's defaults when they have
/// none, or can't be had.
pub fn receive() {
  let files = match take() {
    Ok(x) => x,
    Err(e) => {
      log!("files from lodka: {e}");
      Vec::new()
    }
  };

  let users = files.iter().any(|x| x.0 == "daemon.json");
  USERS.store(users, Ordering::Relaxed);
  if !users {
    write(DAEMON_JSON, &lodkas(), 0o644);
  }

  let mut cas = false;
  for (name, text) in &files {
    let (path, mode) = match name.split_once('/') {
      None => (DAEMON_JSON.to_string(), 0o644),
      Some(("ca", x)) => {
        if !cas {
          // Over the read-only root: what lodka gave, alone. No size: lodka's cap on the files
          // bounds the text, and each file takes a page, so a size small enough to mean
          // anything would turn away many small ones.
          let opts = "mode=0755";
          if let Err(e) = mount("tmpfs", CA_DIR, "tmpfs", NOSUID | NODEV, opts) {
            log!("{e}");
            continue;
          }

          cas = true;
        }

        (format!("{CA_DIR}/{x}"), 0o644)
      }
      Some((_, x)) if x.ends_with(".key") => (format!("{CERTS_D}/{x}"), 0o600),
      Some((_, x)) => (format!("{CERTS_D}/{x}"), 0o644),
    };

    write(&path, text, mode);
  }

  // Into /etc/ssl/certs and its bundle, which dockerd, BuildKit, git and curl read.
  if cas && let Err(e) = run("update-ca-certificates", &[]) {
    log!("{e}");
  }
}

/// lodka's files, from its port; a lodka older than the guest has none to give.
fn take() -> io::Result<Vec<(String, String)>> {
  let mut s = sys::vsock_connect(FILES_PORT)?;
  s.set_read_timeout(Some(FILES_WAIT))?;
  let mut text = String::new();
  s.read_to_string(&mut text)?;
  lodka_proto::unpack(&text).ok_or_else(|| io::Error::other("not as lodka packs them"))
}

fn write(path: &str, text: &str, mode: u32) {
  let write = || -> io::Result<()> {
    fs::create_dir_all(Path::new(path).parent().unwrap_or(Path::new("/")))?;
    fs::write(path, text)?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
  };

  if let Err(e) = write() {
    log!("{path}: {e}");
  }
}

/// lodka's daemon.json: its defaults, with the Mac as `host-gateway` once DHCP gave its address.
fn lodkas() -> String {
  let ours = lodka_proto::daemon_json("{}").unwrap_or_default();
  with_gateway(&ours).unwrap_or(ours)
}

/// daemon.json `text` with the Mac's address as `host-gateway`: None before DHCP gave it, when
/// `text` sets one, or when it isn't a JSON object.
fn with_gateway(text: &str) -> Option<String> {
  let addr = mac::ADDR.get()?;
  lodka_proto::daemon_json_adding(text, &GATEWAY_KEYS, GATEWAY, vec![addr.to_string()])
}

/// Makes the Mac dockerd's `host-gateway` in daemon.json, once DHCP gave its address; a
/// daemon.json of the user's that sets one keeps it, as any key of theirs. Before `check`, which
/// checks the file as dockerd gets it.
pub fn add_gateway() {
  if mac::ADDR.get().is_none() {
    return;
  }

  let text = match fs::read_to_string(DAEMON_JSON) {
    Ok(x) => x,
    Err(e) => return log!("{DAEMON_JSON}: {e}"),
  };

  // None also for one dockerd can't read: `check` says why, and puts lodka's in its place.
  if let Some(x) = with_gateway(&text) {
    write(DAEMON_JSON, &x, 0o644);
  }
}

/// dockerd's own check of the user's daemon.json with the flags it runs with (`--validate`,
/// some 10 ms): one it refuses gives way to lodka's defaults, so Docker still starts, and lodka
/// is told dockerd's words. Only while booting, before the reaper takes every exit.
pub fn check(dockerd: &[&str]) {
  if !USERS.load(Ordering::Relaxed) {
    return;
  }

  let mut c = Command::new(dockerd[0]);
  c.args(&dockerd[1..]).arg("--validate").stdin(Stdio::null());
  let out = match c.output() {
    Ok(x) if x.status.success() => return,
    Ok(x) => x,
    Err(e) => return log!("dockerd --validate: {e}"),
  };

  let said = String::from_utf8_lossy(&out.stderr);
  let said = said.lines().rev().find(|x| !x.trim().is_empty()).unwrap_or("no reason given");
  let why = said.trim().strip_prefix(DOCKERD_SAYS).unwrap_or(said.trim()).to_string();
  log!("dockerd refused daemon.json, starts with lodka's defaults: {why}");
  write(DAEMON_JSON, &lodkas(), 0o644);
  let _ = REFUSED.set(why);
}

/// dockerd exited. A daemon.json of the user's that `--validate` passes but dockerd can't run with
/// (a storage driver the kernel lacks, a data-root on the read-only root) ends it at each start,
/// before Docker ever answers: it gives way to lodka's defaults, as in `check`.
pub fn exited(answered: bool) {
  if answered || !USERS.load(Ordering::Relaxed) || REFUSED.get().is_some() {
    return;
  }

  if EXITS.fetch_add(1, Ordering::Relaxed) + 1 < EARLY_EXITS {
    return;
  }

  let why = "dockerd exits with it as it starts; its words are in console.log, beside lodka.log";
  log!("{why}; dockerd starts with lodka's defaults");
  write(DAEMON_JSON, &lodkas(), 0o644);
  let _ = REFUSED.set(why.to_string());
}

/// Why dockerd refused the user's daemon.json, if it did.
pub fn refused() -> Option<String> {
  REFUSED.get().cloned()
}
