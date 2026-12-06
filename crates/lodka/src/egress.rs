// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! A box's way out: an HTTP proxy in lodka on the Mac, which the guest's connections to its port
//! 3128 reach over vsock. It lets out `CONNECT host:443` with a TLS hello for that host, and a
//! plain `http://` request to port 80, for a host on its list, by name: the box has no DNS, so the
//! proxy resolves the name itself, checks every address it gets, and connects to one it checked.
//! Never to the Mac, its LAN or a private address, whatever the list says: names that resolve
//! there, addresses in any form, IPv4 inside IPv6 are each how a sandbox's proxy was got past
//! (microsandbox GHSA-v693, smolvm GHSA-6333, BoxLite GHSA-c7v3).

use std::io::{self, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::os::unix::net::UnixStream;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::bad;
use crate::http::{self, Head};
use crate::ports::{self, Patient};

/// How long a connection to a host may take before the next address is tried.
const CONNECT_WAIT: Duration = Duration::from_secs(10);
/// How long a plain HTTP request's server may take over each read or write.
const SERVER_WAIT: Duration = Duration::from_secs(5 * 60);
/// The longest TLS record: 2^14 bytes and what compression or encryption may add.
const RECORD_MAX: usize = (1 << 14) + 2048;
/// The most a ClientHello's records may take: a post-quantum key share makes one of 2 KiB.
const HELLO_MAX: usize = 64 * 1024;

/// The hosts a box reaches with no `allow` line: registries, GitHub, Docker Hub, ghcr and quay
/// with their blobs' CDNs (checked 2026-12-04), Debian, Ubuntu and Alpine mirrors. No cloud's
/// whole storage, where anyone's bucket is; no model's API, which the gateway reaches.
pub const DEFAULT: &[&str] = &[
  // git and downloads
  "github.com",
  "api.github.com",
  "codeload.github.com",
  "objects.githubusercontent.com",
  "raw.githubusercontent.com",
  "release-assets.githubusercontent.com",
  // npm, PyPI, crates.io, Go, Node and Rust
  "registry.npmjs.org",
  "registry.yarnpkg.com",
  "pypi.org",
  "files.pythonhosted.org",
  "crates.io",
  "index.crates.io",
  "static.crates.io",
  "static.rust-lang.org",
  "proxy.golang.org",
  "sum.golang.org",
  "nodejs.org",
  // images
  "registry-1.docker.io",
  "auth.docker.io",
  "production.cloudflare.docker.com",
  "production.cloudfront.docker.com",
  "docker-images-prod.6aa30f8b08e16409b46e0173d6de2f56.r2.cloudflarestorage.com",
  "mirror.gcr.io",
  "ghcr.io",
  "pkg-containers.githubusercontent.com",
  "quay.io",
  "cdn01.quay.io",
  // the systems' packages
  "deb.debian.org",
  "security.debian.org",
  "ports.ubuntu.com",
  "archive.ubuntu.com",
  "security.ubuntu.com",
  "dl-cdn.alpinelinux.org",
  "cdn.alpinelinux.org", // from Alpine 3.25
];

/// The proxy for one connection: the hosts it lets out.
pub struct Egress {
  allow: Vec<String>,
}

impl Egress {
  /// DEFAULT and lodka.conf's `allow` lines, each a name, `*.domain` for the names under it, or
  /// `*` for any.
  pub fn new(allow: &[String]) -> Egress {
    let mut all: Vec<String> = DEFAULT.iter().map(|x| x.to_string()).collect();
    all.extend(allow.iter().cloned());
    Egress { allow: all }
  }

  fn allows(&self, name: &str) -> bool {
    self.allow.iter().any(|x| match x.strip_prefix("*") {
      Some("") => true,
      Some(domain) => name.ends_with(domain), // `domain` starts with a dot
      None => x == name,
    })
  }

  /// Serves one connection from the box: one request, then the tunnel or the response.
  pub fn serve(&self, s: UnixStream) -> io::Result<()> {
    let mut r = BufReader::new(Patient::new(s.try_clone()?, Some(http::REQUEST_WAIT))?);
    let mut w = s.try_clone()?;
    let Some(mut head) = Head::read(&mut r)? else { return Ok(()) };
    let (method, target, _) = head.request()?;
    let (method, target) = (method.to_string(), target.to_string());

    if method == "CONNECT" {
      let (host, port) = match split(&target) {
        Ok(x) => x,
        Err(why) => return deny(&mut w, &why),
      };

      let tcp = match self.dial(host, port, &[443]) {
        Ok(x) => x,
        Err(why) => return deny(&mut w, &why),
      };

      w.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")?;
      // A hello for another name, or one that hides it, reaches another site on a CDN of this
      // one's address: let out only when any site is.
      if !self.allow.iter().any(|x| x == "*") {
        let (hello, msg) = hello(&mut r)?;
        let want = name(host).unwrap_or_default();
        match sni(&msg).map(|x| name(&x).unwrap_or(x)) {
          Ok(x) if x == want => {}
          x => {
            let why = x.map_or_else(String::from, |x| format!("a TLS hello for {x}"));
            log("egress", &format!("{want}: {why}, closed"));
            return Ok(());
          }
        }

        (&tcp).write_all(&hello)?;
      }

      (&tcp).write_all(r.buffer())?;
      return ports::relay(tcp, s);
    }

    let Some(rest) = target.strip_prefix("http://") else {
      let why = format!("{method} {target}: only CONNECT and http:// requests go through");
      return http::refuse(&mut w, 400, "Bad Request", &why);
    };

    let (authority, path) = rest.split_at(rest.find(['/', '?']).unwrap_or(rest.len()));
    let path = if path.starts_with('/') { path.to_string() } else { format!("/{path}") };
    let authority = match authority.contains(':') {
      true => authority.to_string(),
      false => format!("{authority}:80"),
    };

    let tcp = match split(&authority).and_then(|(host, port)| self.dial(host, port, &[80])) {
      Ok(x) => x,
      Err(why) => return deny(&mut w, &why),
    };

    tcp.set_read_timeout(Some(SERVER_WAIT))?;
    tcp.set_write_timeout(Some(SERVER_WAIT))?;
    let framing = match head.framing() {
      Ok(x) => x,
      Err(e) => return http::refuse(&mut w, 400, "Bad Request", &e.to_string()),
    };

    // One request on the connection, in origin form, as the server takes it, for the host it
    // was let out to.
    let continues = http::continues(&head);
    head.line = format!("{method} {path} HTTP/1.1");
    let hop = ["proxy-connection", "proxy-authorization", "connection", "keep-alive", "te"];
    head.remove(&[&hop[..], &["expect"]].concat());
    head.set("host", authority.strip_suffix(":80").unwrap_or(&authority));
    head.set("connection", "close");
    let mut up = &tcp;
    up.write_all(&head.bytes())?;
    // The body comes once lodka says so, which it sends on whatever the server would say.
    if continues {
      w.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
    }

    http::body(framing, &mut r, &mut up)?;
    http::response(&mut BufReader::new(&tcp), &mut w)?;
    Ok(())
  }

  /// A connection to `host`, if lodka lets the box reach it; else why not.
  fn dial(&self, host: &str, port: u16, ports: &[u16]) -> Result<TcpStream, String> {
    if !ports.contains(&port) {
      let ports: Vec<String> = ports.iter().map(|x| x.to_string()).collect();
      return Err(format!("{host}:{port}: a box reaches port {} only", ports.join(" or ")));
    }

    let name = name(host)?;
    if !self.allows(&name) {
      return Err(format!(
        "{name} isn't on the box's list: allow = {name} in ~/.config/lodka/lodka.conf lets it out"
      ));
    }

    let addrs: Vec<SocketAddr> = match (name.as_str(), port).to_socket_addrs() {
      Ok(x) => x.collect(),
      Err(e) => return Err(format!("{name}: {e}")),
    };

    // Every address is checked, not only the one connected to: a name that resolves anywhere
    // near the Mac is one an attacker's DNS answers.
    let own = own_nets();
    if let Some(x) = addrs.iter().find(|x| !global(x.ip()) || near(x.ip(), &own)) {
      return Err(format!("{name} resolves to {}, not a public address", x.ip()));
    }

    let mut last = format!("{name}: no address");
    for x in addrs {
      match TcpStream::connect_timeout(&x, CONNECT_WAIT) {
        Ok(tcp) => return Ok(tcp),
        Err(e) => last = format!("{name} ({}): {e}", x.ip()),
      }
    }

    Err(last)
  }
}

/// Refuses a request, which lodka's log keeps.
fn deny(w: &mut impl Write, why: &str) -> io::Result<()> {
  log("egress", why);
  http::refuse(w, 403, "Forbidden", why)
}

/// The most lines a second the box's requests write to lodka.log, which a loop there would fill
/// the Mac's disk with, and the most characters of the box's text a line keeps.
const LOG_RATE: u32 = 20;
const LOG_MAX: usize = 300;

/// Writes `lodka: WHAT: LINE` about a box's request to lodka.log. Past LOG_RATE lines a second
/// for WHAT, a line says the rest is dropped, and the next second's first how many were.
pub fn log(what: &'static str, line: &str) {
  static WINDOWS: Mutex<Vec<(&str, u64, u32)>> = Mutex::new(Vec::new());
  let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |x| x.as_secs());
  let mut all = WINDOWS.lock().unwrap_or_else(|e| e.into_inner());
  if !all.iter().any(|x| x.0 == what) {
    all.push((what, now, 0));
  }

  let Some(w) = all.iter_mut().find(|x| x.0 == what) else { return };
  if w.1 != now {
    if w.2 > LOG_RATE {
      eprintln!("lodka: {what}: {} lines more not logged", w.2 - LOG_RATE);
    }

    (w.1, w.2) = (now, 0);
  }

  w.2 += 1;
  match w.2 {
    n if n <= LOG_RATE => eprintln!("lodka: {what}: {}", shown(line)),
    n if n == LOG_RATE + 1 => {
      eprintln!("lodka: {what}: over {LOG_RATE} lines a second, the rest not logged");
    }
    _ => {}
  }
}

