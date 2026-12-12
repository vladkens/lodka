// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! lodka's Docker context: the file the Docker CLI reads a context from, pointing at the VM's
//! Docker socket, made the current one as `colima start` makes its own, so `docker` talks to the
//! VM in every shell without DOCKER_HOST.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::{env, fs, io};

use crate::bad;

pub const NAME: &str = "lodka";
/// The SHA-256 of the name: the Docker CLI keeps a context in a folder named so.
const DIR: &str = "7e97b581531023244583ca8a0c7541342c2cf9d6deb417f702bdb2db9cb481b1";

/// Adds the context, or points it at `sock` again; a file already right is left alone.
pub fn add(sock: &Path) -> io::Result<()> {
  write(&docker_dir().join("contexts/meta").join(DIR), &meta(sock)?)
}

/// Makes the context Docker's current one with the Docker CLI, `docker context use`: the CLI
/// rewrites its own config.json, whose other keys (credentials, plugins) are none of lodka's.
/// NotFound: no Docker CLI.
pub fn make_current() -> io::Result<()> {
  let out = Command::new("docker").args(["context", "use", NAME]).output()?;
  if out.status.success() {
    return Ok(());
  }

  let err = String::from_utf8_lossy(&out.stderr);
  Err(bad(format!("docker context use {NAME}: {}", err.trim())))
}

/// The context Docker uses in a shell with no DOCKER_HOST or DOCKER_CONTEXT; None with no Docker
/// CLI.
pub fn current() -> Option<String> {
  let mut c = Command::new("docker");
  c.args(["context", "show"]).env_remove("DOCKER_HOST").env_remove("DOCKER_CONTEXT");
  let out = c.output().ok()?;
  out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The variable of this shell that sends Docker past the current context to another one, if
/// any: DOCKER_HOST at another socket, else DOCKER_CONTEXT naming another context.
pub fn overridden(sock: &Path) -> Option<&'static str> {
  let var = |x| env::var(x).ok().filter(|x| !x.is_empty());
  overrides(var("DOCKER_HOST").as_deref(), var("DOCKER_CONTEXT").as_deref(), sock)
}

/// As the Docker CLI picks: DOCKER_HOST first, then DOCKER_CONTEXT, then the current context.
fn overrides(host: Option<&str>, context: Option<&str>, sock: &Path) -> Option<&'static str> {
  if let Some(x) = host {
    return (Path::new(x.strip_prefix("unix://").unwrap_or(x)) != sock).then_some("DOCKER_HOST");
  }

  context.filter(|x| *x != NAME).map(|_| "DOCKER_CONTEXT")
}

fn write(dir: &Path, meta: &str) -> io::Result<()> {
  let path = dir.join("meta.json");
  if fs::read(&path).is_ok_and(|x| x == meta.as_bytes()) {
    return Ok(());
  }

  // Through a rename, so the Docker CLI never reads half a file.
  fs::create_dir_all(dir)?;
  let tmp = dir.join(".meta.json.lodka");
  fs::write(&tmp, meta)?;
  fs::rename(&tmp, &path)
}

/// The Docker CLI's config folder: $DOCKER_CONFIG, else ~/.docker.
pub fn docker_dir() -> PathBuf {
  match env::var_os("DOCKER_CONFIG") {
    Some(x) if !x.is_empty() => PathBuf::from(x),
    _ => PathBuf::from(env::var_os("HOME").unwrap_or_default()).join(".docker"),
  }
}

/// The context's metadata, as `docker context create` writes it.
fn meta(sock: &Path) -> io::Result<String> {
  let sock = sock.to_str().ok_or_else(|| bad("Docker's socket: a path that isn't UTF-8"))?;
  let host = json(&format!("unix://{sock}"));
  let endpoint = format!(r#"{{"Host":{host},"SkipTLSVerify":false}}"#);
  let desc = r#"{"Description":"lodka"}"#;
  Ok(format!(r#"{{"Name":"{NAME}","Metadata":{desc},"Endpoints":{{"docker":{endpoint}}}}}"#))
}

/// A JSON string.
fn json(s: &str) -> String {
  let mut out = String::from('"');
  for c in s.chars() {
    match c {
      '"' | '\\' => out.extend(['\\', c]),
      c if c < ' ' => out += &format!("\\u{:04x}", c as u32),
      c => out.push(c),
    }
  }

  out.push('"');
  out
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn writes_the_docker_cli_metadata() {
    let meta = meta(Path::new("/Users/me/.local/state/lodka/docker.sock")).unwrap();
    assert_eq!(
      meta,
      concat!(
        r#"{"Name":"lodka","Metadata":{"Description":"lodka"},"Endpoints":{"docker":"#,
        r#"{"Host":"unix:///Users/me/.local/state/lodka/docker.sock","SkipTLSVerify":false}}}"#
      )
    );
    assert_eq!(json("a\"b\\c\nd"), r#""a\"b\\c\u000ad""#);
  }

  #[test]
  fn names_what_overrides_the_context() {
    let sock = Path::new("/Users/me/.local/state/lodka/docker.sock");
    let ours = "unix:///Users/me/.local/state/lodka/docker.sock";
    let colima = "unix:///Users/me/.colima/default/docker.sock";
    for (host, context, want) in [
      (None, None, None),
      (Some(ours), None, None),
      (Some(ours), Some("orbstack"), None),
      (Some(colima), None, Some("DOCKER_HOST")),
      (Some(colima), Some("lodka"), Some("DOCKER_HOST")),
      (None, Some("lodka"), None),
      (None, Some("orbstack"), Some("DOCKER_CONTEXT")),
    ] {
      assert_eq!(overrides(host, context, sock), want, "{host:?} {context:?}");
    }
  }

  #[test]
  fn rewrites_only_a_changed_file() {
    let dir = env::temp_dir().join(format!("lodka-context-{}", std::process::id()));
    let path = dir.join("meta.json");
    write(&dir, "one").unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "one");

    let before = fs::metadata(&path).unwrap().modified().unwrap();
    write(&dir, "one").unwrap();
    assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), before);
    write(&dir, "two").unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "two");
    fs::remove_dir_all(&dir).unwrap();
  }
}
