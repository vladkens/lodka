// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! The command line.

use std::io;

use crate::{bad, ui};

/// `lodka help`: the commands, a line each; Docker, the folders and the files are in the readme.
pub fn help() -> String {
  let (b, c) = (|x: &str| ui::bold(x), |x: &str| ui::cmd(x));
  let cmds = [
    ("start", format!("Start the VM; sizes with {}", c("--cpus N --memory GiB --disk GiB"))),
    ("stop", "Stop the VM".to_string()),
    ("status", "Show the VM's state, sizes and folders".into()),
    ("ssh", "Open a shell in the VM".into()),
    ("box", "Run an agent in a VM of this repository's own; see the readme".into()),
    ("delete", "Delete the VM's disk with its images and volumes, and its sizes".into()),
    ("version", "Show lodka's version".into()),
  ];
  let cmds: Vec<String> =
    cmds.iter().map(|(name, what)| format!("  {} {what}", c(&format!("{name:<8}")))).collect();

  format!(
    "{} {}: a small, fast Docker VM for Apple silicon Macs\n\n{} lodka <command>\n\n{}\n{}\n\n\
     Docs: {}",
    b("lodka"),
    env!("CARGO_PKG_VERSION"),
    b("Usage:"),
    b("Commands:"),
    cmds.join("\n"),
    env!("CARGO_PKG_REPOSITORY"),
  )
}

/// Docker's commands, which a person may try as lodka's: `lodka ps`. Not those lodka could mean
/// too (`restart`, `rm`, `kill`).
const DOCKER: &str = "attach build buildx compose container cp create exec image images info inspect \
                      login logs network ps pull push run stats system tag top volume";

#[derive(Debug, PartialEq)]
pub enum Cmd {
  Help,
  Version,
  Start {
    cpus: Option<u32>,
    memory: Option<u32>,
    disk: Option<u32>,
  },
  Stop {
    force: bool,
  },
  Status,
  Ssh {
    cmd: Vec<String>,
  },
  Delete {
    force: bool,
  },
  Box(BoxCmd),
  /// The process that runs the VM, started by `start`.
  Vm,
}

/// `lodka box`'s: a command to run in the box, or one of these first.
#[derive(Debug, PartialEq)]
pub enum BoxCmd {
  Run(Vec<String>),
  Fetch,
  Stop { name: Option<String>, force: bool },
  Delete { name: Option<String>, force: bool },
  Key(String),
}

impl BoxCmd {
  fn parse(mut args: Vec<String>) -> io::Result<Cmd> {
    let Some(first) = args.first().cloned() else { return Ok(Cmd::Box(BoxCmd::Run(args))) };
    let rest = args.split_off(1);
    // A box by its name, as `lodka status` lists it, and --force.
    let named = |what: &str| -> io::Result<(Option<String>, bool)> {
      let (flags, names): (Vec<&String>, Vec<&String>) =
        rest.iter().partition(|x| matches!(x.as_str(), "-f" | "--force"));
      let valid = |x: &str| {
        let chars = x.bytes().all(|c| matches!(c, b'a'..=b'z' | b'0'..=b'9' | b'-'));
        chars && !x.is_empty() && !x.starts_with('-')
      };

      match names[..] {
        [] => Ok((None, !flags.is_empty())),
        [x] if valid(x) => Ok((Some(x.clone()), !flags.is_empty())),
        _ => Err(bad(format!("box {what} [NAME] [-f]: unexpected {}", rest.join(" ")))),
      }
    };

    let cmd = match first.as_str() {
      "--" => BoxCmd::Run(rest),
      "-h" | "--help" | "help" => return Ok(Cmd::Help),
      "fetch" if rest.is_empty() => BoxCmd::Fetch,
      "fetch" => return Err(bad(format!("box fetch: unexpected {}", rest.join(" ")))),
      "stop" => {
        let (name, force) = named("stop")?;
        BoxCmd::Stop { name, force }
      }
      "delete" => {
        let (name, force) = named("delete")?;
        BoxCmd::Delete { name, force }
      }
      "key" => match &rest[..] {
        [name] if crate::gateway::valid_name(name) => BoxCmd::Key(name.clone()),
        _ => return Err(bad("box key NAME: an API's name, the key from stdin")),
      },
      _ => BoxCmd::Run([vec![first], rest].concat()),
    };

    Ok(Cmd::Box(cmd))
  }
}