/// The box's text as a log line takes it: control characters escaped, cut at LOG_MAX.
fn shown(line: &str) -> String {
  let mut text = String::new();
  for (i, c) in line.chars().enumerate() {
    if i == LOG_MAX {
      text.push_str("...");
      break;
    }

    match c.is_control() {
      true => text.extend(c.escape_default()),
      false => text.push(c),
    }
  }

  text
}

/// The client's first TLS records, as sent, to the end of its ClientHello, and the hello's
/// handshake message, which may span records: https://www.rfc-editor.org/rfc/rfc8446#section-5.1
fn hello(r: &mut impl Read) -> io::Result<(Vec<u8>, Vec<u8>)> {
  let (mut raw, mut msg) = (Vec::new(), Vec::new());
  loop {
    let mut head = [0u8; 5];
    r.read_exact(&mut head)?;
    let len = u16::from_be_bytes([head[3], head[4]]) as usize;
    if head[0] != 0x16 || len > RECORD_MAX || raw.len() + len > HELLO_MAX {
      return Err(bad("not a TLS hello"));
    }

    let at = raw.len() + 5;
    raw.extend(head);
    raw.resize(at + len, 0);
    r.read_exact(&mut raw[at..])?;
    msg.extend_from_slice(&raw[at..]);
    let need = msg.get(1..4).map(|x| 4 + Bytes(x).num(3).unwrap_or_default());
    if need.is_some_and(|n| msg.len() >= n) {
      return Ok((raw, msg));
    }
  }
}

