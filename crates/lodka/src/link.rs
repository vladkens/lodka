// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! `/var/run/docker.sock` on the Mac, for tools that read no Docker context: a link to lodka's
//! socket, made at once and at each boot, as macOS empties /var/run as it boots, by a
//! LaunchDaemon that runs only `/bin/ln`, never lodka, as root. lodka runs sudo for it, saying
//! first what it runs.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::{fs, io};

use crate::{bad, dirs, ui};

/// Where tools that read no Docker context look for Docker.
pub const LINK: &str = "/var/run/docker.sock";
const LABEL: &str = "me.vladkens.lodka.docker-sock";
const DAEMONS: &str = "/Library/LaunchDaemons";

/// What is at `/var/run/docker.sock`.
#[derive(Debug, PartialEq)]
pub enum Found {
  Nothing,
  /// A link to this path, there or not.
  Link(PathBuf),
  /// A file of its own: a socket some server listens on.
  File,
}

impl Found {
  pub fn at(path: &Path) -> Found {
    match fs::read_link(path) {
      Ok(x) => Found::Link(x),
      Err(_) if fs::symlink_metadata(path).is_ok() => Found::File,
      Err(_) => Found::Nothing,
    }
  }

  fn leads_to(&self, sock: &Path) -> bool {
    matches!(self, Found::Link(x) if x == sock)
  }

  /// As a sentence's end: `/var/run/docker.sock {this}`.
  fn said(&self) -> String {
    match self {
      Found::Nothing => "isn't there".into(),
      Found::Link(x) if x.exists() => format!("leads to {}", x.display()),
      Found::Link(x) => format!("leads to {}, which isn't there", x.display()),
      Found::File => "is a socket of its own, another server's".into(),
    }
  }
}

fn daemon() -> PathBuf {
  Path::new(DAEMONS).join(format!("{LABEL}.plist"))
}

/// The LaunchDaemon's file, if installed.
fn installed() -> Option<String> {
  fs::read_to_string(daemon()).ok()
}

/// What `lodka status` says of /var/run/docker.sock, painted: plain when it leads to lodka at
/// each boot, yellow when something stands in the way, dim when it was never set up.
pub fn status() -> String {
  let (found, daemon) = (Found::at(Path::new(LINK)), installed().is_some());
  match (found.leads_to(&dirs::docker_sock()), daemon) {
    (true, true) => LINK.into(),
    (true, false) => ui::yellow(format!("{LINK}, until the Mac restarts: lodka link keeps it")),
    (false, true) => ui::yellow(in_the_way(&found)),
    (false, false) => ui::dim(format!("{LINK} isn't lodka's: lodka link")),
  }
}

/// What stands in the way when lodka's LaunchDaemon is installed but /var/run/docker.sock leads
/// elsewhere: another VM took it, or it was set up for another state folder. `lodka start` says it.
pub fn taken() -> Option<String> {
  installed()?;
  let found = Found::at(Path::new(LINK));
  (!found.leads_to(&dirs::docker_sock())).then(|| in_the_way(&found))
}

fn in_the_way(found: &Found) -> String {
  format!("{LINK} {}: lodka link makes it lodka's", found.said())
}

/// `lodka link`: /var/run/docker.sock a link to lodka's socket, now and at each boot. Replaces
/// what is there now, saying what it was; at boot the LaunchDaemon makes it only where nothing
/// is, so another VM's link made before it stays.
pub fn link() -> io::Result<()> {
  not_root()?;
  let sock = dirs::docker_sock();
  let plist = plist(&sock);
  let found = Found::at(Path::new(LINK));
  let have = installed().is_some_and(|x| x == plist);
  if have && found.leads_to(&sock) {
    ui::ok(format!("{LINK} leads to lodka's socket already, at each boot too"));
    return Ok(());
  }

  if !found.leads_to(&sock) && found != Found::Nothing {
    ui::note(format!("{LINK} {}: lodka's from now on", found.said()));
  }

  dirs::mkdir(&dirs::state_dir())?;
  let tmp = dirs::state_dir().join(format!("{LABEL}.plist"));
  let mut cmds = Vec::new();
  if !have {
    fs::write(&tmp, &plist)?;
    cmds.push(install_args(&tmp, &daemon()));
  }

  if !found.leads_to(&sock) {
    cmds.push(link_args(&sock, Path::new(LINK)));
  }

  let res = sudo(&format!("to link {LINK} to {}, now and at each boot", sock.display()), &cmds);
  let _ = fs::remove_file(&tmp);
  res?;
  ui::ok(format!("{LINK} leads to lodka's socket, at each boot too; lodka unlink undoes it"));
  Ok(())
}

