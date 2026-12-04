// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! The Mac folders the VM shares, from lodka.conf's `share` lines: by default the home,
//! read-write, with its Library and dot names hidden, the Mac's /tmp and the user's temp folder,
//! as Docker Desktop shares /tmp and /var/folders. Each folder is under /Users, /Volumes, /tmp or
//! /var/folders and is in the guest at the same path; one not inside another is a virtio-fs
//! device of its own, one inside another is a rule of that one's device.

use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::{env, fmt, io};

use lodka_vmm::fs::Rules;

use crate::bad;

/// The most `share` lines.
pub const MAX: usize = 16;
/// The devices' paths on the guest kernel's command line, which arm64 limits to 2048 bytes.
const CMDLINE_ROOM: usize = 1536;
/// A `share` line's name for the Mac user's temp folder.
const TEMP: &str = "$TMPDIR";

/// A `share` line: a folder as written, `~` for the home, read-only or read-write.
#[derive(Debug, Clone, PartialEq)]
pub struct Share {
  pub path: String,
  pub ro: bool,
}

impl Share {
  pub fn home() -> Share {
    Share { path: "~".into(), ro: false }
  }

  /// The shares with no `share` line: the home, the Mac's /tmp and the user's temp folder, where
  /// tests and tools make the folders they mount (`-v $TMPDIR/x`). Not the rest of /var/folders:
  /// the user's caches are there, as in the home's hidden Library.
  pub fn defaults() -> Vec<Share> {
    let rw = |path: &str| Share { path: path.into(), ro: false };
    vec![Share::home(), rw("/tmp"), rw(TEMP)]
  }

  /// `PATH` or `PATH:ro`.
  fn parse(value: &str) -> io::Result<Share> {
    let (path, ro) = match value.strip_suffix(":ro") {
      Some(x) => (x.trim(), true),
      None => (value, false),
    };

    if path.is_empty() {
      return Err(bad(format!("lodka.conf: share = {value}: no folder")));
    }

    Ok(Share { path: path.into(), ro })
  }

  /// Its folder: `~` the home, `$TMPDIR` the user's temp folder, symlinks resolved, under
  /// /Users or /Volumes, or /tmp or /var/folders, which are /private's on the Mac.
  fn folder(&self, home: &Path) -> io::Result<PathBuf> {
    let what = |x: &str| bad(format!("share {}: {x}", self.path));
    let (top, rest) = match (self.path.strip_prefix('~'), self.path.strip_prefix(TEMP)) {
      (Some(x), _) => (Some(home.to_path_buf()), x),
      (_, Some(x)) => (Some(temp().map_err(|e| what(&e.to_string()))?), x),
      _ => (None, ""),
    };

    let path = match (top, rest) {
      (Some(top), "") => top,
      (Some(top), x) if x.starts_with('/') => top.join(x.trim_start_matches('/')),
      _ => PathBuf::from(&self.path),
    };

    if !path.is_absolute() {
      return Err(what("not an absolute path"));
    }

    let path = path.canonicalize().map_err(|e| what(&e.to_string()))?;
    let under = |top| path.strip_prefix(top).is_ok_and(|x| !x.as_os_str().is_empty());
    let within = |top| path.starts_with(top);
    if !under("/Users") && !under("/Volumes") && !within(TMP) && !within(VAR_FOLDERS) {
      return Err(what("only folders under /Users, /Volumes, /tmp and /var/folders are shared"));
    }

    if path.to_str().is_none() {
      return Err(what("not UTF-8"));
    }

    Ok(path)
  }
}

impl fmt::Display for Share {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(f, "{}{}", self.path, if self.ro { ":ro" } else { "" })
  }
}

/// lodka.conf's `share` values: `none` alone, or at most `MAX` folders.
pub fn parse(values: &[&str]) -> io::Result<Vec<Share>> {
  if values.contains(&"none") {
    return match values.len() {
      1 => Ok(Vec::new()),
      _ => Err(bad("lodka.conf: share = none with other share lines")),
    };
  }

  if values.len() > MAX {
    return Err(bad(format!("lodka.conf: more than {MAX} share lines")));
  }

  values.iter().map(|x| Share::parse(x)).collect()
}

/// A folder shared, at its canonical path.
#[derive(Debug, Clone, PartialEq)]
pub struct Folder {
  pub path: PathBuf,
  pub ro: bool,
}

/// A virtio-fs device: a folder, and those inside it, which are its rules.
#[derive(Debug, PartialEq)]
pub struct Device {
  pub root: Folder,
  pub inner: Vec<Folder>,
}

