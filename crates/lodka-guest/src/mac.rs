// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! The Mac as containers reach it, `host.docker.internal`: its address on the shared network, the
//! guest's gateway, whose TCP iptables redirects here and lodka joins to the Mac's localhost, and
//! whose DNS answers the name here and passes the rest on to the Mac's. And TCP to the Mac's
//! routes into a VPN, which vmnet's NAT doesn't take: redirected here too, lodka connects to it.

use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use lodka_proto::{HOST_PORT, Port, Route};

use crate::{log, sys};

pub const NAME: &str = "host.docker.internal";
/// Where iptables redirects what goes to the Mac, TCP and UDP, on every address: tcpmux, which
/// no one publishes and only root takes.
pub const PORT: u16 = 1;
/// The Mac's address, once `start` redirects it here.
pub static ADDR: OnceLock<Ipv4Addr> = OnceLock::new();
/// What the queries passed on to the Mac's DNS are marked with, so they aren't redirected back.
const MARK: u32 = 0x6c6f_646b; // "lodk"
/// How long the answer stays in a resolver's cache: the address is the VM's for its run.
const TTL: u32 = 60;
/// How long a query passed on waits for the Mac's DNS, as musl's resolver waits in all.
const DNS_WAIT: Duration = Duration::from_secs(5);
/// The queries passed on at once, a thread each; past it they're dropped, and asked again.
const DNS_FLIGHT: usize = 256;
static FLIGHT: AtomicUsize = AtomicUsize::new(0);
/// The nat chain TCP to a VPN's routes goes through, from containers and the guest.
const VPN_CHAIN: &str = "LODKA-VPN";
/// Its second step: TCP from the guest's own networks, to a VPN's routes.
const VPN_TO: &str = "LODKA-VPN-TO";
/// The Mac's routes into a VPN, and the guest's networks its rules leave out, as the chain has
/// them.
static VPN: Mutex<(Vec<Route>, Vec<Route>)> = Mutex::new((Vec::new(), Vec::new()));

/// Redirects the Mac's address, the default route's gateway, here, once DHCP gave it. Before
/// dockerd, whose `host-gateway` it is.
pub fn start() -> io::Result<()> {
  let gw = sys::gateway().ok_or_else(|| io::Error::other("no default route"))?;
  let me = sys::ipv4("eth0").ok_or_else(|| io::Error::other("no address"))?;
  ADDR.set(gw).map_err(|_| io::Error::other("started twice"))?;
  let tcp = TcpListener::bind((Ipv4Addr::UNSPECIFIED, PORT))?;
  let udp = Arc::new(UdpSocket::bind((Ipv4Addr::UNSPECIFIED, PORT))?);
  restore(&rules(gw, me))?;

  thread::Builder::new().name("mac-tcp".into()).spawn(move || accept(tcp))?;
  thread::Builder::new().name("mac-dns".into()).spawn(move || dns(udp, gw))?;
  thread::Builder::new().name("vpn".into()).spawn(recheck_vpn)?;
  Ok(())
}

/// iptables-restore's lines for the Mac at `gw`, added to what is there: TCP to any port but the
/// DNS's, and DNS (dockerd asks for its networks' containers from the guest) but lodka-guest's.
/// The guest's DNS to its address `me`, not REDIRECT's 127.0.0.1: an answer leaves from there.
fn rules(gw: Ipv4Addr, me: Ipv4Addr) -> String {
  let to = format!("-d {gw}/32");
  let go = format!("-j REDIRECT --to-ports {PORT}");
  let own = format!("-m mark ! --mark {MARK}");
  [
    "*nat".into(),
    format!(":{VPN_CHAIN} - [0:0]"),
    format!("-I PREROUTING -p tcp -j {VPN_CHAIN}"),
    format!("-I OUTPUT -p tcp {own} -j {VPN_CHAIN}"),
    format!("-I PREROUTING {to} -p tcp ! --dport 53 {go}"),
    format!("-I PREROUTING {to} -p udp --dport 53 {go}"),
    format!("-I OUTPUT {to} -p tcp ! --dport 53 {go}"),
    format!("-I OUTPUT {to} -p udp --dport 53 {own} -j DNAT --to-destination {me}:{PORT}"),
    "COMMIT\n".into(),
  ]
  .join("\n")
}

