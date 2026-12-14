// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! The wire between lodka on the Mac and lodka-guest in its VM: vsock ports, control lines, a UDP
//! port's datagrams, how long a power off takes, what the kernel command line tells the guest:
//! the shared folders, the Mac's time zone and the path of its Docker socket, which both sides
//! walk alike; the files lodka gives the guest at boot: dockerd's daemon.json and
//! certificates; and the Mac's answer to a name the guest looks up.

use std::io::{self, Read};
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};

/// The guest dials this at boot; control lines go both ways over it.
pub const CONTROL_PORT: u32 = 1024;
/// The host dials this for each Docker API connection; the guest joins it to dockerd's socket.
pub const DOCKER_PORT: u32 = 1025;
/// The host dials this for each connection to a forwarded port, and first sends the address it
/// came to as a line, `127.0.0.1:8080`, `[::1]:53/udp` or `192.168.1.20:8080` (agent.rs's
/// `forward`).
pub const FORWARD_PORT: u32 = 1026;
/// The longest first line of a connection to FORWARD_PORT.
pub const FORWARD_LINE_MAX: usize =
  "[ffff:ffff:ffff:ffff:ffff:ffff:255.255.255.255]:65535/udp".len();
/// The guest dials this once at boot, before dockerd starts, for the files lodka gives it
/// (`pack`); lodka sends them and closes.
pub const FILES_PORT: u32 = 1027;
/// The guest dials this for each connection a container makes to the Mac's address, and first
/// sends the port as a line; lodka connects to it on the Mac's loopback and answers a line, empty
/// once it did, else why not; then the connection's data.
pub const HOST_PORT: u32 = 1028;
/// The guest dials this for each connection to the SSH agent's socket in the VM; lodka joins it
/// to the Mac's agent.
pub const AGENT_PORT: u32 = 1029;
/// The guest dials this for each A or AAAA lookup a container or the guest makes, and sends a
/// `lookup_line`; lodka answers a `Lookup` line, from the Mac's resolver.
pub const DNS_PORT: u32 = 1030;

/// How long the guest gives dockerd to stop the containers as it powers off: systemd's default
/// stop timeout, which Docker's unit keeps. dockerd stops them all at once, each within its own
/// stop timeout (`--stop-timeout`, 10 s by default), and exits when they have.
pub const DOCKERD_STOP_WAIT: Duration = Duration::from_secs(90);
/// The longest the guest takes to power off after `Ctl::Poweroff`: dockerd, then the other
/// processes and the data disk. lodka stops a guest that hasn't by then.
pub const POWEROFF_WAIT: Duration = Duration::from_secs(100);

/// A port's protocol. A UDP port's control lines are the TCP ones with `/udp` after the command
/// (`bind/udp 53`), which a lodka without UDP ignores, and its forwarded address ends in `/udp`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Proto {
  Tcp,
  Udp,
}

impl Proto {
  /// What follows a command or an address: nothing for TCP.
  pub fn suffix(self) -> &'static str {
    match self {
      Proto::Tcp => "",
      Proto::Udp => "/udp",
    }
  }

  /// `x` without its suffix, and the protocol that names.
  fn split(x: &str) -> (&str, Proto) {
    match x.strip_suffix("/udp") {
      Some(x) => (x, Proto::Udp),
      None => (x, Proto::Tcp),
    }
  }
}

/// A port the Mac listens on for the guest: on its localhost, written `8080`, or on one of its own
/// addresses a port is published on (`-p 192.168.1.20:8080:80`), written as that address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Port {
  pub ip: Option<IpAddr>,
  pub num: u16,
}

impl From<u16> for Port {
  fn from(num: u16) -> Port {
    Port { ip: None, num }
  }
}

impl std::fmt::Display for Port {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self.ip {
      Some(ip) => write!(f, "{}", SocketAddr::new(ip, self.num)),
      None => write!(f, "{}", self.num),
    }
  }
}

impl std::str::FromStr for Port {
  type Err = std::net::AddrParseError;

  fn from_str(x: &str) -> Result<Port, Self::Err> {
    match x.parse() {
      Ok(num) => Ok(Port { ip: None, num }),
      Err(_) => x.parse::<SocketAddr>().map(|x| Port { ip: Some(x.ip()), num: x.port() }),
    }
  }
}

/// The first line of a connection to FORWARD_PORT, without its end.
pub fn forward_line(proto: Proto, addr: SocketAddr) -> String {
  format!("{addr}{}", proto.suffix())
}