/// `lodka unlink`: no LaunchDaemon, and no /var/run/docker.sock if it is lodka's link, to this
/// lodka's socket or the one the LaunchDaemon names. Another's link stays.
pub fn unlink() -> io::Result<()> {
  not_root()?;
  let found = Found::at(Path::new(LINK));
  let daemon_file = installed();
  let named = daemon_file.as_deref().and_then(plist_sock);
  let ours = found.leads_to(&dirs::docker_sock()) || named.is_some_and(|x| found.leads_to(&x));
  let mut cmds: Vec<Vec<OsString>> = Vec::new();
  if ours {
    cmds.push(vec!["rm".into(), LINK.into()]);
  }

  if daemon_file.is_some() {
    cmds.push(vec!["rm".into(), daemon().into()]);
  }

  if !ours && found != Found::Nothing {
    ui::note(format!("{LINK} {}: not lodka's, left as it is", found.said()));
  }

  if cmds.is_empty() {
    ui::note(format!("lodka has no link at {LINK}"));
    return Ok(());
  }

  sudo(&format!("to remove lodka's link at {LINK} and its LaunchDaemon"), &cmds)?;
  ui::ok(format!("Removed lodka's link at {LINK}"));
  Ok(())
}

/// lodka itself never runs as root: what needs it goes through sudo, shown first.
fn not_root() -> io::Result<()> {
  // SAFETY: geteuid has no preconditions.
  if unsafe { libc::geteuid() } == 0 {
    return Err(bad("run it as yourself, without sudo: lodka runs sudo for what needs root"));
  }

  Ok(())
}

/// Runs each command with sudo, which asks for the password, once all are shown.
fn sudo(why: &str, cmds: &[Vec<OsString>]) -> io::Result<()> {
  println!("{} lodka runs sudo {why}:", ui::dim("•"));
  for x in cmds {
    println!("  {}", ui::cmd(format!("sudo {}", shown(x))));
  }

  for x in cmds {
    let st = Command::new("sudo").args(x).status()?;
    if !st.success() {
      return Err(bad(format!("sudo {}: {st}", shown(x))));
    }
  }

  Ok(())
}

/// A command as a person would type it: a word with anything but a path's usual characters in
/// single quotes.
fn shown(args: &[OsString]) -> String {
  let plain = |x: &str| x.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._-+:,=@".contains(&b));
  let word = |x: &OsString| match x.to_string_lossy() {
    x if !x.is_empty() && plain(&x) => x.into_owned(),
    x => format!("'{}'", x.replace('\'', r"'\''")),
  };
  args.iter().map(word).collect::<Vec<_>>().join(" ")
}

/// Installs the LaunchDaemon's file as launchd takes it: root's, not writable by others.
fn install_args(from: &Path, to: &Path) -> Vec<OsString> {
  let mut x: Vec<OsString> =
    ["install", "-m", "644", "-o", "root", "-g", "wheel"].map(Into::into).into();
  x.extend([from.into(), to.into()]);
  x
}

/// Makes the link now, in place of what is there; `-h` replaces a link to a folder rather than
/// making one inside it.
fn link_args(sock: &Path, link: &Path) -> Vec<OsString> {
  vec!["ln".into(), "-sfh".into(), sock.into(), link.into()]
}

/// The LaunchDaemon's command at boot: the link only where nothing is, no file and no link,
/// dangling or not: another VM's made before it stays.
fn boot_args(sock: &Path, link: &Path) -> Vec<OsString> {
  vec!["/bin/ln".into(), "-sh".into(), sock.into(), link.into()]
}

/// The LaunchDaemon, run once at each boot.
fn plist(sock: &Path) -> String {
  let args: String = boot_args(sock, Path::new(LINK))
    .iter()
    .map(|x| format!("<string>{}</string>", xml(&x.to_string_lossy())))
    .collect();
  format!(
    r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>{LABEL}</string>
<key>ProgramArguments</key><array>{args}</array>
<key>RunAtLoad</key><true/>
</dict></plist>
"#
  )
}

/// The socket the LaunchDaemon's file names, as `plist` wrote it.
fn plist_sock(text: &str) -> Option<PathBuf> {
  let args = text.split_once("<array>")?.1.split_once("</array>")?.0;
  let words: Vec<&str> =
    args.split("<string>").filter_map(|x| x.strip_suffix("</string>")).collect();
  match words[..] {
    ["/bin/ln", "-sh", sock, LINK] => Some(PathBuf::from(unxml(sock))),
    _ => None,
  }
}