/// The name a ClientHello's handshake message asks for, its server_name extension (RFC 6066,
/// section 3). Never with Encrypted Client Hello (RFC 9849): it names one site outside and
/// another inside, which the CDN serves.
fn sni(msg: &[u8]) -> Result<String, &'static str> {
  let (name, ech) = extensions(msg).ok_or("not a TLS hello")?;
  if ech {
    // Browsers send one, a fake if no real: Firefox stops with security.tls.ech.grease_probability
    // = 0; Chromium, Playwright and Electron reach such a site with allow = * only.
    return Err("an Encrypted Client Hello, whose site is hidden (allow = * lets it out)");
  }

  name.ok_or("a TLS hello with no name")
}

/// A ClientHello's server name and whether it has encrypted_client_hello (0xfe0d):
/// https://www.rfc-editor.org/rfc/rfc8446#section-4.1.2
fn extensions(msg: &[u8]) -> Option<(Option<String>, bool)> {
  let mut hs = Bytes(msg);
  if hs.num(1)? != 1 {
    return None;
  }

  let mut hello = hs.vec(3)?;
  hello.take(2 + 32)?; // version, random
  hello.vec(1)?; // session id
  hello.vec(2)?; // cipher suites
  hello.vec(1)?; // compression methods

  let mut exts = hello.vec(2)?;
  let (mut name, mut ech) = (None, false);
  while !exts.0.is_empty() {
    let kind = exts.num(2)?;
    let mut data = exts.vec(2)?;
    match kind {
      0 => {
        let mut names = data.vec(2)?;
        if names.num(1)? == 0 {
          name = String::from_utf8(names.vec(2)?.0.to_vec()).ok();
        }
      }
      0xfe0d => ech = true,
      _ => {}
    }
  }

  Some((name, ech))
}