/// What `forward_line` wrote.
pub fn parse_forward(line: &str) -> Option<(Proto, SocketAddr)> {
  let (addr, proto) = Proto::split(line);
  Some((proto, addr.parse().ok()?))
}

/// What the Mac's resolver gives for a name, as its own programs find it: /etc/hosts, a VPN's
/// domains and mDNS's `.local` are part of it, which vmnet's DNS leaves out.
#[derive(Debug, Clone, PartialEq)]
pub enum Lookup {
  /// The name's addresses, which may have none of the family asked for.
  Found(Vec<IpAddr>),
  /// No such name.
  NoName,
  /// The resolver couldn't tell, in its words.
  Failed(String),
}

impl std::fmt::Display for Lookup {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      Lookup::Found(ips) => {
        let ips: Vec<_> = ips.iter().map(|x| x.to_string()).collect();
        write!(f, "found {}", ips.join(" "))
      }
      Lookup::NoName => write!(f, "noname"),
      // One line, whatever the resolver says.
      Lookup::Failed(why) => write!(f, "failed {}", why.replace('\n', " ")),
    }
  }
}

impl Lookup {
  pub fn parse(line: &str) -> Option<Lookup> {
    let line = line.trim_end();
    let (cmd, arg) = line.split_once(' ').unwrap_or((line, ""));
    match cmd {
      "found" => {
        Some(Lookup::Found(arg.split_whitespace().map(|x| x.parse().ok()).collect::<Option<_>>()?))
      }
      "noname" => Some(Lookup::NoName),
      "failed" => Some(Lookup::Failed(arg.to_string())),
      _ => None,
    }
  }
}

/// The line the guest sends on DNS_PORT: the record it asks for, `a` or `aaaa` (`v6`), and the
/// name.
pub fn lookup_line(v6: bool, name: &str) -> String {
  format!("{} {name}", if v6 { "aaaa" } else { "a" })
}

/// What `lookup_line` wrote, its name one to look up.
pub fn parse_lookup_line(line: &str) -> Option<(bool, &str)> {
  let (kind, name) = line.trim_end().split_once(' ')?;
  let v6 = match kind {
    "a" => false,
    "aaaa" => true,
    _ => return None,
  };

  is_dns_name(name).then_some((v6, name))
}

/// Whether `name` is one to look up: at most 253 bytes, of labels of 1 to 63 letters, digits,
/// `-` and `_`, joined by dots. No other ever goes to the Mac's resolver.
pub fn is_dns_name(name: &str) -> bool {
  let label = |x: &str| {
    (1..=63).contains(&x.len())
      && x.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
  };
  name.len() <= 253 && name.split('.').all(label)
}

/// One line on the control channel. Host to guest: `Time`, `Key`, `Poweroff`, `Bound`, `Sleep`;
/// guest to host: `Hello`, `Addr`, `Refused`, `Docker`, `Ports`, `Bind`, `Idle`, `Busy`,
/// `Sleep`, `Awake`.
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
  /// dockerd refused the user's daemon.json, in its words, and runs with lodka's defaults; told
  /// before `Docker`.
  Refused(String),
  /// dockerd answers on its socket.
  Docker,
  /// The ports the guest listens on for every address or the loopback, and those published on
  /// the Mac's own addresses, sorted: TCP's listeners, UDP's unconnected sockets.
  Ports(Proto, Vec<Port>),
  /// A port dockerd publishes, before it starts the container: the Mac listens on it now.
  Bind(Proto, Port),
  /// The answer to `Bind`: no error once the Mac listens on the port, else why it can't.
  Bound {
    proto: Proto,
    port: Port,
    error: Option<String>,
  },
  /// Nothing of the person's runs in the guest, and no Docker API connection is open; told as
  /// it changes.
  Idle,
  /// Something does; told as it changes.
  Busy,
  /// To the guest: the VM goes to sleep if the guest still idles, else it answers `Awake`. To
  /// lodka: it does, the guest powers off, with no line after.
  Sleep,
  /// The answer to a `Sleep` the guest refuses. A `Busy` may cross a `Sleep`; only this answers it.
  Awake,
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
    let (cmd, proto) = Proto::split(cmd);
    let rep = match cmd {
      "ports" => {
        Ctl::Ports(proto, arg.split_whitespace().map(|x| x.parse().ok()).collect::<Option<_>>()?)
      }
      "bind" => Ctl::Bind(proto, arg.parse().ok()?),
      "bound" => {
        let (port, error) = arg.split_once(' ').unwrap_or((arg, ""));
        let error = (!error.is_empty()).then(|| error.to_string());
        Ctl::Bound { proto, port: port.parse().ok()?, error }
      }
      _ if proto != Proto::Tcp => return None,
      "time" => {
        let (secs, nanos) = arg.split_once('.')?;
        Ctl::Time { secs: secs.parse().ok()?, nanos: nanos.parse().ok()? }
      }
      "key" => Ctl::Key(arg.to_string()),
      "poweroff" => Ctl::Poweroff,
      "hello" => Ctl::Hello { version: arg.to_string() },
      "addr" if !arg.is_empty() => Ctl::Addr(arg.to_string()),
      "refused" if !arg.is_empty() => Ctl::Refused(arg.to_string()),
      "docker" => Ctl::Docker,
      "idle" => Ctl::Idle,
      "busy" => Ctl::Busy,
      "sleep" => Ctl::Sleep,
      "awake" => Ctl::Awake,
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
      // One line, whatever dockerd says.
      Ctl::Refused(why) => write!(f, "refused {}", why.replace('\n', " ")),
      Ctl::Docker => write!(f, "docker"),
      Ctl::Ports(proto, ports) => {
        let ports: Vec<_> = ports.iter().map(|x| x.to_string()).collect();
        write!(f, "ports{} {}", proto.suffix(), ports.join(" "))
      }
      Ctl::Bind(proto, port) => write!(f, "bind{} {port}", proto.suffix()),
      Ctl::Bound { proto, port, error: None } => write!(f, "bound{} {port}", proto.suffix()),
      // One line, whatever the error says.
      Ctl::Bound { proto, port, error: Some(e) } => {
        write!(f, "bound{} {port} {}", proto.suffix(), e.replace('\n', " "))
      }
      Ctl::Idle => write!(f, "idle"),
      Ctl::Busy => write!(f, "busy"),
      Ctl::Sleep => write!(f, "sleep"),
      Ctl::Awake => write!(f, "awake"),
    }
  }
}

