// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! The wire between lodka on the Mac and lodka-guest in its VM: vsock ports, control lines and
//! the shared folders on the kernel command line.

use std::time::{SystemTime, UNIX_EPOCH};

/// The guest dials this at boot; control lines go both ways over it.
pub const CONTROL_PORT: u32 = 1024;
/// The host dials this for each Docker API connection; the guest joins it to dockerd's socket.
pub const DOCKER_PORT: u32 = 1025;
/// The host dials this for each connection to a forwarded port, and first sends the address it
/// came to as a line, `127.0.0.1:8080` or `[::1]:8080`; the guest joins it to that port on its
/// loopback of the same family, else the other one's.
pub const FORWARD_PORT: u32 = 1026;

/// One line on the control channel. Host to guest: `Time`, `Key`, `Poweroff`, `Bound`; guest
/// to host: `Hello`, `Addr`, `Docker`, `Ports`, `Bind`.
#[derive(Debug, Clone, PartialEq)]
pub enum Ctl {
  /// The Mac's clock, as seconds and nanoseconds since the epoch.
  Time {
    secs: u64,
    nanos: u32,
  },
  /// An `authorized_keys` line for root's SSH login.
  Key(String),
  Poweroff,
  Hello {
    version: String,
  },
  /// The guest's IPv4 address on the shared network, once DHCP gave it one.
  Addr(String),
  /// dockerd answers on its socket.
  Docker,
  /// The TCP ports the guest listens on for every address or the loopback, sorted.
  Ports(Vec<u16>),
  /// A port dockerd publishes, before it starts the container: the Mac listens on it now.
  Bind(u16),
  /// The answer to `Bind`: no error once the Mac listens on the port, else why it can't.
  Bound {
    port: u16,
    error: Option<String>,
  },
}

impl Ctl {
  /// A `Time` with the clock now.
  pub fn now() -> Ctl {
    let t = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    Ctl::Time { secs: t.as_secs(), nanos: t.subsec_nanos() }
  }

  pub fn parse(line: &str) -> Option<Ctl> {
    let line = line.trim_end();
    let (cmd, arg) = line.split_once(' ').unwrap_or((line, ""));
    let rep = match cmd {
      "time" => {
        let (secs, nanos) = arg.split_once('.')?;
        Ctl::Time { secs: secs.parse().ok()?, nanos: nanos.parse().ok()? }
      }
      "key" => Ctl::Key(arg.to_string()),
      "poweroff" => Ctl::Poweroff,
      "hello" => Ctl::Hello { version: arg.to_string() },
      "addr" if !arg.is_empty() => Ctl::Addr(arg.to_string()),
      "docker" => Ctl::Docker,
      "ports" => Ctl::Ports(arg.split_whitespace().map(|x| x.parse().ok()).collect::<Option<_>>()?),
      "bind" => Ctl::Bind(arg.parse().ok()?),
      "bound" => {
        let (port, error) = arg.split_once(' ').unwrap_or((arg, ""));
        let error = (!error.is_empty()).then(|| error.to_string());
        Ctl::Bound { port: port.parse().ok()?, error }
      }
      _ => return None,
    };

    Some(rep)
  }
}

impl std::fmt::Display for Ctl {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      Ctl::Time { secs, nanos } => write!(f, "time {secs}.{nanos:09}"),
      Ctl::Key(key) => write!(f, "key {key}"),
      Ctl::Poweroff => write!(f, "poweroff"),
      Ctl::Hello { version } => write!(f, "hello {version}"),
      Ctl::Addr(addr) => write!(f, "addr {addr}"),
      Ctl::Docker => write!(f, "docker"),
      Ctl::Ports(ports) => {
        let ports: Vec<_> = ports.iter().map(|x| x.to_string()).collect();
        write!(f, "ports {}", ports.join(" "))
      }
      Ctl::Bind(port) => write!(f, "bind {port}"),
      Ctl::Bound { port, error: None } => write!(f, "bound {port}"),
      // One line, whatever the error says.
      Ctl::Bound { port, error: Some(e) } => write!(f, "bound {port} {}", e.replace('\n', " ")),
    }
  }
}

// MARK: Shared folders

/// The kernel command line's word with the Mac folders' mount paths, in hex (a path may have
/// spaces and commas), in the order of the virtio-fs devices: the one tagged `share_tag(i)` is
/// mounted at the i-th. Empty when nothing is shared.
pub fn shares_arg(paths: &[&str]) -> String {
  if paths.is_empty() {
    return String::new();
  }

  let hex: Vec<String> =
    paths.iter().map(|x| x.bytes().map(|b| format!("{b:02x}")).collect()).collect();
  format!("lodka.share={}", hex.join(","))
}

/// The mount paths `shares_arg` put on the command line; one that doesn't decode is left out.
pub fn shares(cmdline: &str) -> Vec<String> {
  let Some(arg) = cmdline.split_whitespace().find_map(|x| x.strip_prefix("lodka.share=")) else {
    return Vec::new();
  };

  arg.split(',').filter_map(unhex).collect()
}

fn unhex(s: &str) -> Option<String> {
  if s.is_empty() || !s.len().is_multiple_of(2) {
    return None;
  }

  let bytes = (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok());
  String::from_utf8(bytes.collect::<Option<Vec<u8>>>()?).ok()
}

/// The tag of the virtio-fs device with Rosetta's folder, which runs x86-64 programs; the kernel
/// command line has `ROSETTA_ARG` when the VM has it.
pub const ROSETTA_TAG: &str = "rosetta";
pub const ROSETTA_ARG: &str = "lodka.rosetta";

/// The tag of the virtio-fs device for the i-th shared folder.
pub fn share_tag(i: usize) -> String {
  format!("lodka-share{i}")
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn shares_on_the_command_line() {
    let paths = ["/Users/me", "/Volumes/My Disk, 2", "/Users/me/Проекты"];
    let arg = shares_arg(&paths);
    assert!(!arg.contains(' ') && arg.starts_with("lodka.share=2f55736572732f6d65,"));
    assert_eq!(shares(&format!("console=hvc0 {arg} quiet")), paths);
    assert_eq!(shares_arg(&[]), "");
    assert!(shares("console=hvc0 quiet").is_empty());
    assert_eq!(shares("lodka.share=2f78,zz,2f7,,2f79"), ["/x", "/y"]);
    assert!(share_tag(15).len() <= 36);
  }

  #[test]
  fn ctl_lines_round_trip() {
    let cases = [
      Ctl::Time { secs: 1_700_000_000, nanos: 5 },
      Ctl::Key("ssh-ed25519 AAAA lodka".into()),
      Ctl::Poweroff,
      Ctl::Hello { version: "0.1.0".into() },
      Ctl::Addr("192.168.64.2".into()),
      Ctl::Docker,
      Ctl::Ports(vec![80, 443, 8080]),
      Ctl::Ports(vec![]),
      Ctl::Bind(8080),
      Ctl::Bound { port: 8080, error: None },
      Ctl::Bound { port: 80, error: Some("the Mac's 127.0.0.1:80: Address in use".into()) },
    ];
    for x in cases {
      assert_eq!(Ctl::parse(&format!("{x}\n")), Some(x));
    }
  }

  #[test]
  fn ctl_rejects_garbage() {
    for x in ["", "nope", "addr", "time 12", "ports 80 http", "bind", "bind 70000", "bound x"] {
      assert_eq!(Ctl::parse(x), None, "{x}");
    }
  }
}