/// A cursor over TLS's bytes: big-endian numbers and vectors with a length before them.
struct Bytes<'a>(&'a [u8]);

impl<'a> Bytes<'a> {
  fn take(&mut self, n: usize) -> Option<&'a [u8]> {
    let (x, rest) = self.0.split_at_checked(n)?;
    self.0 = rest;
    Some(x)
  }

  fn num(&mut self, n: usize) -> Option<usize> {
    Some(self.take(n)?.iter().fold(0, |a, &b| a << 8 | b as usize))
  }

  fn vec(&mut self, n: usize) -> Option<Bytes<'a>> {
    let len = self.num(n)?;
    Some(Bytes(self.take(len)?))
  }
}

/// `host:port`; an IPv6 address in brackets is left for `name` to refuse.
fn split(authority: &str) -> Result<(&str, u16), String> {
  let (host, port) = authority.rsplit_once(':').ok_or_else(|| format!("{authority}: no port"))?;
  let port = port.parse().map_err(|_| format!("{authority}: not a port"))?;
  Ok((host, port))
}

/// A host's name as DNS has it: lowercase ASCII labels, no trailing dot. An address in any form
/// isn't one (`127.1`, `0x7f.1`, `2130706433`, `[::1]`): no top-level domain starts with a
/// digit. Nor are the Mac's own names: `localhost`, mDNS's `.local`, `.internal`, `.home.arpa`.
pub fn name(host: &str) -> Result<String, String> {
  let x = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
  let label = |l: &str| {
    !l.is_empty()
      && l.len() <= 63
      && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
      && !l.starts_with('-')
      && !l.ends_with('-')
  };
  if x.is_empty() || x.len() > 253 || !x.split('.').all(label) {
    return Err(format!("{host:?}: not a host's name"));
  }

  let last = x.rsplit('.').next().unwrap_or_default();
  if !last.starts_with(|c: char| c.is_ascii_alphabetic()) {
    return Err(format!("{host}: an address, not a name"));
  }

  let local = ["localhost", "local", "internal", "home.arpa", "lan"];
  if local.iter().any(|d| x == *d || x.ends_with(&format!(".{d}"))) {
    return Err(format!("{host}: a local name"));
  }

  Ok(x)
}

/// An `allow` line's pattern: a name, `*.domain` or `*`, as `Egress` matches it.
pub fn pattern(x: &str) -> Result<String, String> {
  match x.strip_prefix("*.") {
    _ if x == "*" => Ok(x.into()),
    Some(domain) => Ok(format!("*.{}", name(domain)?)),
    None => name(x),
  }
}

/// Whether an address is a public one, reached across the internet: not private, loopback,
/// link-local, CGNAT, multicast, reserved or for documentation; for IPv6 only global unicast
/// (2000::/3), and none that carries an IPv4 address (6to4, Teredo).
pub fn global(ip: IpAddr) -> bool {
  match ip {
    IpAddr::V4(x) => global4(x),
    IpAddr::V6(x) => {
      let s = x.segments();
      (s[0] & 0xe000) == 0x2000
        && s[0] != 0x2002 // 6to4
        && !(s[0] == 0x2001 && s[1] < 0x200) // Teredo, benchmarking, ORCHID, AMT and the like
        && !(s[0] == 0x2001 && s[1] == 0xdb8) // documentation
        && !(s[0] == 0x3fff && s[1] < 0x1000) // documentation (RFC 9637)
    }
  }
}

fn global4(x: Ipv4Addr) -> bool {
  let [a, b, c, _] = x.octets();
  !(a == 0
    || a == 10
    || a == 127
    || (a == 100 && (64..128).contains(&b))
    || (a == 169 && b == 254)
    || (a == 172 && (16..32).contains(&b))
    || (a == 192 && b == 168)
    || (a == 192 && b == 0 && (c == 0 || c == 2))
    || (a == 192 && b == 88 && c == 99)
    || (a == 198 && (18..20).contains(&b))
    || (a == 198 && b == 51 && c == 100)
    || (a == 203 && b == 0 && c == 113)
    || a >= 224)
}