/// Runs iptables-restore with `lines`, keeping the rules there; only while booting, before the
/// reaper takes every exit.
fn restore(lines: &str) -> io::Result<()> {
  let mut c = Command::new("iptables-restore").arg("--noflush").stdin(Stdio::piped()).spawn()?;
  let wrote = c.stdin.take().map_or(Ok(()), |mut x| x.write_all(lines.as_bytes()));
  let st = c.wait()?;
  wrote?;
  match st.success() {
    true => Ok(()),
    false => Err(io::Error::other(format!("iptables-restore: {st}"))),
  }
}

// MARK: TCP

fn accept(l: TcpListener) {
  for x in l.incoming() {
    let x = match x {
      Ok(x) => x,
      Err(e) => {
        log!("{NAME}: {e}");
        thread::sleep(Duration::from_millis(100));
        continue;
      }
    };

    // Out of threads, the connection closes as `run` drops.
    let run = move || {
      if let Err(e) = reach(x) {
        log!("{NAME}: {e}");
      }
    };
    if let Err(e) = thread::Builder::new().spawn(run) {
      log!("{NAME}: {e}");
    }
  }
}

/// Joins a connection redirected from the Mac's address to the same port of the Mac's localhost,
/// or one to a VPN's address to it from the Mac, through lodka. Taken by the kernel already, it
/// resets when lodka can't connect; one made to this port itself closes.
fn reach(x: TcpStream) -> io::Result<()> {
  let to = sys::original_dst(&x)?;
  let port = match to.ip() {
    ip if Some(ip) == ADDR.get().map(|&x| x.into()) => Port::from(to.port()),
    IpAddr::V4(ip) if is_vpn(ip) => Port { ip: Some(ip.into()), num: to.port() },
    _ => return Ok(()),
  };

  match lodka(port) {
    Ok(Some(v)) => {
      x.set_nodelay(true)?;
      // As the vsock streams: a UnixStream only reads, writes and shuts down its descriptor.
      sys::splice(v, UnixStream::from(OwnedFd::from(x)))
    }
    Ok(None) => {
      sys::reset(x);
      Ok(())
    }
    Err(e) => {
      sys::reset(x);
      Err(e)
    }
  }
}

/// A stream to `port` on the Mac's localhost, or at a VPN's address, once lodka says it
/// connected; None when it couldn't, as nothing listens there.
fn lodka(port: Port) -> io::Result<Option<UnixStream>> {
  let mut v = sys::vsock_connect(HOST_PORT)?;
  writeln!(v, "{port}")?;
  // lodka's line, empty or why not: only whether it is empty matters.
  let mut b = [0u8; 1];
  v.read_exact(&mut b)?;
  Ok((b[0] == b'\n').then_some(v))
}

// MARK: VPN

/// Whether `ip` is in a VPN's route and none of the guest's own, as the chain's rules say: one
/// made to this port itself, the guest's own address, would come back here through the Mac.
fn is_vpn(ip: Ipv4Addr) -> bool {
  let vpn = VPN.lock().unwrap();
  let has = |x: &[Route]| x.iter().any(|x| x.contains(ip));
  !ip.is_loopback() && has(&vpn.0) && !has(&vpn.1)
}

/// Sends TCP to the Mac's routes into a VPN, `routes`, through lodka from now on.
pub fn set_vpn(routes: Vec<Route>) {
  let mut vpn = VPN.lock().unwrap();
  let res = own_routes().and_then(|own| {
    apply(&routes, &own)?;
    *vpn = (routes, own);
    Ok(())
  });
  if let Err(e) = res {
    log!("{NAME}: VPN routes: {e}");
  }
}

/// Keeps the guest's networks out of the VPN's rules as they come: a network dockerd makes inside
/// a VPN's route stays the guest's, as a Linux host's does. Its route comes before a container.
fn recheck_vpn() {
  let mut changes = match sys::route_changes() {
    Ok(x) => x,
    Err(e) => return log!("{NAME}: the guest's routes: {e}"),
  };

  let mut buf = vec![0u8; 16 << 10];
  loop {
    // Too many changes at once lose some (ENOBUFS): the routes are read anew either way.
    if let Err(e) = changes.read(&mut buf)
      && !matches!(e.raw_os_error(), Some(libc::ENOBUFS | libc::EINTR))
    {
      log!("{NAME}: the guest's routes: {e}");
      return;
    }

    let mut vpn = VPN.lock().unwrap();
    if vpn.0.is_empty() {
      continue;
    }

    match own_routes() {
      Ok(own) if own != vpn.1 => match apply(&vpn.0, &own) {
        Ok(()) => vpn.1 = own,
        Err(e) => log!("{NAME}: VPN routes: {e}"),
      },
      Ok(_) => {}
      Err(e) => log!("{NAME}: /proc/net/route: {e}"),
    }
  }
}

