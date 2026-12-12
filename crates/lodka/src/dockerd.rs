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
      let members = members(&x).map_err(|e| bad(format!("{}: {e}", path.display())))?;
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

// MARK: JSON

/// The members of the JSON object `text` is: each key, and its text from the key's quote to its
/// value's end. Where `text` isn't one, the line and column and what was expected there.
fn members(text: &str) -> Result<Vec<(String, &str)>, String> {
  let mut p = Parser { s: text.as_bytes(), i: 0 };
  let mut out = Vec::new();
  p.ws();
  p.expect(b'{', "{ at the start: daemon.json is an object")?;
  p.ws();
  if !p.eat(b'}') {
    loop {
      p.ws();
      let start = p.i;
      let key = p.string()?;
      p.ws();
      p.expect(b':', ":")?;

      p.ws();
      p.value(0)?;
      out.push((key, &text[start..p.i]));
      p.ws();
      if p.eat(b'}') {
        break;
      }

      p.expect(b',', ", or }")?;
    }
  }

  p.ws();
  match p.i == p.s.len() {
    true => Ok(out),
    false => Err(p.error("nothing after the object")),
  }
}

/// How deep arrays and objects nest before the parser gives up, rather than its stack.
const DEPTH_MAX: usize = 64;

/// A JSON parser, by RFC 8259, that only checks the text, and decodes object keys.
struct Parser<'a> {
  s: &'a [u8],
  i: usize,
}