fn xml(s: &str) -> String {
  s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn unxml(s: &str) -> String {
  s.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
  use std::os::unix::fs::symlink;
  use std::os::unix::net::UnixListener;

  use super::*;

  fn tmp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().canonicalize().unwrap();
    let dir = dir.join(format!("lodka-link-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
  }

  fn run(args: &[OsString]) -> bool {
    Command::new(&args[0]).args(&args[1..]).output().unwrap().status.success()
  }

  /// launchd's own reader takes the file, with the command as written.
  #[test]
  fn the_daemon_reads_as_launchd_reads_it() {
    let _lock = crate::tests::spawning();
    let dir = tmp("plist");
    for sock in ["/Users/me/.local/state/lodka/docker.sock", "/Users/a & b/<ж> 'q'/docker.sock"] {
      let text = plist(Path::new(sock));
      let file = dir.join("x.plist");
      fs::write(&file, &text).unwrap();
      let read = |key: &str, form: &str| {
        let mut c = Command::new("plutil");
        c.args(["-extract", key, form, "-o", "-"]).arg(&file);
        String::from_utf8(c.output().unwrap().stdout).unwrap().trim_end().to_string()
      };

      assert!(Command::new("plutil").arg("-lint").arg(&file).output().unwrap().status.success());
      assert_eq!(read("Label", "raw"), LABEL);
      assert_eq!(read("RunAtLoad", "raw"), "true");
      let want = json_array(&["/bin/ln", "-sh", sock, LINK]);
      assert_eq!(read("ProgramArguments", "json"), want, "{sock}");
      assert_eq!(plist_sock(&text), Some(PathBuf::from(sock)));
    }

    assert_eq!(plist_sock("<plist/>"), None);
    fs::remove_dir_all(&dir).unwrap();
  }

  /// plutil's JSON for an array of strings with no `"` or `\`.
  fn json_array(words: &[&str]) -> String {
    let words: Vec<String> =
      words.iter().map(|x| format!("\"{}\"", x.replace('/', "\\/"))).collect();
    format!("[{}]", words.join(","))
  }

  /// What the LaunchDaemon runs at boot, in a folder of the test's own: the link where nothing
  /// is, and no other file, link or dangling link replaced.
  #[test]
  fn at_boot_only_where_nothing_is() {
    let _lock = crate::tests::spawning();
    let dir = tmp("boot");
    let (sock, link) = (dir.join("lodka.sock"), dir.join("docker.sock"));
    assert!(run(&boot_args(&sock, &link)));
    assert_eq!(Found::at(&link), Found::Link(sock.clone()));
    assert!(!run(&boot_args(&sock, &link)), "made again");

    let other = dir.join("orbstack.sock");
    let _listening = UnixListener::bind(&other).unwrap();
    for (what, make) in [
      ("another's link", Box::new(|x: &Path| symlink(&other, x)) as Box<dyn Fn(&Path) -> _>),
      ("a dangling link", Box::new(|x: &Path| symlink(dir.join("gone.sock"), x))),
      ("a socket of its own", Box::new(|x: &Path| UnixListener::bind(x).map(drop))),
    ] {
      fs::remove_file(&link).unwrap();
      make(&link).unwrap();
      let before = Found::at(&link);
      assert!(!run(&boot_args(&sock, &link)), "{what}");
      assert_eq!(Found::at(&link), before, "{what}");
      assert!(!before.leads_to(&sock), "{what}");
    }

    fs::remove_dir_all(&dir).unwrap();
  }

  /// What `lodka link` runs to make it at once, in a folder of the test's own: in place of
  /// whatever is there, and never inside a folder a link leads to.
  #[test]
  fn link_replaces_what_is_there() {
    let _lock = crate::tests::spawning();
    let dir = tmp("now");
    let (sock, link) = (dir.join("lodka.sock"), dir.join("docker.sock"));
    let folder = dir.join("folder");
    fs::create_dir(&folder).unwrap();
    for (what, make) in [
      ("nothing", Box::new(|_: &Path| Ok(())) as Box<dyn Fn(&Path) -> io::Result<()>>),
      ("another's link", Box::new(|x: &Path| symlink(dir.join("orbstack.sock"), x))),
      ("a socket of its own", Box::new(|x: &Path| UnixListener::bind(x).map(drop))),
      ("a link to a folder", Box::new(|x: &Path| symlink(&folder, x))),
    ] {
      let _ = fs::remove_file(&link);
      make(&link).unwrap();
      assert!(run(&link_args(&sock, &link)), "{what}");
      assert_eq!(Found::at(&link), Found::Link(sock.clone()), "{what}");
    }

    assert_eq!(fs::read_dir(&folder).unwrap().count(), 0);
    fs::remove_file(&link).unwrap();
    assert_eq!(Found::at(&link), Found::Nothing);
    fs::remove_dir_all(&dir).unwrap();
  }

  #[test]
  fn says_what_is_there() {
    let dir = tmp("said");
    let there = dir.join("there.sock");
    let _l = UnixListener::bind(&there).unwrap();
    assert_eq!(Found::Nothing.said(), "isn't there");
    assert_eq!(Found::Link(there.clone()).said(), format!("leads to {}", there.display()));
    let gone = dir.join("gone.sock");
    assert!(Found::Link(gone.clone()).said().ends_with("gone.sock, which isn't there"));
    assert!(Found::Link(there.clone()).leads_to(&there) && !Found::File.leads_to(&there));
    fs::remove_dir_all(&dir).unwrap();
  }

  #[test]
  fn shows_commands_as_typed() {
    let args = |x: &[&str]| x.iter().map(OsString::from).collect::<Vec<_>>();
    assert_eq!(
      shown(&args(&["ln", "-sfh", "/a/b.sock", LINK])),
      "ln -sfh /a/b.sock /var/run/docker.sock"
    );
    assert_eq!(shown(&args(&["rm", "/a b/it's"])), r"rm '/a b/it'\''s'");
    assert_eq!(shown(&args(&["x", ""])), "x ''");
  }
}