// MARK: Datagrams

/// The header of a datagram on a UDP port's stream, each way: its length, then its client's
/// address on the Mac as IPv6 (an IPv4 one mapped) and port, big-endian. The datagram follows.
pub const DATAGRAM_HDR: usize = 20;
/// The longest datagram: UDP's over IPv6, 65 535 bytes less its header; IPv4's is shorter.
pub const DATAGRAM_MAX: usize = 65_527;

/// The datagram in `buf[DATAGRAM_HDR..][..n]` from or to `client`, with its header written
/// before it: what goes on the stream.
pub fn frame(buf: &mut [u8], n: usize, client: SocketAddr) -> &[u8] {
  let ip = match client.ip() {
    IpAddr::V4(x) => x.to_ipv6_mapped(),
    IpAddr::V6(x) => x,
  };

  buf[0..2].copy_from_slice(&(n as u16).to_be_bytes());
  buf[2..18].copy_from_slice(&ip.octets());
  buf[18..20].copy_from_slice(&client.port().to_be_bytes());
  &buf[..DATAGRAM_HDR + n]
}

/// Reads the next datagram on a UDP port's stream into `buf`: its length and client, or None
/// where the stream ends. A read timeout only makes it read again.
pub fn read_datagram(r: &mut impl Read, buf: &mut [u8]) -> io::Result<Option<(usize, SocketAddr)>> {
  let mut hdr = [0u8; DATAGRAM_HDR];
  if !fill(r, &mut hdr)? {
    return Ok(None);
  }

  let n = u16::from_be_bytes([hdr[0], hdr[1]]) as usize;
  let ip = Ipv6Addr::from(<[u8; 16]>::try_from(&hdr[2..18]).unwrap_or_default());
  let client = SocketAddr::new(ip.to_canonical(), u16::from_be_bytes([hdr[18], hdr[19]]));
  let long = || io::Error::new(io::ErrorKind::InvalidData, "a datagram longer than the buffer");
  let data = buf.get_mut(..n).ok_or_else(long)?;
  if !fill(r, data)? {
    return Err(io::ErrorKind::UnexpectedEof.into());
  }

  Ok(Some((n, client)))
}

/// Fills `buf` from `r`: false if `r` ended before the first byte, an error if after it.
fn fill(r: &mut impl Read, buf: &mut [u8]) -> io::Result<bool> {
  let mut got = 0;
  while got < buf.len() {
    match r.read(&mut buf[got..]) {
      Ok(0) if got == 0 => return Ok(false),
      Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
      Ok(n) => got += n,
      Err(e)
        if matches!(
          e.kind(),
          io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        ) => {}
      Err(e) => return Err(e),
    }
  }

  Ok(true)
}

