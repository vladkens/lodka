// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! The Mac as containers reach it, `host.docker.internal`: its address on the shared network, the
//! guest's gateway, whose TCP iptables redirects here and lodka joins to the Mac's localhost, and
//! whose DNS answers the name here and passes the rest on to the Mac's.

use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::Duration;

use lodka_proto::HOST_PORT;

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
/// through lodka. Taken already by the kernel, it resets when lodka can't connect, as near as the
/// guest gets to a refusal. One not redirected, made to this port itself, closes.
fn reach(x: TcpStream) -> io::Result<()> {
  let to = sys::original_dst(&x)?;
  if Some(to.ip()) != ADDR.get().map(|&x| x.into()) {
    return Ok(());
  }

  match lodka(to.port()) {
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

/// A stream to `port` on the Mac's localhost, once lodka says it connected; None when it
/// couldn't, as nothing listens there.
fn lodka(port: u16) -> io::Result<Option<UnixStream>> {
  let mut v = sys::vsock_connect(HOST_PORT)?;
  writeln!(v, "{port}")?;
  // lodka's line, empty or why not: only whether it is empty matters.
  let mut b = [0u8; 1];
  v.read_exact(&mut b)?;
  Ok((b[0] == b'\n').then_some(v))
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