/// Whether an address is on one of the Mac's networks: a Mac, its LAN's machines or a VPN's
/// may have public addresses.
fn near(ip: IpAddr, own: &[(IpAddr, u32)]) -> bool {
  own.iter().any(|&(x, prefix)| match (x, ip) {
    (IpAddr::V4(a), IpAddr::V4(b)) => {
      (a.to_bits() ^ b.to_bits()).checked_shr(32 - prefix) == Some(0)
    }
    (IpAddr::V6(a), IpAddr::V6(b)) => {
      (a.to_bits() ^ b.to_bits()).checked_shr(128 - prefix) == Some(0)
    }
    _ => false,
  })
}

/// The Mac's global addresses on every interface, each with its network's prefix length. A mask
/// wider than /16 (IPv4) or /48 (IPv6), as a VPN may set, counts as the address alone or its /64:
/// it would take in the internet.
fn own_nets() -> Vec<(IpAddr, u32)> {
  let mut out = Vec::new();
  let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
  // SAFETY: getifaddrs fills `list`, which is read here and freed once.
  unsafe {
    if libc::getifaddrs(&mut list) != 0 {
      return out;
    }

    let mut at = list;
    while !at.is_null() {
      out.extend(net((*at).ifa_addr, (*at).ifa_netmask));
      at = (*at).ifa_next;
    }

    libc::freeifaddrs(list);
  }

  // Not the link-local ones: no global address is near them.
  out.retain(|x| global(x.0));
  out
}

/// An interface's address and its network's prefix length, from getifaddrs.
///
/// # Safety
/// Each is null or a sockaddr of the family `a` says, as getifaddrs gives them.
unsafe fn net(a: *const libc::sockaddr, m: *const libc::sockaddr) -> Option<(IpAddr, u32)> {
  if a.is_null() || m.is_null() {
    return None;
  }

  // SAFETY: the caller's.
  unsafe {
    match (*a).sa_family as libc::c_int {
      libc::AF_INET => {
        let x = u32::from_be((*a.cast::<libc::sockaddr_in>()).sin_addr.s_addr);
        let prefix = u32::from_be((*m.cast::<libc::sockaddr_in>()).sin_addr.s_addr).leading_ones();
        Some((Ipv4Addr::from(x).into(), if prefix < 16 { 32 } else { prefix }))
      }
      libc::AF_INET6 => {
        let x = (*a.cast::<libc::sockaddr_in6>()).sin6_addr.s6_addr;
        let prefix = u128::from_be_bytes((*m.cast::<libc::sockaddr_in6>()).sin6_addr.s6_addr);
        let prefix = prefix.leading_ones();
        Some((Ipv6Addr::from(x).into(), if prefix < 48 { 64 } else { prefix }))
      }
      _ => None,
    }
  }
}

#[cfg(test)]
mod tests {
  use std::io::{BufRead, Read};
  use std::net::TcpListener;
  use std::thread;

  use super::*;

  #[test]
  fn the_log_takes_the_box_s_text_tamed() {
    assert_eq!(shown("a.com\r\nlodka: fake\x1b[2J"), "a.com\\r\\nlodka: fake\\u{1b}[2J");
    let long = "x".repeat(LOG_MAX + 10);
    assert_eq!(shown(&long), format!("{}...", "x".repeat(LOG_MAX)));
  }

  #[test]
  fn names() {
    for (x, want) in [
      ("GitHub.com.", "github.com"),
      ("registry-1.docker.io", "registry-1.docker.io"),
      ("xn--e1afmkfd.xn--p1ai", "xn--e1afmkfd.xn--p1ai"),
      ("1password.com", "1password.com"),
    ] {
      assert_eq!(name(x).as_deref(), Ok(want), "{x}");
    }

    for x in [
      "",
      "127.0.0.1",
      "127.1",
      "0x7f.1",
      "0x7f.0x1",
      "2130706433",
      "[::1]",
      "::1",
      "localhost",
      "x.localhost",
      "mac.local",
      "metadata.google.internal",
      "router.home.arpa",
      "nas.lan",
      "a..b",
      "-a.com",
      "a-.com",
      "a_b.com",
      "пример.рф",
      "a.com/x",
      "a.com:80",
    ] {
      assert!(name(x).is_err(), "{x}");
    }
  }

