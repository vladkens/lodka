// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! What `lodka start` fixes in the Docker CLI's config.json that another Docker left behind: a
//! credentials helper that is gone, as Docker Desktop's `desktop` is once Docker Desktop is, and
//! Homebrew's `compose` and `buildx`, which the CLI finds only when the file names their folder.
//! The file goes back as the Docker CLI writes it, which `docker context use` in `lodka start` has
//! just done.

use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::{env, fs, io};

use serde::Serialize;
use serde_json::Value;
use serde_json::ser::PrettyFormatter;

use crate::bad;

/// Docker Desktop's credentials helper, which keeps logins in the Mac's Keychain.
const DESKTOP: &str = "desktop";
/// The Keychain's own helper, from Homebrew's docker-credential-helper: its `get` finds a login
/// by the registry's address, whoever stored it.
const KEYCHAIN: &str = "osxkeychain";
/// The plugins `docker compose` and `docker build` need, and Homebrew's formula of each.
const PLUGINS: [(&str, &str); 2] = [("compose", "docker-compose"), ("buildx", "docker-buildx")];
/// Where the Docker CLI looks for plugins after cliPluginsExtraDirs and its own folder's
/// cli-plugins: docker/cli's `defaultSystemPluginDirs` on Unix.
const SYSTEM_PLUGINS: [&str; 4] = [
  "/usr/local/lib/docker/cli-plugins",
  "/usr/local/libexec/docker/cli-plugins",
  "/usr/lib/docker/cli-plugins",
  "/usr/libexec/docker/cli-plugins",
];

/// What lodka changed in config.json and what it couldn't fix, for the person.
#[derive(Debug, Default, PartialEq)]
pub struct Said {
  pub changed: Vec<String>,
  pub missing: Vec<String>,
}

/// Fixes config.json in the Docker CLI's folder `dir`, as the Mac has it now.
pub fn fix(dir: &Path) -> io::Result<Said> {
  let path = dir.join("config.json");
  let text = match fs::read_to_string(&path) {
    Ok(x) => x,
    Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
    Err(e) => return Err(io::Error::new(e.kind(), format!("{}: {e}", path.display()))),
  };

  let mac = Mac {
    helper: &|name| on_path(&format!("docker-credential-{name}")),
    plugin: &|dir, name| executable(&Path::new(dir).join(format!("docker-{name}"))),
    own: dir.join("cli-plugins").to_string_lossy().into_owned(),
    brew: brew_plugins().to_string_lossy().into_owned(),
  };

  let (new, said) = plan(&text, &mac).map_err(|e| bad(format!("{}: {e}", path.display())))?;
  if let Some(new) = new {
    write(&path, &new)?;
  }

  Ok(said)
}

/// What `plan` asks of the Mac.
struct Mac<'a> {
  /// Whether `docker-credential-NAME` is on the PATH.
  helper: &'a dyn Fn(&str) -> bool,
  /// Whether a folder has the plugin `docker-NAME`.
  plugin: &'a dyn Fn(&str, &str) -> bool,
  /// The CLI's own plugin folder, in its config folder.
  own: String,
  /// Homebrew's plugin folder.
  brew: String,
}

