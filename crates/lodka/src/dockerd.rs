// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! What dockerd in the guest gets from the Mac at each boot: its settings from daemon.json next
//! to lodka.conf, the root CAs the VM trusts and registries' certificates from the Docker CLI's
//! certs.d, as Docker Desktop and Colima read it. Read by `lodka start`, given to the guest packed.

use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use crate::{bad, context, dirs};

/// The most the files may be: they reach the VM's process in its environment, which macOS keeps
/// under 1 MiB with the arguments.
const FILES_MAX: usize = 512 * 1024;

/// dockerd's settings: ~/.config/lodka/daemon.json.
pub fn daemon_file() -> PathBuf {
  dirs::config_dir().join("daemon.json")
}

/// Root CAs and registries' certificates: ~/.docker/certs.d.
pub fn certs_dir() -> PathBuf {
  context::docker_dir().join("certs.d")
}

/// The files for the guest, packed, and what was left out and why. A daemon.json that isn't a
/// JSON object fails, where it stops being one.
pub fn load() -> io::Result<(String, Vec<String>)> {
  let mut files = Vec::new();
  let path = daemon_file();
  match fs::read_to_string(&path) {
    Ok(x) if x.trim().is_empty() => {}
    Ok(x) => {
      let members =
        lodka_proto::json::members(&x).map_err(|e| bad(format!("{}: {e}", path.display())))?;
      let members: Vec<_> = members.into_iter().map(|(k, v)| (k, v.to_string())).collect();
      files.push(("daemon.json".to_string(), lodka_proto::daemon_json(&members)));
    }
    Err(e) if e.kind() == ErrorKind::NotFound => {}
    Err(e) => return Err(io::Error::new(e.kind(), format!("{}: {e}", path.display()))),
  }

  let dir = certs_dir();
  let certs = certs(&dir)?;
  files.extend(certs.files);
  let packed = lodka_proto::pack(&files);
  if packed.len() > FILES_MAX {
    return Err(bad(format!("{}: over {} KiB of certificates", dir.display(), FILES_MAX >> 10)));
  }

  Ok((packed, certs.notes))
}

/// Files for the guest, by the names `pack` takes, and those left out, with why.
#[derive(Debug, Default, PartialEq)]
struct Found {
  files: Vec<(String, String)>,
  notes: Vec<String>,
}

/// The certificates in `dir`: a `.crt` file at its top is a root CA, as Colima takes it; a
/// folder's files are its registry's, as dockerd's certs.d has them. Other files are no one's.
/// An entry that can't be looked at, such as a link to nothing, is left out.
fn certs(dir: &Path) -> io::Result<Found> {
  let mut found = Found::default();
  for (path, name) in listed(dir)? {
    let Some(meta) = found.meta(&path) else { continue };
    if meta.is_dir() {
      for (path, file) in listed(&path)? {
        if found.meta(&path).is_some_and(|x| x.is_file()) {
          found.read(&path, format!("certs.d/{name}/{file}"))?;
        }
      }
    } else if meta.is_file() && name.ends_with(".crt") {
      found.read(&path, format!("ca/{name}"))?;
    }
  }

  Ok(found)
}

/// A folder's entries, sorted, with their names; none if it isn't there. Hidden names are left
/// out: `.DS_Store`, an editor's swap files.
fn listed(dir: &Path) -> io::Result<Vec<(PathBuf, String)>> {
  let entries = match fs::read_dir(dir) {
    Ok(x) => x,
    Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
    Err(e) => return Err(io::Error::new(e.kind(), format!("{}: {e}", dir.display()))),
  };

  let mut out = Vec::new();
  for x in entries {
    let x = x?;
    let Some(name) = x.file_name().to_str().map(String::from) else { continue };
    if !name.starts_with('.') {
      out.push((x.path(), name));
    }
  }

  out.sort();
  Ok(out)
}

impl Found {
  /// What `path` is, following links; None, and why it is left out, when that can't be had.
  fn meta(&mut self, path: &Path) -> Option<fs::Metadata> {
    fs::metadata(path)
      .map_err(|e| self.notes.push(format!("{}: {e}, left out", path.display())))
      .ok()
  }

  /// Adds a file as `name` when it is text and a name `pack` takes; a root CA only when it is a
  /// PEM certificate, as `update-ca-certificates` takes one.
  fn read(&mut self, path: &Path, name: String) -> io::Result<()> {
    let text = match fs::read(path).map(String::from_utf8) {
      Ok(Ok(x)) if !x.contains('\0') => Some(x),
      Ok(_) => None,
      Err(e) => return Err(io::Error::new(e.kind(), format!("{}: {e}", path.display()))),
    };

    let why = match text {
      None => "not PEM text",
      Some(_) if !lodka_proto::is_file_name(&name) => "a name the VM can't have",
      Some(x) if name.starts_with("ca/") && !x.contains("-----BEGIN CERTIFICATE-----") => {
        "not a PEM certificate"
      }
      Some(x) => {
        self.files.push((name, x));
        return Ok(());
      }
    };

    self.notes.push(format!("{}: {why}, left out", path.display()));
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn certs_from_the_folder() {
    let dir = std::env::temp_dir().join(format!("lodka-certs-{}", std::process::id()));
    let pem = "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n";
    let reg = dir.join("myreg.local:5000");
    fs::create_dir_all(&reg).unwrap();
    fs::create_dir_all(dir.join(".hidden")).unwrap();
    fs::create_dir_all(reg.join("sub")).unwrap();
    for (path, text) in [
      ("corp.crt", pem.as_bytes()),
      ("der.crt", b"0\x82\x01\x00".as_slice()),
      ("notes.txt", b"not a CA"),
      ("plain.crt", b"not PEM"),
      (".DS_Store", b"\0\0"),
      ("myreg.local:5000/ca.crt", pem.as_bytes()),
      ("myreg.local:5000/client.key", b"-----BEGIN PRIVATE KEY-----\n"),
      (".hidden/ca.crt", pem.as_bytes()),
    ] {
      fs::write(dir.join(path), text).unwrap();
    }
    std::os::unix::fs::symlink(dir.join("gone.crt"), dir.join("link.crt")).unwrap();
    std::os::unix::fs::symlink(reg.join("gone"), reg.join("link.cert")).unwrap();

    let Found { files, notes } = certs(&dir).unwrap();
    let names: Vec<&str> = files.iter().map(|x| x.0.as_str()).collect();
    assert_eq!(
      names,
      ["ca/corp.crt", "certs.d/myreg.local:5000/ca.crt", "certs.d/myreg.local:5000/client.key"]
    );
    assert_eq!(files[0].1, pem);
    assert_eq!(notes.len(), 4, "{notes:?}");
    assert!(notes[0].ends_with("der.crt: not PEM text, left out"), "{notes:?}");
    assert!(notes[1].ends_with("link.crt: No such file or directory (os error 2), left out"));
    assert!(notes[2].ends_with("link.cert: No such file or directory (os error 2), left out"));
    assert!(notes[3].ends_with("plain.crt: not a PEM certificate, left out"), "{notes:?}");
    assert_eq!(certs(&dir.join("none")).unwrap(), Found::default());
    fs::remove_dir_all(&dir).unwrap();
  }
}