  #[test]
  fn patterns_match() {
    let e = Egress { allow: ["*.example.com", "api.example.org"].map(String::from).to_vec() };
    assert!(e.allows("a.example.com") && e.allows("a.b.example.com"));
    assert!(!e.allows("example.com") && !e.allows("badexample.com"));
    assert!(e.allows("api.example.org") && !e.allows("x.api.example.org"));
    assert!(Egress { allow: vec!["*".into()] }.allows("anything.com"));
    assert!(Egress::new(&[]).allows("registry.npmjs.org"));
    assert!(!Egress::new(&[]).allows("api.anthropic.com"), "the models' APIs: the gateway");

    assert_eq!(pattern("*.Example.com").as_deref(), Ok("*.example.com"));
    assert_eq!(pattern("*").as_deref(), Ok("*"));
    for x in ["*.", "**", "*example.com", "a.*.com", "10.0.0.1", "*.local"] {
      assert!(pattern(x).is_err(), "{x}");
    }

    for x in DEFAULT {
      assert_eq!(name(x).as_deref(), Ok(*x), "{x}");
    }
  }

  #[test]
  fn only_public_addresses() {
    for x in [
      "1.1.1.1",
      "140.82.121.4",
      "100.63.255.255",
      "100.128.0.1",
      "172.32.0.1",
      "2606:4700::6810:84e5",
      "2a02:6b8::2:242",
    ] {
      assert!(global(x.parse().unwrap()), "{x}");
    }

    for x in [
      "0.0.0.0",
      "10.1.2.3",
      "127.0.0.1",
      "100.64.0.1",
      "169.254.169.254",
      "172.16.0.1",
      "192.168.1.1",
      "192.0.0.8",
      "192.0.2.1",
      "192.88.99.1",
      "198.18.0.1",
      "198.51.100.1",
      "203.0.113.1",
      "224.0.0.1",
      "255.255.255.255",
      "::",
      "::1",
      "::ffff:127.0.0.1",
      "::ffff:8.8.8.8",
      "::127.0.0.1",
      "64:ff9b::7f00:1",
      "64:ff9b:1::1",
      "100::1",
      "2001::1",
      "2001:db8::1",
      "2002:7f00:1::1",
      "3fff::1",
      "fc00::1",
      "fd12:3456::1",
      "fe80::1",
      "ff02::1",
    ] {
      assert!(!global(x.parse().unwrap()), "{x}");
    }
  }

  #[test]
  fn the_macs_network_is_near() {
    let own = [("2a02:1:2:3:aaaa::1", 64), ("8.8.4.4", 32), ("5.6.7.8", 24)];
    let own: Vec<(IpAddr, u32)> = own.iter().map(|x| (x.0.parse().unwrap(), x.1)).collect();
    for (x, want) in [
      ("2a02:1:2:3::99", true),
      ("2a02:1:2:4::99", false),
      ("8.8.4.4", true),
      ("8.8.8.8", false),
      ("5.6.7.200", true),
      ("5.6.8.1", false),
    ] {
      assert_eq!(near(x.parse().unwrap(), &own), want, "{x}");
    }

    assert!(own_nets().iter().all(|x| global(x.0) && x.1 >= 16));
  }

  /// A request through the proxy over a Unix stream, as the box's arrives; its answer's first line.
  fn ask(e: Egress, request: &str) -> String {
    let (a, b) = UnixStream::pair().unwrap();
    let t = thread::spawn(move || e.serve(b));
    (&a).write_all(request.as_bytes()).unwrap();
    let mut line = String::new();
    BufReader::new(&a).read_line(&mut line).unwrap();
    drop(a);
    let _ = t.join();
    line
  }