/// config.json's text with lodka's fixes, None when it has none, and what to tell the person.
fn plan(text: &str, mac: &Mac) -> Result<(Option<String>, Said), String> {
  let text = if text.trim().is_empty() { "{}" } else { text };
  // Of a duplicated key the last stays, as the Docker CLI's Go decoder takes it.
  let mut config = match serde_json::from_str(text).map_err(|e| e.to_string())? {
    Value::Object(x) => x,
    _ => return Err("not a JSON object".into()),
  };

  let mut said = Said::default();
  let mut switched = Vec::new();

  // Logins: a helper that is gone fails every pull, and made old CLIs send them to Docker Hub.
  if let Some(v) = config.get_mut("credsStore") {
    helper("credsStore".into(), v, mac, &mut said, &mut switched);
  }

  if let Some(Value::Object(registries)) = config.get_mut("credHelpers") {
    for (registry, v) in registries {
      helper(format!("credHelpers' {registry}"), v, mac, &mut said, &mut switched);
    }
  }

  if !switched.is_empty() {
    said.changed.push(format!(
      "{} from Docker Desktop's helper, which is gone, to {KEYCHAIN}: the Mac's Keychain, where \
       Docker Desktop kept your logins",
      switched.join(" and ")
    ));
  }

  // Plugins: Homebrew's folder is one the CLI looks in only when config.json names it.
  let dirs: Vec<&str> = match config.get("cliPluginsExtraDirs") {
    Some(Value::Array(x)) => x.iter().filter_map(Value::as_str).collect(),
    _ => Vec::new(),
  };

  let searched: Vec<&str> =
    dirs.into_iter().chain([mac.own.as_str()]).chain(SYSTEM_PLUGINS).collect();
  let lost: Vec<_> =
    PLUGINS.into_iter().filter(|(x, _)| !searched.iter().any(|d| (mac.plugin)(d, x))).collect();
  let (found, gone): (Vec<_>, Vec<_>) =
    lost.into_iter().partition(|&(x, _)| (mac.plugin)(&mac.brew, x));
  if !found.is_empty() {
    match config.entry("cliPluginsExtraDirs").or_insert_with(|| Value::Array(Vec::new())) {
      Value::Array(x) => x.push(mac.brew.as_str().into()),
      _ => return Err("cliPluginsExtraDirs isn't an array of folders".into()),
    }

    let names: Vec<&str> = found.iter().map(|x| x.0).collect();
    said.changed.push(format!(
      "cliPluginsExtraDirs got Homebrew's plugin folder, for docker {}",
      names.join(" and docker ")
    ));
  }

  if !gone.is_empty() {
    let names: Vec<&str> = gone.iter().map(|x| x.0).collect();
    let formulae: Vec<&str> = gone.iter().map(|x| x.1).collect();
    said.missing.push(format!(
      "no docker {}: brew install {}",
      names.join(" or docker "),
      formulae.join(" ")
    ));
  }

  if said.changed.is_empty() {
    return Ok((None, said));
  }

  // In the Docker CLI's own way of writing it: a tab a level, no newline at the end.
  let mut out = Vec::new();
  let mut json =
    serde_json::Serializer::with_formatter(&mut out, PrettyFormatter::with_indent(b"\t"));
  config.serialize(&mut json).map_err(|e| e.to_string())?;
  Ok((Some(String::from_utf8_lossy(&out).into_owned()), said))
}

/// Switches a login helper `v` that is gone from Docker Desktop's to the Keychain's, or says it
/// is missing.
fn helper(what: String, v: &mut Value, mac: &Mac, said: &mut Said, switched: &mut Vec<String>) {
  let Some(name) = v.as_str().filter(|x| !x.is_empty() && !(mac.helper)(x)) else {
    return;
  };

  if name == DESKTOP && (mac.helper)(KEYCHAIN) {
    *v = KEYCHAIN.into();
    switched.push(what);
  } else if name == DESKTOP {
    said.missing.push(format!(
      "{what} in config.json is Docker Desktop's docker-credential-desktop, which is gone, so \
       docker pull fails: brew install docker-credential-helper, then lodka start again"
    ));
  } else {
    said.missing.push(format!(
      "{what} in config.json names docker-credential-{name}, which isn't installed, so docker \
       pull fails"
    ));
  }
}

/// Homebrew's folder of Docker CLI plugins: its prefix's lib/docker/cli-plugins.
fn brew_plugins() -> PathBuf {
  let prefix = env::var_os("HOMEBREW_PREFIX").filter(|x| !x.is_empty());
  PathBuf::from(prefix.unwrap_or_else(|| "/opt/homebrew".into())).join("lib/docker/cli-plugins")
}

/// Whether a program of this name is on the PATH, as the Docker CLI looks a helper up.
fn on_path(name: &str) -> bool {
  let path = env::var_os("PATH").unwrap_or_default();
  env::split_paths(&path).any(|x| executable(&x.join(name)))
}

fn executable(path: &Path) -> bool {
  fs::metadata(path).is_ok_and(|x| x.is_file() && x.permissions().mode() & 0o111 != 0)
}