impl Device {
  /// What the guest may see and change in it; `home` is the Mac user's, canonical.
  pub fn rules(&self, home: &Path) -> Rules {
    let mut r = Rules::new(self.root.ro);
    if let Ok(rel) = home.strip_prefix(&self.root.path) {
      r.home(rel);
    }

    for x in &self.inner {
      if let Ok(rel) = x.path.strip_prefix(&self.root.path) {
        r.add(rel, x.ro);
      }
    }

    r
  }
}

/// The Mac's /tmp and /var/folders, as they are: /tmp and /var are links into /private.
const TMP: &str = "/private/tmp";
const VAR_FOLDERS: &str = "/private/var/folders";

/// The Mac user's home, canonical: the shares' `~`.
pub fn home() -> io::Result<PathBuf> {
  let home = env::var_os("HOME").filter(|x| !x.is_empty()).ok_or_else(|| bad("HOME is not set"))?;
  PathBuf::from(home).canonicalize()
}

/// The Mac user's temp folder, as a login sets `$TMPDIR` (/var/folders/…/T): the shares'
/// `$TMPDIR`, whatever this shell's says.
fn temp() -> io::Result<PathBuf> {
  let mut buf = vec![0u8; libc::PATH_MAX as usize];
  // SAFETY: confstr writes at most the buffer's length, its NUL included.
  let n =
    unsafe { libc::confstr(libc::_CS_DARWIN_USER_TEMP_DIR, buf.as_mut_ptr().cast(), buf.len()) };
  if n == 0 || n > buf.len() {
    return Err(bad("no temp folder"));
  }

  buf.truncate(n - 1);
  Ok(PathBuf::from(OsString::from_vec(buf)))
}

/// The devices for `shares`, each folder checked: lodka start's check, before the VM starts.
pub fn devices(shares: &[Share], home: &Path) -> io::Result<Vec<Device>> {
  let mut folders: Vec<Folder> = Vec::new();
  for s in shares {
    let path = s.folder(home)?;
    if folders.iter().any(|x| x.path == path) {
      return Err(bad(format!("share {}: {} is shared already", s.path, path.display())));
    }

    folders.push(Folder { path, ro: s.ro });
  }

  let devs = group(folders);
  if let Some(d) = devs.iter().find(|d| !d.root.path.is_dir()) {
    return Err(bad(format!("share {}: not a folder", d.root.path.display())));
  }

  if cmdline(&devs).len() > CMDLINE_ROOM {
    return Err(bad("the shared folders' paths are too long for the guest kernel's command line"));
  }

  Ok(devs)
}

/// A device for each folder not inside another, with those inside it.
fn group(mut folders: Vec<Folder>) -> Vec<Device> {
  // By components: a folder before those inside it.
  folders.sort_by(|a, b| a.path.cmp(&b.path));
  let mut devs: Vec<Device> = Vec::new();
  for f in folders {
    match devs.iter_mut().find(|d| f.path.starts_with(&d.root.path)) {
      Some(d) => d.inner.push(f),
      None => devs.push(Device { root: f, inner: Vec::new() }),
    }
  }

  devs
}

/// The guest kernel's command line word with the devices' paths, empty for none.
pub fn cmdline(devs: &[Device]) -> String {
  let paths: Vec<&str> = devs.iter().filter_map(|d| d.root.path.to_str()).collect();
  lodka_proto::shares_arg(&paths)
}

/// `lodka status`'s lines: what each `share` line shares and how.
pub fn describe(shares: &[Share], home: &Path) -> Vec<String> {
  if shares.is_empty() {
    return vec!["share: none".into()];
  }

  let line = |s: &Share| {
    let path = s.folder(home).map_err(|e| e.to_string())?;
    let mode = if s.ro { "read-only" } else { "read-write" };
    let hidden = match home.strip_prefix(&path) {
      Ok(x) if x.as_os_str().is_empty() => ", Library and dot names hidden",
      Ok(_) => ", the home's Library and dot names hidden",
      Err(_) => "",
    };

    Ok::<_, String>(format!("share: {}, {mode}{hidden}", path.display()))
  };

  shares.iter().map(|s| line(s).unwrap_or_else(|e| format!("share: {e}"))).collect()
}

#[cfg(test)]
mod tests {
  use lodka_vmm::fs::Class;

  use super::*;

  fn folder(path: &str, ro: bool) -> Folder {
    Folder { path: path.into(), ro }
  }

