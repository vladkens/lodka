// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! The guest's A and AAAA lookups answered by the Mac's resolver, `getaddrinfo`, as the Mac's own
//! programs find a name: /etc/hosts, a VPN's domains and mDNS's `.local` too. vmnet's DNS, at the
//! guest's gateway, answers /etc/hosts' names SERVFAIL and `.local` ones NXDOMAIN.

use std::ffi::{CStr, CString};
use std::io::{self, Read, Write};
use std::net::IpAddr;
use std::os::unix::net::UnixStream;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use lodka_proto::Lookup;

/// The longest line: `aaaa`, a name and its end.
const LINE_MAX: usize = 5 + 253 + 1;

/// How long an IPv6 lookup may take before an IPv4 address alone answers. macOS asks mDNS for 5 s
/// for a `.local` name's IPv6 address, one in /etc/hosts too (macOS 27.2), and musl gives up a
/// lookup after 5 s.
const V6_WAIT: Duration = Duration::from_secs(1);

/// Reads a lookup's line and answers what the Mac's resolver gives for it.
pub fn serve(mut x: UnixStream) -> io::Result<()> {
  let mut line = Vec::new();
  let mut b = [0u8; 1];
  loop {
    x.read_exact(&mut b)?;
    if b[0] == b'\n' {
      break;
    }

    if line.len() == LINE_MAX {
      return Err(io::Error::other("the name line is too long"));
    }

    line.push(b[0]);
  }

  let line = String::from_utf8(line).unwrap_or_default();
  let rep = match lodka_proto::parse_lookup_line(&line) {
    Some((v6, name)) => lookup_either(v6, name),
    None => Lookup::Failed(format!("not a lookup: {line:?}")),
  };

  writeln!(x, "{rep}")
}

/// The name's addresses of one family; none, not no name, when it has the other's, as musl drops
/// both answers on a no name. A last label of digits is an address to getaddrinfo: vmnet's DNS
/// answers that.
fn lookup_either(v6: bool, name: &str) -> Lookup {
  if name.rsplit('.').next().is_some_and(|x| x.bytes().all(|b| b.is_ascii_digit())) {
    return Lookup::Failed("a number".into());
  }

  match if v6 { lookup_v6(name) } else { lookup(false, name) } {
    Lookup::NoName if matches!(lookup(!v6, name), Lookup::Found(x) if !x.is_empty()) => {
      Lookup::Found(Vec::new())
    }
    x => x,
  }
}

/// The name's IPv6 addresses; none once `V6_WAIT` is up and the name has an IPv4 one, as the
/// lookup then goes on for long.
fn lookup_v6(name: &str) -> Lookup {
  let (tx, rx) = mpsc::channel();
  let owned = name.to_owned();
  thread::spawn(move || tx.send(lookup(true, &owned)));
  if let Ok(x) = rx.recv_timeout(V6_WAIT) {
    return x;
  }

  let v4 = lookup(false, name);
  match rx.try_recv() {
    Ok(x) => x,
    Err(_) if matches!(&v4, Lookup::Found(x) if !x.is_empty()) => Lookup::Found(Vec::new()),
    Err(_) => rx.recv().unwrap_or_else(|_| Lookup::Failed("lookup ended".into())),
  }
}

/// The name's IPv4 addresses, or its IPv6 ones (`v6`), in the resolver's order, each once; the
/// IPv4 ones macOS gives as IPv6 back as they were.
fn lookup(v6: bool, name: &str) -> Lookup {
  let Ok(c) = CString::new(name) else {
    return Lookup::Failed("not a name".into());
  };

  // SAFETY: getaddrinfo reads the name and hints and gives a list, walked only up to its end
  // and freed once; each address is read as its family's sockaddr.
  unsafe {
    let mut hints: libc::addrinfo = std::mem::zeroed();
    hints.ai_family = if v6 { libc::AF_INET6 } else { libc::AF_INET };
    hints.ai_socktype = libc::SOCK_STREAM;
    let mut list = std::ptr::null_mut();
    match libc::getaddrinfo(c.as_ptr(), std::ptr::null(), &hints, &mut list) {
      0 => {}
      libc::EAI_NONAME => return Lookup::NoName,
      libc::EAI_NODATA => return Lookup::Found(Vec::new()),
      rc => {
        let why = CStr::from_ptr(libc::gai_strerror(rc)).to_string_lossy();
        return Lookup::Failed(why.into_owned());
      }
    }

    let mut ips = Vec::new();
    let mut at = list;
    while !at.is_null() {
      let ai = &*at;
      let ip = match ai.ai_family {
        libc::AF_INET => {
          let sa = &*ai.ai_addr.cast::<libc::sockaddr_in>();
          Some(IpAddr::from(sa.sin_addr.s_addr.to_ne_bytes()))
        }
        libc::AF_INET6 => {
          let sa = &*ai.ai_addr.cast::<libc::sockaddr_in6>();
          Some(IpAddr::from(sa.sin6_addr.s6_addr))
        }
        _ => None,
      };

      if let Some(ip) = ip.map(|x| x.to_canonical()).filter(|x| !ips.contains(x)) {
        ips.push(ip);
      }

      at = ai.ai_next;
    }

    libc::freeaddrinfo(list);
    Lookup::Found(ips)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn looks_up_as_the_mac_does() {
    // Every Mac's /etc/hosts has these.
    let Lookup::Found(ips) = lookup(false, "localhost") else { panic!("localhost") };
    assert_eq!(ips, ["127.0.0.1".parse::<IpAddr>().unwrap()]);
    let Lookup::Found(ips) = lookup_v6("localhost") else { panic!("localhost") };
    assert!(ips.contains(&"::1".parse().unwrap()), "{ips:?}");
    let Lookup::Found(ips) = lookup(false, "broadcasthost") else { panic!("broadcasthost") };
    assert_eq!(ips, ["255.255.255.255".parse::<IpAddr>().unwrap()]);
    let Lookup::Found(ips) = lookup(true, "broadcasthost") else { panic!("broadcasthost") };
    assert_eq!(ips, ["255.255.255.255".parse::<IpAddr>().unwrap()], "mapped back");

    for x in ["1.2.3.4", "127.1", "12345"] {
      assert!(matches!(lookup_either(false, x), Lookup::Failed(_)), "{x}");
    }

    assert!(matches!(lookup_either(false, "nonexistent.invalid"), Lookup::NoName));
  }

  #[test]
  fn answers_a_line() {
    let (a, mut b) = UnixStream::pair().unwrap();
    let t = std::thread::spawn(move || serve(a));
    b.write_all(b"a broadcasthost\n").unwrap();
    let mut rep = String::new();
    b.read_to_string(&mut rep).unwrap();
    t.join().unwrap().unwrap();
    assert_eq!(rep, "found 255.255.255.255\n");

    let (a, mut b) = UnixStream::pair().unwrap();
    let t = std::thread::spawn(move || serve(a));
    b.write_all(b"mx broadcasthost\n").unwrap();
    let mut rep = String::new();
    b.read_to_string(&mut rep).unwrap();
    t.join().unwrap().unwrap();
    assert!(rep.starts_with("failed not a lookup"), "{rep}");

    let (a, mut b) = UnixStream::pair().unwrap();
    let t = std::thread::spawn(move || serve(a));
    b.write_all(&[b'a'; LINE_MAX + 1]).unwrap();
    assert!(t.join().unwrap().is_err());
  }
}