/// Writes config.json through a rename beside the file it is, past a link to it, with its mode.
/// The new file is the owner's only until it has that mode, as logins may be in it, and this
/// process's own, as another lodka start may write at the same time.
fn write(path: &Path, text: &str) -> io::Result<()> {
  let path = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
  let mode = fs::metadata(&path).map(|x| x.permissions().mode() & 0o7777).unwrap_or(0o600);
  let dir = path.parent().ok_or_else(|| bad("config.json in no folder"))?;
  fs::create_dir_all(dir)?;
  let tmp = dir.join(format!(".config.json.lodka-{}", std::process::id()));
  let _ = fs::remove_file(&tmp);
  let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
  let done = file
    .write_all(text.as_bytes())
    .and_then(|()| file.set_permissions(fs::Permissions::from_mode(mode)))
    .and_then(|()| fs::rename(&tmp, &path));
  if done.is_err() {
    let _ = fs::remove_file(&tmp);
  }

  done
}

#[cfg(test)]
mod tests {
  use super::*;

  const BREW: &str = "/opt/homebrew/lib/docker/cli-plugins";
  const OWN: &str = "/Users/me/.docker/cli-plugins";
  /// The plugins in the CLI's own folder, or in Homebrew's only.
  const THERE: [(&str, &str); 2] = [(OWN, "compose"), (OWN, "buildx")];
  const BOTH: [(&str, &str); 2] = [(BREW, "compose"), (BREW, "buildx")];

  /// A Mac with these helpers on the PATH and plugins in these folders, as (folder, name).
  fn plan_on(text: &str, helpers: &[&str], plugins: &[(&str, &str)]) -> (Option<Value>, Said) {
    let mac = Mac {
      helper: &|x| helpers.contains(&x),
      plugin: &|d, x| plugins.contains(&(d, x)),
      own: OWN.into(),
      brew: BREW.into(),
    };
    let (new, said) = plan(text, &mac).unwrap();
    (new.map(|x| serde_json::from_str(&x).unwrap()), said)
  }