fn apply(routes: &[Route], own: &[Route]) -> io::Result<()> {
  let args = ["-w", "5", "--noflush"];
  crate::run_input("iptables-restore", &args, vpn_rules(routes, own).as_bytes())
}

/// The VPN chains' rules, all anew: TCP to the guest's own addresses and networks stays, and so
/// does TCP from elsewhere, which the guest's bridges pass between containers with sources of
/// their own (a kind cluster's pods); the rest to a VPN's routes goes to lodka-guest.
fn vpn_rules(routes: &[Route], own: &[Route]) -> String {
  let mut x = vec!["*nat".into()];
  for c in [VPN_CHAIN, VPN_TO] {
    x.extend([format!(":{c} - [0:0]"), format!("-F {c}")]);
  }

  if !routes.is_empty() {
    x.push(format!("-A {VPN_CHAIN} -m addrtype --dst-type LOCAL -j RETURN"));
    x.extend(own.iter().map(|r| format!("-A {VPN_CHAIN} -d {r} -j RETURN")));
    x.extend(own.iter().map(|r| format!("-A {VPN_CHAIN} -s {r} -j {VPN_TO}")));
    let go = format!("-j REDIRECT --to-ports {PORT}");
    x.extend(routes.iter().map(|r| format!("-A {VPN_TO} -d {r} {go}")));
  }

  x.push("COMMIT\n".into());
  x.join("\n")
}

/// The guest's networks, which it reaches itself: its routes with no gateway but the default.
fn own_routes() -> io::Result<Vec<Route>> {
  Ok(parse_routes(&std::fs::read_to_string("/proc/net/route")?))
}

/// /proc/net/route's networks with no gateway: each line an interface, then its destination,
/// gateway, flags and the rest, the mask eighth, addresses in hex as the kernel holds them.
fn parse_routes(text: &str) -> Vec<Route> {
  let hex = |x: &str| u32::from_str_radix(x, 16).ok().map(|x| Ipv4Addr::from(x.to_ne_bytes()));
  let mut out = Vec::new();
  for line in text.lines().skip(1) {
    let f: Vec<&str> = line.split_whitespace().collect();
    let (Some(dst), Some(gw), Some(mask)) = (f.get(1), f.get(2), f.get(7)) else { continue };
    let (Some(dst), Some(gw), Some(mask)) = (hex(dst), hex(gw), hex(mask)) else { continue };
    let len = u32::from(mask).leading_ones() as u8;
    let r = Route::new(dst, len);
    if f[0] != "lo" && gw.is_unspecified() && len > 0 && !out.contains(&r) {
      out.push(r);
    }
  }

  out
}

// MARK: DNS

/// Answers the DNS queries redirected from the Mac's DNS: the name here, the rest passed on.
fn dns(s: Arc<UdpSocket>, gw: Ipv4Addr) {
  let mut buf = vec![0u8; 65535];
  loop {
    let (n, from) = match s.recv_from(&mut buf) {
      Ok(x) => x,
      Err(e) => {
        log!("{NAME}: dns: {e}");
        thread::sleep(Duration::from_millis(100));
        continue;
      }
    };

    let q = &buf[..n];
    if let Some(rep) = answer(q, gw) {
      let _ = s.send_to(&rep, from);
      continue;
    }

    // Shorter than a DNS header: nothing to pass on.
    if n < 12 {
      continue;
    }

    if FLIGHT.fetch_add(1, Ordering::AcqRel) >= DNS_FLIGHT {
      FLIGHT.fetch_sub(1, Ordering::AcqRel);
      continue;
    }

    let (q, s) = (q.to_vec(), s.clone());
    let run = move || {
      pass(&s, &q, from, SocketAddr::from((gw, 53)));
      FLIGHT.fetch_sub(1, Ordering::AcqRel);
    };
    if thread::Builder::new().spawn(run).is_err() {
      FLIGHT.fetch_sub(1, Ordering::AcqRel);
    }
  }
}