// MARK: The kernel command line

/// The kernel command line's word with the Mac folders' mount paths, in hex (a path may have
/// spaces and commas), in the order of the virtio-fs devices: the one tagged `share_tag(i)` is
/// mounted at the i-th. Empty when nothing is shared.
pub fn shares_arg(paths: &[&str]) -> String {
  if paths.is_empty() {
    return String::new();
  }

  let hex: Vec<String> = paths.iter().map(|x| hex(x)).collect();
  format!("lodka.share={}", hex.join(","))
}

/// The mount paths `shares_arg` put on the command line; one that doesn't decode is left out.
pub fn shares(cmdline: &str) -> Vec<String> {
  let Some(arg) = cmdline.split_whitespace().find_map(|x| x.strip_prefix("lodka.share=")) else {
    return Vec::new();
  };

  arg.split(',').filter_map(unhex).collect()
}

/// The kernel command line's word with the path of the Mac's Docker socket, in hex, which the
/// guest makes a link to dockerd's own.
pub fn sock_arg(path: &str) -> String {
  format!("lodka.sock={}", hex(path))
}

/// The path `sock_arg` put on the command line, if it decodes.
pub fn sock(cmdline: &str) -> Option<String> {
  cmdline.split_whitespace().find_map(|x| x.strip_prefix("lodka.sock=")).and_then(unhex)
}

/// The paths a lookup of `path` meets as Linux walks it, `link` reading a symlink: each symlink on
/// the way and where the walk ends, which the lookup reads (true), and each folder it leaves by
/// `..`, which it only walks through (false). The last one is where the path leads.
pub fn walk(path: &Path, link: impl Fn(&Path) -> Option<PathBuf>) -> Vec<(PathBuf, bool)> {
  let part = |x: Component| PathBuf::from(x.as_os_str());
  let mut left: Vec<PathBuf> = path.components().rev().map(part).collect();
  let (mut out, mut at, mut hops) = (Vec::new(), PathBuf::from("/"), 0);
  while let Some(x) = left.pop() {
    let name = match x.components().next() {
      Some(Component::Normal(x)) => x.to_owned(),
      Some(Component::RootDir) => {
        at = PathBuf::from("/");
        continue;
      }
      Some(Component::ParentDir) => {
        out.push((at.clone(), false));
        at.pop();
        continue;
      }
      _ => continue,
    };

    let next = at.join(name);
    match link(&next) {
      // As Linux, which gives up after 40 links.
      Some(to) if hops < 40 => {
        hops += 1;
        left.extend(to.components().rev().map(part));
        out.push((next, true));
      }
      _ => at = next,
    }
  }

  out.push((at, true));
  out
}

/// The kernel command line's word with the Mac's time zone, an IANA name (`Europe/Berlin`);
/// empty for a name that isn't one.
pub fn zone_arg(zone: &str) -> String {
  if !is_zone(zone) {
    return String::new();
  }

  format!("lodka.tz={zone}")
}

/// The zone `zone_arg` put on the command line, if it is a zone's name.
pub fn zone(cmdline: &str) -> Option<&str> {
  cmdline.split_whitespace().find_map(|x| x.strip_prefix("lodka.tz=")).filter(|x| is_zone(x))
}

/// Whether `x` is shaped as an IANA zone's name, a path under /usr/share/zoneinfo: ASCII
/// letters, digits, `_`, `+` and `-`, in parts joined by `/`. No `.`, so never `..`.
fn is_zone(x: &str) -> bool {
  let part =
    |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric() || b"_+-".contains(&b));
  x.len() <= 64 && x.split('/').all(part)
}