impl Parser<'_> {
  fn error(&self, what: &str) -> String {
    let before = String::from_utf8_lossy(&self.s[..self.i]);
    let line = before.matches('\n').count() + 1;
    let column = before.rsplit('\n').next().unwrap_or_default().chars().count() + 1;
    format!("line {line}, column {column}: expected {what}")
  }

  fn peek(&self) -> Option<u8> {
    self.s.get(self.i).copied()
  }

  fn eat(&mut self, b: u8) -> bool {
    let ate = self.peek() == Some(b);
    self.i += ate as usize;
    ate
  }

  fn expect(&mut self, b: u8, what: &str) -> Result<(), String> {
    if self.eat(b) { Ok(()) } else { Err(self.error(what)) }
  }

  fn ws(&mut self) {
    while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
      self.i += 1;
    }
  }

  fn value(&mut self, depth: usize) -> Result<(), String> {
    if depth == DEPTH_MAX {
      return Err(self.error(&format!("at most {DEPTH_MAX} arrays and objects in each other")));
    }

    match self.peek() {
      Some(b'{') => self.list(b'}', |p| {
        p.string()?;
        p.ws();
        p.expect(b':', ":")?;
        p.ws();
        p.value(depth + 1)
      }),
      Some(b'[') => self.list(b']', |p| p.value(depth + 1)),
      Some(b'"') => self.string().map(|_| ()),
      Some(b'-' | b'0'..=b'9') => self.number(),
      _ => {
        for word in ["true", "false", "null"] {
          if self.s[self.i..].starts_with(word.as_bytes()) {
            self.i += word.len();
            return Ok(());
          }
        }

        Err(self.error("a value"))
      }
    }
  }

  /// An array or object: its items by `item`, between commas, until `end`.
  fn list(
    &mut self,
    end: u8,
    mut item: impl FnMut(&mut Self) -> Result<(), String>,
  ) -> Result<(), String> {
    self.i += 1;
    self.ws();
    if self.eat(end) {
      return Ok(());
    }

    let more = format!(", or {}", end as char);
    loop {
      self.ws();
      item(self)?;
      self.ws();
      if self.eat(end) {
        return Ok(());
      }

      self.expect(b',', &more)?;
    }
  }

  fn string(&mut self) -> Result<String, String> {
    self.expect(b'"', "a string in double quotes")?;
    let mut out = Vec::new();
    loop {
      let Some(b) = self.peek() else { return Err(self.error("\" to end the string")) };
      self.i += 1;
      match b {
        b'"' => return Ok(String::from_utf8_lossy(&out).into_owned()),
        b'\\' => {
          let c = match self.peek() {
            Some(b'u') => {
              let hex =
                self.s.get(self.i + 1..self.i + 5).and_then(|x| std::str::from_utf8(x).ok());
              let Some(n) = hex.and_then(|x| u32::from_str_radix(x, 16).ok()) else {
                return Err(self.error("4 hex digits after \\u"));
              };

              self.i += 4;
              char::from_u32(n).unwrap_or(char::REPLACEMENT_CHARACTER)
            }
            Some(b'"') => '"',
            Some(b'\\') => '\\',
            Some(b'/') => '/',
            Some(b'b') => '\u{8}',
            Some(b'f') => '\u{c}',
            Some(b'n') => '\n',
            Some(b'r') => '\r',
            Some(b't') => '\t',
            _ => return Err(self.error("an escape: \\\" \\\\ \\/ \\b \\f \\n \\r \\t \\u")),
          };

          self.i += 1;
          out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
        }
        0x00..=0x1f => {
          self.i -= 1;
          return Err(self.error("no control character in a string: \\n, \\t"));
        }
        _ => out.push(b),
      }
    }
  }

  fn number(&mut self) -> Result<(), String> {
    let digits = |p: &mut Self| {
      let start = p.i;
      while matches!(p.peek(), Some(b'0'..=b'9')) {
        p.i += 1;
      }

      match p.i > start {
        true => Ok(()),
        false => Err(p.error("a digit")),
      }
    };

    self.eat(b'-');
    if !self.eat(b'0') {
      digits(self)?;
    }

    if self.eat(b'.') {
      digits(self)?;
    }

    if self.eat(b'e') || self.eat(b'E') {
      let _ = self.eat(b'+') || self.eat(b'-');
      digits(self)?;
    }

    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn json_members() {
    let text = r#" {
      "insecure-registries": ["myreg.local:5000", "10.0.0.0/8"],
      "log-opts": {"max-size": "10m", "x": [1, -2.5e+3, 0.1, true, false, null, {}, []]},
      "de\u0062ug" : true,
      "ж\"\\\/\b\f\n\r\t": "a\u00e9"
    } "#;
    let got = members(text).unwrap();
    let keys: Vec<&str> = got.iter().map(|x| x.0.as_str()).collect();
    assert_eq!(keys, ["insecure-registries", "log-opts", "debug", "ж\"\\/\u{8}\u{c}\n\r\t"]);
    assert_eq!(got[0].1, r#""insecure-registries": ["myreg.local:5000", "10.0.0.0/8"]"#);
    assert_eq!(got[2].1, r#""de\u0062ug" : true"#);
    assert_eq!(members("{}").unwrap(), []);
    assert_eq!(members(" { } \n").unwrap(), []);
  }

  #[test]
  fn json_errors_say_where() {
    for (text, want) in [
      ("", "line 1, column 1: expected { at the start: daemon.json is an object"),
      ("[]", "line 1, column 1: expected { at the start"),
      ("{\n  \"a\": [1,]\n}", "line 2, column 11: expected a value"),
      ("{\"a\": 1,}", "line 1, column 9: expected a string in double quotes"),
      ("{\"a\": 1 \"b\": 2}", "line 1, column 9: expected , or }"),
      ("{\"a\" 1}", "line 1, column 6: expected :"),
      ("{\"a\": 1} x", "line 1, column 10: expected nothing after the object"),
      ("{\"ж\": tru}", "line 1, column 7: expected a value"),
      ("{\"a\": \"b}", "line 1, column 10: expected \" to end the string"),
      ("{\"a\": \"\\x\"}", "line 1, column 9: expected an escape"),
      ("{\"a\": \"\\u12\"}", "line 1, column 9: expected 4 hex digits"),
      ("{\"a\": \"b\nc\"}", "line 1, column 9: expected no control character"),
      ("{\"a\": 01}", "line 1, column 8: expected , or }"),
      ("{\"a\": 1.}", "line 1, column 9: expected a digit"),
      ("{\"a\": -}", "line 1, column 8: expected a digit"),
      ("{\"a\": 1e}", "line 1, column 9: expected a digit"),
      ("{\"a\": [1 2]}", "line 1, column 10: expected , or ]"),
      ("{\"a\": {\"b\" 1}}", "line 1, column 12: expected :"),
      ("{'a': 1}", "line 1, column 2: expected a string"),
    ] {
      let e = members(text).unwrap_err();
      assert!(e.starts_with(want), "{text:?}: {e}");
    }

    let deep = format!("{{\"a\": {}{}}}", "[".repeat(100), "]".repeat(100));
    assert!(members(&deep).unwrap_err().contains("at most 64"));
  }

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