impl Cmd {
  pub fn parse(args: impl IntoIterator<Item = String>) -> io::Result<Cmd> {
    let mut args = args.into_iter();
    let Some(cmd) = args.next() else { return Ok(Cmd::Help) };
    let mut rest: Vec<String> = args.collect();

    if DOCKER.split_whitespace().any(|x| x == cmd) {
      let line = format!("{cmd} {}", rest.join(" "));
      let line = line.trim_end();
      return Err(bad(format!("unknown command {cmd}: lodka runs Docker, so run docker {line}")));
    }

    if cmd == "box" {
      return BoxCmd::parse(rest);
    }

    if cmd == "ssh" {
      if rest.first().is_some_and(|x| x == "--") {
        rest.remove(0);
      }

      return Ok(Cmd::Ssh { cmd: rest });
    }

    let mut flags = Vec::new();
    let mut it = rest.into_iter();
    while let Some(x) = it.next() {
      match x.as_str() {
        "--cpus" | "--memory" | "--disk" => {
          let value = it.next().ok_or_else(|| bad(format!("{x}: no value given")))?;
          flags.push((x, Some(value)));
        }
        "--force" | "-f" | "-h" | "--help" => flags.push((x, None)),
        _ if x.starts_with('-') => return Err(bad(format!("unknown flag {x}"))),
        _ => return Err(bad(format!("{cmd}: unexpected argument {x}"))),
      }
    }

    let help = |x: &str| ["help", "-h", "--help"].contains(&x);
    if help(&cmd) || flags.iter().any(|(x, _)| help(x)) {
      return Ok(Cmd::Help);
    }

    let force = flags.iter().any(|(x, _)| x == "--force" || x == "-f");
    let number = |name: &str| -> io::Result<Option<u32>> {
      let Some((_, Some(x))) = flags.iter().find(|(x, _)| x == name) else { return Ok(None) };
      match x.parse() {
        Ok(0) | Err(_) => Err(bad(format!("{name}: not a positive number: {x}"))),
        Ok(n) => Ok(Some(n)),
      }
    };

    let cmd = match cmd.as_str() {
      "-V" | "--version" | "version" => Cmd::Version,
      "start" => {
        Cmd::Start { cpus: number("--cpus")?, memory: number("--memory")?, disk: number("--disk")? }
      }
      "stop" => Cmd::Stop { force },
      "status" => Cmd::Status,
      "delete" => Cmd::Delete { force },
      "_vm" => Cmd::Vm,
      _ => return Err(bad(format!("unknown command {cmd}: see lodka help"))),
    };

    Ok(cmd)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn args(line: &str) -> io::Result<Cmd> {
    Cmd::parse(line.split_whitespace().map(String::from))
  }

  #[test]
  fn commands() {
    assert_eq!(args("").unwrap(), Cmd::Help);
    assert_eq!(args("start --help").unwrap(), Cmd::Help);
    assert_eq!(args("--version").unwrap(), Cmd::Version);
    assert_eq!(args("start").unwrap(), Cmd::Start { cpus: None, memory: None, disk: None });
    assert_eq!(
      args("start --cpus 4 --memory 8 --disk 100").unwrap(),
      Cmd::Start { cpus: Some(4), memory: Some(8), disk: Some(100) }
    );
    assert_eq!(args("stop -f").unwrap(), Cmd::Stop { force: true });
    assert_eq!(args("delete").unwrap(), Cmd::Delete { force: false });
    assert_eq!(args("ssh").unwrap(), Cmd::Ssh { cmd: vec![] });
    assert_eq!(args("ssh -- ls -la").unwrap(), Cmd::Ssh { cmd: vec!["ls".into(), "-la".into()] });
    assert_eq!(args("ssh uname -a").unwrap(), Cmd::Ssh { cmd: vec!["uname".into(), "-a".into()] });
  }

  #[test]
  fn box_commands() {
    let run = |x: &[&str]| Cmd::Box(BoxCmd::Run(x.iter().map(|x| x.to_string()).collect()));
    assert_eq!(args("box").unwrap(), run(&[]));
    assert_eq!(args("box claude --resume").unwrap(), run(&["claude", "--resume"]));
    assert_eq!(args("box -- stop -f").unwrap(), run(&["stop", "-f"]));
    assert_eq!(args("box ls -la").unwrap(), run(&["ls", "-la"]));
    assert_eq!(args("box fetch").unwrap(), Cmd::Box(BoxCmd::Fetch));
    assert_eq!(args("box key openai").unwrap(), Cmd::Box(BoxCmd::Key("openai".into())));
    assert_eq!(args("box --help").unwrap(), Cmd::Help);

    let stop =
      |name: Option<&str>, force| Cmd::Box(BoxCmd::Stop { name: name.map(Into::into), force });
    assert_eq!(args("box stop").unwrap(), stop(None, false));
    assert_eq!(args("box stop lodka-1a2b3c4d -f").unwrap(), stop(Some("lodka-1a2b3c4d"), true));
    let delete = Cmd::Box(BoxCmd::Delete { name: None, force: true });
    assert_eq!(args("box delete --force").unwrap(), delete);

    let bad = ["box fetch x", "box stop a b", "box stop ../x", "box delete A", "box stop -x"];
    for x in bad.into_iter().chain(["box key", "box key a b", "box key ../x"]) {
      assert!(args(x).is_err(), "{x}");
    }

    // An unset variable's: not every box.
    assert!(Cmd::parse(["box", "delete", "", "-f"].map(String::from)).is_err());
  }

  #[test]
  fn a_docker_command_says_to_run_it_with_docker() {
    let err = args("ps -a").unwrap_err().to_string();
    assert_eq!(err, "unknown command ps: lodka runs Docker, so run docker ps -a");
    assert_eq!(args("nope").unwrap_err().to_string(), "unknown command nope: see lodka help");
  }

  #[test]
  fn errors() {
    for x in
      ["nope", "start --cpus", "start --cpus 0", "start --memory lots", "stop now", "stop --x"]
    {
      assert!(args(x).is_err(), "{x}");
    }

    // An unset variable's: not every box.
    assert!(Cmd::parse(["box", "delete", "", "-f"].map(String::from)).is_err());
  }

  #[test]
  fn help_fits_80_columns() {
    // What the terminal shows: a color's codes take no column.
    let mut text = String::new();
    let mut code = false;
    for x in help().chars() {
      match x {
        '\x1b' => code = true,
        'm' if code => code = false,
        _ if !code => text.push(x),
        _ => {}
      }
    }

    assert!(text.starts_with(&format!("lodka {}: ", env!("CARGO_PKG_VERSION"))));
    for x in text.lines() {
      assert!(x.chars().count() <= 80, "wider than 80 columns: {x}");
    }
  }
}