  #[test]
  fn switches_docker_desktops_helper_to_the_keychains() {
    let text = r#"{"auths": {"r.io": {}}, "credsStore": "desktop", "currentContext": "lodka",
      "credHelpers": {"gcr.io": "gcloud", "r.io": "desktop"}}"#;
    let (new, said) = plan_on(text, &["osxkeychain", "gcloud"], &THERE);
    let want = text.replace("\"desktop\"", "\"osxkeychain\"");
    assert_eq!(new, Some(serde_json::from_str(&want).unwrap()));
    assert_eq!(said.changed.len(), 1);
    assert!(said.changed[0].starts_with("credsStore and credHelpers' r.io from Docker Desktop"));
    assert!(said.missing.is_empty());
    assert_eq!(plan_on(&want, &["osxkeychain", "gcloud"], &THERE), (None, Said::default()));
  }

  #[test]
  fn says_what_to_install_for_a_helper_it_cant_switch() {
    let text = r#"{"credsStore": "desktop", "credHelpers": {"gcr.io": "gcloud"}}"#;
    let (new, said) = plan_on(text, &[], &THERE);
    assert_eq!(new, None);
    assert!(said.missing[0].contains("brew install docker-credential-helper"));
    let gcr = "credHelpers' gcr.io in config.json names docker-credential-gcloud, which isn't \
               installed";
    assert!(said.missing[1].starts_with(gcr), "{}", said.missing[1]);
    // A helper that is there stays as it is.
    assert_eq!(plan_on(text, &["desktop", "gcloud"], &THERE), (None, Said::default()));
  }

  #[test]
  fn adds_homebrews_plugins_once() {
    let mac =
      Mac { helper: &|_| false, plugin: &|d, _| d == BREW, own: OWN.into(), brew: BREW.into() };
    let (new, said) = plan("{\"currentContext\": \"lodka\", \"x\": [1, {}]}", &mac).unwrap();
    // As the Docker CLI writes it: a tab a level, no newline at the end.
    let want = format!(
      "{{\n\t\"cliPluginsExtraDirs\": [\n\t\t\"{BREW}\"\n\t],\n\t\"currentContext\": \"lodka\",\n\t\"x\": \
       [\n\t\t1,\n\t\t{{}}\n\t]\n}}"
    );
    assert_eq!(new.as_deref(), Some(want.as_str()));
    assert_eq!(
      said.changed,
      ["cliPluginsExtraDirs got Homebrew's plugin folder, for docker compose and docker buildx"]
    );
    assert_eq!(plan_on(&want, &[], &BOTH), (None, Said::default()));

    // Into the array there, after what it names; an empty file or object gets the member.
    let new = plan_on(r#"{"cliPluginsExtraDirs": ["/x"], "a": 1}"#, &[], &BOTH).0;
    let want = format!(r#"{{"cliPluginsExtraDirs": ["/x", "{BREW}"], "a": 1}}"#);
    assert_eq!(new, Some(serde_json::from_str(&want).unwrap()));
    let ours = format!(r#"{{"cliPluginsExtraDirs": ["{BREW}"]}}"#);
    for text in ["", " {} \n", r#"{"cliPluginsExtraDirs": []}"#] {
      assert_eq!(plan_on(text, &[], &BOTH).0, Some(serde_json::from_str(&ours).unwrap()));
      // With nothing to add, nothing is written, an empty file staying one.
      assert_eq!(plan_on(text, &[], &THERE), (None, Said::default()));
    }
  }

  #[test]
  fn changes_the_last_of_a_key_as_docker_reads_it() {
    let text = r#"{"credsStore": "gone", "credsStore": "desktop"}"#;
    let (new, said) = plan_on(text, &["osxkeychain"], &THERE);
    assert_eq!(new, Some(serde_json::from_str(r#"{"credsStore": "osxkeychain"}"#).unwrap()));
    assert!(said.missing.is_empty());
  }

  #[test]
  fn leaves_plugins_the_cli_finds_and_names_the_missing() {
    let text = r#"{"cliPluginsExtraDirs": ["/Applications/Docker.app/x"]}"#;
    let found =
      [("/Applications/Docker.app/x", "compose"), ("/usr/local/lib/docker/cli-plugins", "buildx")];
    assert_eq!(plan_on(text, &[], &found), (None, Said::default()));

    let (new, said) = plan_on(text, &[], &[(BREW, "compose")]);
    assert!(new.unwrap().to_string().contains(BREW));
    assert_eq!(said.missing, ["no docker buildx: brew install docker-buildx"]);
    let said = plan_on("{}", &[], &[]).1;
    assert_eq!(
      said.missing,
      ["no docker compose or docker buildx: brew install docker-compose docker-buildx"]
    );
  }

  #[test]
  fn keeps_a_file_it_cant_read() {
    let mac =
      Mac { helper: &|_| false, plugin: &|_, _| false, own: String::new(), brew: BREW.into() };
    let err = plan("{\"a\": ", &mac).unwrap_err();
    assert!(err.contains("line 1 column"), "{err}");
    assert_eq!(plan("[]", &mac).unwrap_err(), "not a JSON object");
    let bad = r#"{"cliPluginsExtraDirs": "/x"}"#;
    let mac = Mac { plugin: &|d, _| d == BREW, ..mac };
    assert!(plan(bad, &mac).unwrap_err().contains("isn't an array"));
  }

  #[test]
  fn writes_past_a_link_with_the_files_mode() {
    let dir = env::temp_dir().join(format!("lodka-docker-config-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("dotfiles")).unwrap();
    let real = dir.join("dotfiles/config.json");
    fs::write(&real, "{}").unwrap();
    fs::set_permissions(&real, fs::Permissions::from_mode(0o640)).unwrap();
    std::os::unix::fs::symlink(&real, dir.join("config.json")).unwrap();

    write(&dir.join("config.json"), "{\"a\": 1}").unwrap();
    assert!(fs::symlink_metadata(dir.join("config.json")).unwrap().file_type().is_symlink());
    assert_eq!(fs::read_to_string(&real).unwrap(), "{\"a\": 1}");
    assert_eq!(fs::metadata(&real).unwrap().permissions().mode() & 0o777, 0o640);
    fs::remove_dir_all(&dir).unwrap();
  }
}