/// Asks the Mac's DNS, from a port of its own, and gives its answer to the query's id back to
/// whoever asked; no answer in time, none.
fn pass(s: &UdpSocket, q: &[u8], from: SocketAddr, to: SocketAddr) {
  let ask = || -> io::Result<()> {
    let u = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    sys::mark(&u, MARK)?;
    u.connect(to)?;
    u.set_read_timeout(Some(DNS_WAIT))?;
    u.send(q)?;
    let mut rep = vec![0u8; 65535];
    loop {
      let n = u.recv(&mut rep)?;
      if n >= 2 && rep[..2] == q[..2] {
        s.send_to(&rep[..n], from)?;
        return Ok(());
      }
    }
  };

  let _ = ask();
}

/// The answer to a query (RFC 1035 4.1) for `NAME`: its A record, `ip`, and no record of any
/// other type, as the name has no IPv6 address. None for any other query, which the Mac's DNS
/// answers.
fn answer(q: &[u8], ip: Ipv4Addr) -> Option<Vec<u8>> {
  const A: u16 = 1;
  const ANY: u16 = 255;
  const IN: u16 = 1;
  let u16_at = |i: usize| Some(u16::from_be_bytes(q.get(i..i + 2)?.try_into().ok()?));
  let flags = u16_at(2)?;
  // A standard query, not an answer, with one question.
  if flags & 0xf800 != 0 || u16_at(4)? != 1 {
    return None;
  }

  let mut name = Vec::new();
  let mut i = 12;
  loop {
    let len = *q.get(i)? as usize;
    i += 1;
    if len == 0 {
      break;
    }

    // A compression pointer: never in a question that starts the message.
    if len > 63 {
      return None;
    }

    if !name.is_empty() {
      name.push(b'.');
    }

    name.extend(q.get(i..i + len)?.to_ascii_lowercase());
    i += len;
  }

  let (kind, class) = (u16_at(i)?, u16_at(i + 2)?);
  if name != NAME.as_bytes() {
    return None;
  }

  let found = matches!(kind, A | ANY) && class == IN;
  // The question as asked, its letters' case too, which a resolver may check.
  let question = &q[12..i + 4];
  // An answer (QR), from the name's own server (AA), recursion as asked (RD) and offered (RA).
  let flags = 0x8000 | 0x0400 | (flags & 0x0100) | 0x0080;
  let mut rep = q[..2].to_vec();
  for x in [flags, 1, found as u16, 0, 0] {
    rep.extend(x.to_be_bytes());
  }

  rep.extend(question);
  if found {
    // The name by a pointer to the question's, at 12.
    rep.extend([0xc0, 12]);
    rep.extend(A.to_be_bytes());
    rep.extend(IN.to_be_bytes());
    rep.extend(TTL.to_be_bytes());
    rep.extend(4u16.to_be_bytes());
    rep.extend(ip.octets());
  }

  Some(rep)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_guests_own_networks() {
    let text = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT
eth0\t00000000\t0140A8C0\t0003\t0\t0\t0\t00000000\t0\t0\t0
eth0\t0040A8C0\t00000000\t0001\t0\t0\t0\t00FFFFFF\t0\t0\t0
docker0\t000011AC\t00000000\t0001\t0\t0\t0\t0000FFFF\t0\t0\t0
br-1\t0000000A\t00000000\t0001\t0\t0\t0\t000000FF\t0\t0\t0
lo\t0000007F\t00000000\t0001\t0\t0\t0\t000000FF\t0\t0\t0
";
    let own: Vec<_> = parse_routes(text).iter().map(|x| x.to_string()).collect();
    assert_eq!(own, ["192.168.64.0/24", "172.17.0.0/16", "10.0.0.0/8"]);
  }

  #[test]
  fn sends_a_vpns_routes_to_lodka() {
    let routes = ["10.0.0.0/8".parse().unwrap(), "0.0.0.0/1".parse().unwrap()];
    let own = ["172.17.0.0/16".parse().unwrap()];
    let rules = vpn_rules(&routes, &own);
    let empty = format!(":{VPN_CHAIN} - [0:0]\n-F {VPN_CHAIN}\n:{VPN_TO} - [0:0]\n-F {VPN_TO}");
    let want = format!(
      "*nat\n{empty}\n\
       -A {VPN_CHAIN} -m addrtype --dst-type LOCAL -j RETURN\n\
       -A {VPN_CHAIN} -d 172.17.0.0/16 -j RETURN\n\
       -A {VPN_CHAIN} -s 172.17.0.0/16 -j {VPN_TO}\n\
       -A {VPN_TO} -d 10.0.0.0/8 -j REDIRECT --to-ports 1\n\
       -A {VPN_TO} -d 0.0.0.0/1 -j REDIRECT --to-ports 1\nCOMMIT\n"
    );
    assert_eq!(rules, want);
    // None: the chains emptied.
    assert_eq!(vpn_rules(&[], &own), format!("*nat\n{empty}\nCOMMIT\n"));
  }

  /// A query of one question, with EDNS's OPT record after it, as dig and resolvers send.
  fn query(name: &str, kind: u16) -> Vec<u8> {
    let mut q = vec![0xab, 0xcd, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 1];
    for x in name.split('.') {
      q.push(x.len() as u8);
      q.extend(x.as_bytes());
    }

    q.push(0);
    q.extend(kind.to_be_bytes());
    q.extend(1u16.to_be_bytes());
    q.extend([0, 0, 41, 4, 0xd0, 0, 0, 0, 0, 0, 0]);
    q
  }

  #[test]
  fn answers_the_name_alone() {
    let ip = Ipv4Addr::new(192, 168, 64, 1);
    let q = query("Host.Docker.Internal", 1);
    let rep = answer(&q, ip).unwrap();
    let question = &q[12..q.len() - 11];
    assert_eq!(&rep[..12], [0xab, 0xcd, 0x85, 0x80, 0, 1, 0, 1, 0, 0, 0, 0]);
    assert_eq!(&rep[12..12 + question.len()], question, "the question as asked");
    let rr = &rep[12 + question.len()..];
    assert_eq!(rr, [0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 192, 168, 64, 1]);

    // IPv6: the name is there, with no such record.
    let rep = answer(&query(NAME, 28), ip).unwrap();
    assert_eq!(&rep[2..12], [0x85, 0x80, 0, 1, 0, 0, 0, 0, 0, 0]);
    assert_eq!(rep.len(), 12 + NAME.len() + 2 + 4);

    for name in ["example.com", "host.docker.internal.lan", "docker.internal"] {
      assert_eq!(answer(&query(name, 1), ip), None, "{name}");
    }

    // An answer, an update, two questions, a message cut short.
    let mut x = q.clone();
    x[2] |= 0x80;
    assert_eq!(answer(&x, ip), None);
    let mut x = q.clone();
    x[2] |= 0x28;
    assert_eq!(answer(&x, ip), None);
    let mut x = q.clone();
    x[5] = 2;
    assert_eq!(answer(&x, ip), None);
    for n in 0..q.len() - 11 {
      assert_eq!(answer(&q[..n], ip), None, "{n} bytes");
    }
  }

  #[test]
  fn the_rules_redirect_the_mac() {
    let rules = rules(Ipv4Addr::new(192, 168, 64, 1), Ipv4Addr::new(192, 168, 64, 2));
    assert!(rules.starts_with("*nat\n") && rules.ends_with("\nCOMMIT\n"), "{rules}");
    let tcp = "-d 192.168.64.1/32 -p tcp ! --dport 53 -j REDIRECT --to-ports 1";
    assert!(rules.contains(&format!("-I PREROUTING {tcp}\n")), "{rules}");
    assert!(rules.contains(&format!("-I OUTPUT {tcp}\n")), "{rules}");
    let dns = "-I PREROUTING -d 192.168.64.1/32 -p udp --dport 53 -j REDIRECT --to-ports 1\n";
    assert!(rules.contains(dns), "{rules}");
    let own = "-I OUTPUT -d 192.168.64.1/32 -p udp --dport 53 -m mark ! --mark 1819239531 ";
    assert!(rules.contains(&format!("{own}-j DNAT --to-destination 192.168.64.2:1\n")), "{rules}");
  }
}