fn hex(s: &str) -> String {
  s.bytes().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Option<String> {
  if s.is_empty() || !s.len().is_multiple_of(2) {
    return None;
  }

  let bytes = (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok());
  String::from_utf8(bytes.collect::<Option<Vec<u8>>>()?).ok()
}

// MARK: Files

/// The files lodka gives the guest at boot, as `NAME LENGTH\n` then the text, each: `daemon.json`,
/// `ca/NAME` a root CA the VM trusts, `certs.d/REGISTRY/NAME` a registry's certificate or key for
/// dockerd. Text only, which an environment variable can hold too.
pub fn pack(files: &[(String, String)]) -> String {
  files.iter().map(|(name, text)| format!("{name} {}\n{text}", text.len())).collect()
}

/// The files `pack` packed; None if the text isn't that, or a name isn't one of a file's.
pub fn unpack(mut s: &str) -> Option<Vec<(String, String)>> {
  let mut out = Vec::new();
  while !s.is_empty() {
    let (head, rest) = s.split_once('\n')?;
    let (name, len) = head.rsplit_once(' ')?;
    let len: usize = len.parse().ok()?;
    let text = rest.get(..len)?;
    if !is_file_name(name) {
      return None;
    }

    out.push((name.to_string(), text.to_string()));
    s = &rest[len..];
  }

  Some(out)
}

/// Whether a file `pack` takes may have this name: `daemon.json`, `ca/X` or `certs.d/X/Y`, each
/// part a name of a file in a folder.
pub fn is_file_name(name: &str) -> bool {
  let part = |x: &str| !matches!(x, "" | "." | "..") && !x.contains(['\0', '\n']);
  match name.split('/').collect::<Vec<_>>()[..] {
    ["daemon.json"] => true,
    ["ca", x] => part(x),
    ["certs.d", registry, x] => part(registry) && part(x),
    _ => false,
  }
}

/// What lodka sets in daemon.json unless the user's sets one of the keys after it: dockerd logs
/// only warnings and errors to the VM's console.
const DOCKERD_DEFAULTS: &[(&str, &str, &[&str])] =
  &[("log-level", "warn", &["log-level", "debug"])];

/// dockerd's daemon.json: the user's, `text`, with lodka's defaults for what it doesn't set.
/// dockerd refuses a key set both by a flag and in the file, so lodka's settings are here, not
/// flags. Where `text` isn't a JSON object, what is wrong and its line and column.
pub fn daemon_json(text: &str) -> Result<String, String> {
  object(text).map(with_defaults)
}

/// daemon.json `text` with `key` set to `value`: None when `text` sets one of `keys` itself, or
/// isn't a JSON object.
pub fn daemon_json_adding(
  text: &str,
  keys: &[&str],
  key: &str,
  value: impl Into<Value>,
) -> Option<String> {
  let mut members = object(text).ok()?;
  if keys.iter().any(|x| members.contains_key(*x)) {
    return None;
  }

  members.insert(key.to_string(), value.into());
  Some(with_defaults(members))
}

/// The members of the JSON object `text` is; of a key it has twice, the last, as dockerd reads it.
fn object(text: &str) -> Result<Map<String, Value>, String> {
  match serde_json::from_str(text).map_err(|e| e.to_string())? {
    Value::Object(x) => Ok(x),
    _ => Err("not a JSON object: daemon.json is one, `{ ... }`".into()),
  }
}

fn with_defaults(mut members: Map<String, Value>) -> String {
  for (key, value, keys) in DOCKERD_DEFAULTS {
    if !keys.iter().any(|x| members.contains_key(*x)) {
      members.insert(key.to_string(), Value::from(*value));
    }
  }

  format!("{:#}\n", Value::Object(members))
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
  fn daemon_json_adds_a_member_unless_set() {
    let keys = ["host-gateway-ips", "host-gateway-ip"];
    let add = |text: &str| daemon_json_adding(text, &keys, keys[0], vec!["192.168.64.1"]);
    let want =
      "{\n  \"host-gateway-ips\": [\n    \"192.168.64.1\"\n  ],\n  \"log-level\": \"warn\"\n}\n";
    assert_eq!(add("{}").unwrap(), want);
    assert_eq!(add(&daemon_json("{}").unwrap()).unwrap(), want);

    let got = add(r#"{"debug": true}"#).unwrap();
    let keys_got: Vec<_> = object(&got).unwrap().into_iter().map(|x| x.0).collect();
    assert_eq!(keys_got, ["debug", "host-gateway-ips"]);

    assert_eq!(add(r#"{"host-gateway-ip": "10.0.0.1"}"#), None);
    assert_eq!(add("{"), None);
  }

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
  fn sock_on_the_command_line() {
    let path = "/Users/me/.local/state/lodka/docker.sock";
    let arg = sock_arg(path);
    assert!(arg.starts_with("lodka.sock=2f55736572732f6d652f"));
    assert_eq!(sock(&format!("console=hvc0 {arg} quiet")).as_deref(), Some(path));
    let odd = "/Volumes/My Disk, 2/Проекты/docker.sock";
    assert_eq!(sock(&sock_arg(odd)).as_deref(), Some(odd));
    for x in ["console=hvc0 quiet", "lodka.sock=", "lodka.sock=2f7", "lodka.sock=zz"] {
      assert_eq!(sock(x), None, "{x}");
    }
  }

  #[test]
  fn walks_links_as_linux() {
    let links = |x: &Path| {
      let to = match x.to_str()? {
        "/h/.local" => "/h/.middle",
        "/h/.middle" => ".final/x/..",
        "/h/.final/state" => "../.real",
        "/h/away" => "/Volumes/X/away",
        "/h/loop" => "loop",
        _ => return None,
      };

      Some(PathBuf::from(to))
    };

    // Each path the walk meets, with a ! when it reads it.
    let walk = |x: &str| {
      let out = walk(Path::new(x), links).into_iter();
      out
        .map(|(x, read)| format!("{}{}", x.display(), if read { "!" } else { "" }))
        .collect::<Vec<_>>()
    };

    assert_eq!(walk("/h/Code/x"), ["/h/Code/x!"]);
    assert_eq!(
      walk("/h/.local/state/lodka/docker.sock"),
      [
        "/h/.local!",
        "/h/.middle!",
        "/h/.final/x",
        "/h/.final/state!",
        "/h/.final",
        "/h/.real/lodka/docker.sock!"
      ]
    );
    assert_eq!(walk("/h/away/lodka"), ["/h/away!", "/Volumes/X/away/lodka!"]);
    assert_eq!(walk("/h/loop/x").len(), 41, "40 links, then on as a name");
  }

  #[test]
  fn zone_on_the_command_line() {
    for x in ["Europe/Berlin", "America/Argentina/Buenos_Aires", "Etc/GMT+5", "UTC"] {
      assert_eq!(zone(&format!("console=hvc0 {} quiet", zone_arg(x))), Some(x));
    }

    for x in ["", "/etc/passwd", "../../etc/shadow", "Europe//Berlin", "Europe/", "Ж", "a.b"] {
      assert_eq!(zone_arg(x), "", "{x}");
      assert_eq!(zone(&format!("lodka.tz={x}")), None, "{x}");
    }

    assert_eq!(zone_arg("Europe/Berlin quiet"), "");
    assert_eq!(zone("console=hvc0"), None);
  }

  #[test]
  fn ports_differ() {
    let ports = [CONTROL_PORT, DOCKER_PORT, FORWARD_PORT, FILES_PORT, HOST_PORT, AGENT_PORT];
    for (i, x) in ports.iter().enumerate() {
      assert!(!ports[i + 1..].contains(x), "{x}");
    }
  }

  #[test]
  fn files_round_trip() {
    let files: Vec<(String, String)> = [
      ("daemon.json", "{\n  \"log-level\": \"debug\"\n}\n"),
      ("ca/corp root.crt", "-----BEGIN CERTIFICATE-----\nЖ\n"),
      ("certs.d/myreg.local:5000/ca.crt", ""),
      ("certs.d/myreg.local:5000/client.key", "key 12\n"),
    ]
    .into_iter()
    .map(|(name, text)| (name.to_string(), text.to_string()))
    .collect();
    assert_eq!(unpack(&pack(&files)), Some(files));
    assert_eq!(unpack(""), Some(vec![]));

    for x in [
      "daemon.json 5\nab",
      "daemon.json\n",
      "daemon.json x\n",
      "ca/x 1\nЖ",
      "ca/../x 1\na",
      "etc/passwd 1\na",
      "ca 1\na",
    ] {
      assert_eq!(unpack(x), None, "{x}");
    }
  }

  #[test]
  fn file_names() {
    for x in ["daemon.json", "ca/a.crt", "ca/.. x", "certs.d/myreg:5000/ca.crt", "certs.d/a b/c"] {
      assert!(is_file_name(x), "{x}");
    }

    for x in [
      "",
      "daemon.json/x",
      "/daemon.json",
      "ca",
      "ca/",
      "ca/..",
      "ca/a/b",
      "certs.d/x",
      "certs.d/../ca.crt",
      "certs.d/./ca.crt",
      "certs.d/x/",
      "certs.d/x/a\nb",
      "certs.d/x/y/z",
      "other/x",
    ] {
      assert!(!is_file_name(x), "{x:?}");
    }
  }

  #[test]
  fn daemon_json_has_lodkas_defaults_unless_set() {
    assert_eq!(daemon_json("{}").unwrap(), "{\n  \"log-level\": \"warn\"\n}\n");
    let user = "{\"insecure-registries\": [\"a:5000\"]}";
    let want =
      "{\n  \"insecure-registries\": [\n    \"a:5000\"\n  ],\n  \"log-level\": \"warn\"\n}\n";
    assert_eq!(daemon_json(user).unwrap(), want);
    for key in ["log-level", "debug"] {
      let user = format!("{{\"{key}\": true}}");
      assert_eq!(daemon_json(&user).unwrap(), format!("{{\n  \"{key}\": true\n}}\n"));
    }

    // The last of a key set twice, as dockerd reads it.
    let got = daemon_json(r#"{"debug": false, "debug": true}"#).unwrap();
    assert_eq!(got, "{\n  \"debug\": true\n}\n");
  }

  #[test]
  fn daemon_json_errors_say_where() {
    for (text, want) in [
      ("{\n  \"a\": [1,]\n}", "line 2 column 11"),
      ("{\"a\": 1,}", "line 1 column 9"),
      ("{\"a\" 1}", "line 1 column 6"),
      ("{\"a\": 1} x", "line 1 column 10"),
      ("{'a': 1}", "line 1 column 2"),
      ("", "line 1 column 0"),
      ("[]", "not a JSON object"),
      ("\"a\"", "not a JSON object"),
    ] {
      let e = daemon_json(text).unwrap_err();
      assert!(e.contains(want), "{text:?}: {e}");
    }
  }

  #[test]
  fn ctl_lines_round_trip() {
    let at = |x: &str| x.parse::<Port>().unwrap();
    let cases = [
      Ctl::Time { secs: 1_700_000_000, nanos: 5 },
      Ctl::Key("ssh-ed25519 AAAA lodka".into()),
      Ctl::Poweroff,
      Ctl::Hello { version: "0.1.0".into() },
      Ctl::Addr("192.168.64.2".into()),
      Ctl::Refused("invalid JSON: invalid character '}'".into()),
      Ctl::Docker,
      Ctl::Ports(Proto::Tcp, vec![80.into(), 443.into(), 8080.into()]),
      Ctl::Ports(Proto::Tcp, vec![]),
      Ctl::Ports(Proto::Udp, vec![53.into(), at("192.168.1.20:53"), at("[2001:db8::7]:53")]),
      Ctl::Ports(Proto::Udp, vec![]),
      Ctl::Bind(Proto::Tcp, 8080.into()),
      Ctl::Bind(Proto::Tcp, at("192.168.1.20:8083")),
      Ctl::Bind(Proto::Udp, 53.into()),
      Ctl::Bound { proto: Proto::Tcp, port: 8080.into(), error: None },
      Ctl::Bound { proto: Proto::Udp, port: at("[2001:db8::7]:53"), error: None },
      Ctl::Bound {
        proto: Proto::Tcp,
        port: 80.into(),
        error: Some("the Mac's 127.0.0.1:80: Address in use".into()),
      },
      Ctl::Idle,
      Ctl::Busy,
      Ctl::Sleep,
      Ctl::Awake,
    ];
    for x in cases {
      assert_eq!(Ctl::parse(&format!("{x}\n")), Some(x));
    }

    // TCP's as they were, which an older guest or lodka sends.
    assert_eq!(Ctl::Bind(Proto::Tcp, 8080.into()).to_string(), "bind 8080");
    assert_eq!(Ctl::Ports(Proto::Udp, vec![53.into(), 67.into()]).to_string(), "ports/udp 53 67");
    let e = Some("the Mac's 127.0.0.1:53/udp: Address in use".into());
    let line = Ctl::Bound { proto: Proto::Udp, port: 53.into(), error: e.clone() }.to_string();
    assert_eq!(line, "bound/udp 53 the Mac's 127.0.0.1:53/udp: Address in use");
    let want = Ctl::Bound { proto: Proto::Udp, port: 53.into(), error: e };
    assert_eq!(Ctl::parse(&line), Some(want));
    let line = Ctl::Bind(Proto::Udp, at("[2001:db8::7]:53")).to_string();
    assert_eq!(line, "bind/udp [2001:db8::7]:53");
  }

  #[test]
  fn ctl_rejects_garbage() {
    for x in [
      "",
      "nope",
      "addr",
      "time 12",
      "ports 80 http",
      "bind",
      "bind 70000",
      "bind 192.168.1.20",
      "bind 192.168.1.20:70000",
      "bound x",
      "bind/tcp 80",
      "bind/udp",
      "ports/udp 53/udp",
      "idle/udp",
      "time/udp 1.2",
      "refused",
      "refused/udp x",
    ] {
      assert_eq!(Ctl::parse(x), None, "{x}");
    }
  }

  #[test]
  fn lookup_lines() {
    let ips = vec!["192.168.1.5".parse().unwrap(), "fd00::1".parse().unwrap()];
    for x in [Lookup::Found(ips), Lookup::Found(vec![]), Lookup::NoName] {
      assert_eq!(Lookup::parse(&x.to_string()), Some(x.clone()), "{x}");
    }

    let failed = Lookup::Failed("nodename nor\nservname".into());
    assert_eq!(failed.to_string(), "failed nodename nor servname");
    let want = Lookup::Failed("nodename nor servname".into());
    assert_eq!(Lookup::parse(&format!("{failed}\n")), Some(want));
    assert_eq!(Lookup::parse("found 1.2.3.4 nope"), None);
    assert_eq!(Lookup::parse("what"), None);
  }

  #[test]
  fn lookups_asked() {
    for (v6, name) in [(false, "example.com"), (true, "mele.local")] {
      assert_eq!(parse_lookup_line(&format!("{}\n", lookup_line(v6, name))), Some((v6, name)));
    }

    for x in ["", "a", "a ", "mx example.com", "a a b", "aaaa .", "example.com"] {
      assert_eq!(parse_lookup_line(x), None, "{x:?}");
    }
  }

  #[test]
  fn names_to_look_up() {
    for x in ["example.com", "broadcasthost", "my_host.local", "a-b.c-d.e", &"a".repeat(63)] {
      assert!(is_dns_name(x), "{x}");
    }

    let long = ["a"; 128].join(".");
    for x in ["", ".", "a..b", ".a", "a.", "a b", "a\0b", "ä.com", &"a".repeat(64), &long] {
      assert!(!is_dns_name(x), "{x:?}");
    }
  }

  #[test]
  fn forward_lines() {
    for (proto, addr, line) in [
      (Proto::Tcp, "127.0.0.1:8080", "127.0.0.1:8080"),
      (Proto::Udp, "127.0.0.1:65535", "127.0.0.1:65535/udp"),
      (Proto::Udp, "[::1]:53", "[::1]:53/udp"),
      (
        Proto::Udp,
        "[ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff]:65535",
        "[ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff]:65535/udp",
      ),
    ] {
      let addr = addr.parse().unwrap();
      assert_eq!(forward_line(proto, addr), line);
      assert_eq!(parse_forward(line), Some((proto, addr)));
      assert!(line.len() <= FORWARD_LINE_MAX);
    }

    for x in ["", "127.0.0.1", "127.0.0.1:53/tcp", "127.0.0.1:53/udp/udp", "x:53/udp"] {
      assert_eq!(parse_forward(x), None, "{x}");
    }
  }

  /// A stream that gives a byte at a time, with a read timeout before each.
  struct Slow(Vec<u8>, usize, bool);

  impl Read for Slow {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
      self.2 = !self.2;
      if self.2 {
        return Err(io::ErrorKind::WouldBlock.into());
      }

      let Some(&b) = self.0.get(self.1) else { return Ok(0) };
      self.1 += 1;
      buf[0] = b;
      Ok(1)
    }
  }

  #[test]
  fn datagrams_round_trip() {
    let clients: [SocketAddr; 3] = [
      "127.0.0.1:54321".parse().unwrap(),
      "[::1]:53".parse().unwrap(),
      "[fe80::1]:1".parse().unwrap(),
    ];
    let mut wire = Vec::new();
    let mut buf = vec![0u8; DATAGRAM_HDR + DATAGRAM_MAX];
    let sizes = [5, 0, DATAGRAM_MAX];
    for (&client, n) in clients.iter().zip(sizes) {
      buf[DATAGRAM_HDR..][..n].fill(n as u8);
      wire.extend(frame(&mut buf, n, client));
    }

    assert_eq!(
      &wire[..DATAGRAM_HDR],
      [0, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 127, 0, 0, 1, 0xd4, 0x31]
    );
    let mut r = Slow(wire.clone(), 0, false);
    let mut got = vec![0u8; DATAGRAM_MAX];
    for (&client, n) in clients.iter().zip(sizes) {
      assert_eq!(read_datagram(&mut r, &mut got).unwrap(), Some((n, client)));
      assert!(got[..n].iter().all(|&x| x == n as u8));
    }

    assert_eq!(read_datagram(&mut r, &mut got).unwrap(), None);

    // Cut short, or longer than the buffer: an error, not a datagram.
    let e = read_datagram(&mut &wire[..DATAGRAM_HDR + 2], &mut got).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof);
    let e = read_datagram(&mut &wire[..10], &mut got).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof);
    let e = read_datagram(&mut &wire[..], &mut got[..4]).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidData);
  }
}