  #[test]
  fn share_lines() {
    let s = parse(&["~", "~/.config:ro", "/Volumes/a:b"]).unwrap();
    assert_eq!(s[1], Share { path: "~/.config".into(), ro: true });
    assert_eq!(s[2], Share { path: "/Volumes/a:b".into(), ro: false });
    let lines: Vec<_> = s.iter().map(|x| x.to_string()).collect();
    assert_eq!(lines, ["~", "~/.config:ro", "/Volumes/a:b"]);
    assert!(parse(&["none"]).unwrap().is_empty());
    for x in [&["none", "~"][..], &[""], &[":ro"], &["~"; MAX + 1]] {
      assert!(parse(x).is_err(), "{x:?}");
    }
  }

  #[test]
  fn folders_are_checked() {
    // A folder every Mac has, as the home.
    let home = Path::new("/Users/Shared");
    let shares = |x: &[&str]| x.iter().map(|x| Share::parse(x).unwrap()).collect::<Vec<_>>();
    let devs = devices(&shares(&["~"]), home).unwrap();
    assert_eq!(devs, [Device { root: folder("/Users/Shared", false), inner: vec![] }]);
    assert_eq!(cmdline(&devs), "lodka.share=2f55736572732f536861726564");
    assert!(devices(&[], home).unwrap().is_empty());
    for x in [&["~", "~/."][..], &["/"], &["/Users"], &["/Volumes"], &["rel"], &["~nope"]] {
      assert!(devices(&shares(x), home).is_err(), "{x:?}");
    }

    assert!(devices(&shares(&["/Users/../private/etc"]), home).is_err());
  }

  /// The Mac's /tmp and the user's temp folder, by default too: `-v /tmp/x` and `-v $TMPDIR/x`
  /// reach the Mac's folders. Nothing else of /private: not /etc, not /var's logs.
  #[test]
  fn temp_folders_are_shared() {
    let home = Path::new("/Users/Shared");
    let temp = temp().unwrap().canonicalize().unwrap();
    assert!(temp.starts_with(VAR_FOLDERS) && temp.ends_with("T"), "{temp:?}");
    let devs = devices(&Share::defaults(), home).unwrap();
    let roots: Vec<_> = devs.iter().map(|d| d.root.path.clone()).collect();
    assert_eq!(roots, [home.to_path_buf(), PathBuf::from(TMP), temp.clone()]);
    assert!(devs.iter().all(|d| !d.root.ro && d.inner.is_empty()));

    let ok = ["/tmp", "/private/tmp", "/tmp/", "$TMPDIR", "$TMPDIR/..", "/var/folders"];
    for x in ok.into_iter().chain(["/Users/Shared/../../tmp"]) {
      let s = Share::parse(x).unwrap();
      let path = s.folder(home).map_err(|e| e.to_string());
      assert!(path.as_ref().is_ok_and(|x| x.starts_with("/private")), "{x}: {path:?}");
    }

    for x in ["/private", "/tmp/..", "/private/etc", "/var/log", "/var", "/etc", "$TMPDIRx"] {
      assert!(Share::parse(x).unwrap().folder(home).is_err(), "{x}");
    }

    let lines = describe(&Share::defaults(), home);
    assert_eq!(lines[1], "share: /private/tmp, read-write");
    assert_eq!(lines[2], format!("share: {}, read-write", temp.display()));
  }

  #[test]
  fn folders_inside_others_are_rules() {
    let devs = group(vec![
      folder("/Volumes/x", false),
      folder("/Users/me/.config/gh", true),
      folder("/Users/me", false),
      folder("/Users/me2", true),
    ]);
    let roots: Vec<_> = devs.iter().map(|d| d.root.path.to_str().unwrap()).collect();
    assert_eq!(roots, ["/Users/me", "/Users/me2", "/Volumes/x"]);
    assert_eq!(devs[0].inner, [folder("/Users/me/.config/gh", true)]);

    let home = Path::new("/Users/me");
    let r = devs[0].rules(home);
    assert_eq!(r.path(b"/.ssh").class, Class::Hidden);
    assert_eq!(r.path(b"/.config").class, Class::Traverse);
    assert_eq!(r.path(b"/.config/gh").class, Class::Ro);
    assert_eq!(r.path(b"/Code").class, Class::Rw);
    // Not the home: nothing hidden.
    assert_eq!(devs[1].rules(home).path(b"/.ssh").class, Class::Ro);
  }
}