  #[test]
  fn refuses_what_isnt_allowed() {
    let _lock = crate::tests::binding();
    let e = || Egress::new(&["*".into()]);
    for x in [
      "CONNECT 127.0.0.1:443 HTTP/1.1\r\n\r\n",
      "CONNECT [::1]:443 HTTP/1.1\r\n\r\n",
      "CONNECT localhost:443 HTTP/1.1\r\n\r\n",
      "CONNECT github.com:22 HTTP/1.1\r\n\r\n",
      "CONNECT github.com:80 HTTP/1.1\r\n\r\n",
      "GET http://github.com:443/ HTTP/1.1\r\n\r\n",
      "GET http://127.0.0.1/ HTTP/1.1\r\n\r\n",
    ] {
      assert!(ask(e(), x).starts_with("HTTP/1.1 403 "), "{x}");
    }

    let e = Egress::new(&[]);
    assert!(ask(e, "CONNECT example.com:443 HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 403 "));
    let e = Egress::new(&[]);
    assert!(ask(e, "GET https://github.com/ HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 400 "));
  }

  /// A ClientHello with one cipher suite, supported_versions and, if given, a server_name.
  fn client_hello(name: Option<&str>) -> Vec<u8> {
    hello_with(name, &[0, 43, 0, 3, 2, 3, 4])
  }

  /// As client_hello, with these extensions before the name.
  fn hello_with(name: Option<&str>, more: &[u8]) -> Vec<u8> {
    let mut exts = more.to_vec();
    if let Some(n) = name.map(str::as_bytes) {
      let len = n.len() as u16;
      exts.extend([0, 0]);
      exts.extend((len + 5).to_be_bytes());
      exts.extend((len + 3).to_be_bytes());
      exts.push(0);
      exts.extend(len.to_be_bytes());
      exts.extend(n);
    }

    let mut body = vec![3, 3];
    body.extend([7; 32]);
    body.extend([0, 0, 2, 0x13, 1, 1, 0]);
    body.extend((exts.len() as u16).to_be_bytes());
    body.extend(exts);
    let mut hs = vec![1, 0];
    hs.extend((body.len() as u16).to_be_bytes());
    hs.extend(body);
    let mut x = vec![0x16, 3, 1];
    x.extend((hs.len() as u16).to_be_bytes());
    x.extend(hs);
    x
  }

  #[test]
  fn the_name_a_tls_hello_asks_for() {
    let x = client_hello(Some("GitHub.com"));
    let (raw, msg) = hello(&mut &x[..]).unwrap();
    assert_eq!((&raw, &msg[..]), (&x, &x[5..]));
    assert_eq!(sni(&msg).as_deref(), Ok("GitHub.com"));
    let none = client_hello(None);
    assert!(sni(&none[5..]).is_err());
    for n in 0..msg.len() {
      assert!(sni(&msg[..n]).is_err(), "{n}");
    }

    // The hello in two records, then the next record left unread.
    let (a, b) = msg.split_at(40);
    let mut two = Vec::new();
    for part in [a, b] {
      two.extend([0x16, 3, 1]);
      two.extend((part.len() as u16).to_be_bytes());
      two.extend(part);
    }

    let next = [0x14, 3, 3, 0, 1, 1];
    let mut r = &[&two[..], &next].concat()[..];
    let (raw, got) = hello(&mut r).unwrap();
    assert_eq!((raw, got, r), (two, msg.clone(), &next[..]));

    // Encrypted Client Hello, its outer name allowed.
    let ech = hello_with(Some("github.com"), &[0xfe, 0x0d, 0, 2, 0, 0]);
    assert!(sni(&ech[5..]).unwrap_err().contains("Encrypted Client Hello"));

    // An alert, a record too long.
    for (i, b) in [(0, 0x15), (3, 0xff)] {
      let mut x = client_hello(Some("a.com"));
      x[i] = b;
      assert!(hello(&mut &x[..]).is_err(), "{i}");
    }

    let truncated = &client_hello(Some("a.com"))[..20];
    assert!(hello(&mut &truncated[..]).is_err());
  }

  /// The guest's side of a tunnel: a server lodka reached, as `dial` would have connected.
  #[test]
  fn tunnels_after_connect() {
    let _lock = crate::tests::binding();
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = server.local_addr().unwrap();
    thread::spawn(move || {
      let (mut c, _) = server.accept().unwrap();
      let mut buf = [0u8; 5];
      c.read_exact(&mut buf).unwrap();
      c.write_all(&buf).unwrap();
    });

    let (a, b) = UnixStream::pair().unwrap();
    let tcp = TcpStream::connect(addr).unwrap();
    thread::spawn(move || ports::relay(tcp, b));
    (&a).write_all(b"hello").unwrap();
    let mut buf = [0u8; 5];
    (&a).read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"hello");
  }
}
