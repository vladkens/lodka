// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! The Mac's routes into a VPN. vmnet's NAT takes the guest's packets out of the Mac's primary
//! interface alone: one routed into a VPN's tunnel leaves with the guest's address and gets no
//! answer (docker/for-mac#5322, Kiri's host egress). lodka tells the guest these routes, and
//! connects from the Mac for each TCP connection the guest sends there (ports.rs's `reach`).

use std::collections::HashSet;
use std::ffi::CStr;
use std::io;
use std::net::Ipv4Addr;

use lodka_proto::Route;

/// Tunnel interfaces vmnet's NAT doesn't take packets out of, as Kiri found: utun (WireGuard,
/// Tailscale, most VPN apps), ipsec, ppp, gpd (GlobalProtect), feth (ZeroTier).
const TUNNELS: [&str; 5] = ["utun", "ipsec", "ppp", "gpd", "feth"];

/// The Mac's IPv4 routes through a tunnel now, sorted, none inside another: a VPN's own
/// (`10.0.0.0/8`), or all (`0.0.0.0/1` and `128.0.0.0/1`, `0.0.0.0/0`) for one that takes all
/// traffic.
pub fn routes() -> io::Result<Vec<Route>> {
  Ok(tunnels(&dump()?, name_of))
}

/// The routing table, IPv4's, as `route -n get` reads it: one message per route.
fn dump() -> io::Result<Vec<u8>> {
  let mut mib = [libc::CTL_NET, libc::PF_ROUTE, 0, libc::AF_INET, libc::NET_RT_DUMP, 0];
  loop {
    let mut size = 0;
    let none = std::ptr::null_mut();
    // SAFETY: sysctl with no buffer only says how big the table is.
    if unsafe { libc::sysctl(mib.as_mut_ptr(), 6, none, &mut size, none, 0) } < 0 {
      return Err(io::Error::last_os_error());
    }

    // Room for routes added before the second call; too few, and it is asked again.
    let mut buf = vec![0u8; size + size / 4 + 4096];
    let mut got = buf.len();
    // SAFETY: sysctl writes at most `got` bytes into `buf` and says how many it wrote.
    let rc =
      unsafe { libc::sysctl(mib.as_mut_ptr(), 6, buf.as_mut_ptr().cast(), &mut got, none, 0) };
    if rc == 0 {
      buf.truncate(got);
      return Ok(buf);
    }

    let e = io::Error::last_os_error();
    if e.raw_os_error() != Some(libc::ENOMEM) {
      return Err(e);
    }
  }
}

fn name_of(index: u16) -> Option<String> {
  let mut buf = [0 as libc::c_char; libc::IF_NAMESIZE];
  // SAFETY: if_indextoname writes a name of at most IF_NAMESIZE bytes, its end too, into `buf`.
  let name = unsafe { libc::if_indextoname(index as u32, buf.as_mut_ptr()) };
  // SAFETY: on success it returned `buf`, now ended by a 0.
  (!name.is_null()).then(|| unsafe { CStr::from_ptr(name) }.to_string_lossy().into_owned())
}

fn is_tunnel(name: &str) -> bool {
  TUNNELS.iter().any(|x| {
    name.strip_prefix(x).is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
  })
}

/// The routes through a tunnel in `dump`'s messages, each one's interface named by `name_of`.
/// A route scoped to an interface takes no traffic, but a tunnel's scoped default does when the
/// tunnel has no network route: macOS sends all traffic into it by policy (`includeAllNetworks`).
fn tunnels(buf: &[u8], name_of: impl Fn(u16) -> Option<String>) -> Vec<Route> {
  let hdr = size_of::<libc::rt_msghdr>();
  let skip = libc::RTF_WASCLONED | libc::RTF_LLINFO | libc::RTF_REJECT | libc::RTF_BLACKHOLE;
  let (mut out, mut scoped, mut own) = (Vec::new(), HashSet::new(), HashSet::new());
  let mut at = 0;
  while at + hdr <= buf.len() {
    let len = u16::from_ne_bytes([buf[at], buf[at + 1]]) as usize;
    if len < hdr || at + len > buf.len() {
      break;
    }

    let msg = &buf[at..at + len];
    at += len;
    // SAFETY: `msg` holds a whole header, read unaligned.
    let h: libc::rt_msghdr = unsafe { std::ptr::read_unaligned(msg.as_ptr().cast()) };
    let up = h.rtm_flags & libc::RTF_UP != 0 && h.rtm_flags & skip == 0;
    if h.rtm_version != libc::RTM_VERSION as u8 || !up {
      continue;
    }

    let Some((dst, bits)) = dst_of(&msg[hdr..], h.rtm_addrs) else { continue };
    let route = Route::new(dst, if h.rtm_flags & libc::RTF_HOST != 0 { 32 } else { bits });
    if !name_of(h.rtm_index).is_some_and(|x| is_tunnel(&x)) || !is_unicast(route) {
      continue;
    }

    if h.rtm_flags & libc::RTF_IFSCOPE != 0 {
      if route.len == 0 {
        scoped.insert(h.rtm_index);
      }

      continue;
    }

    if route.len < 32 {
      own.insert(h.rtm_index);
    }

    out.push(route);
  }

  if scoped.difference(&own).next().is_some() {
    out.push(Route::new(Ipv4Addr::UNSPECIFIED, 0));
  }

  // Widest first, each kept unless one kept already holds it.
  out.sort_by_key(|x| (x.len, x.net));
  let mut kept: Vec<Route> = Vec::new();
  for x in out {
    if !kept.iter().any(|k| k.contains(x.net)) {
      kept.push(x);
    }
  }

  kept.sort();
  kept
}

/// A route's destination and its netmask's bits, from the addresses after its header: one per
/// bit of `addrs`, in the bits' order, each padded to 4 bytes; a netmask may stop short, the rest
/// of it zeros. No netmask: a host route.
fn dst_of(mut b: &[u8], addrs: i32) -> Option<(Ipv4Addr, u8)> {
  let (mut dst, mut bits) = (None, 32);
  for i in 0..libc::RTAX_MAX {
    if addrs & (1 << i) == 0 {
      continue;
    }

    let len = *b.first()? as usize;
    let sa = b.get(..len)?;
    if i == libc::RTAX_DST {
      dst = (len >= 8 && sa[1] == libc::AF_INET as u8)
        .then(|| Ipv4Addr::new(sa[4], sa[5], sa[6], sa[7]));
    } else if i == libc::RTAX_NETMASK {
      let mut mask = [0u8; 4];
      for (j, x) in sa.iter().skip(4).take(4).enumerate() {
        mask[j] = *x;
      }

      bits = u32::from_be_bytes(mask).leading_ones() as u8;
    }

    b = b.get(if len == 0 { 4 } else { len.next_multiple_of(4) }..)?;
  }

  Some((dst?, bits))
}

/// Whether a route goes to unicast addresses beyond the Mac: not its loopback, link-local,
/// multicast or broadcast ones.
fn is_unicast(r: Route) -> bool {
  let ip = r.net;
  !(ip.is_loopback() || ip.is_link_local() || ip.is_multicast() || ip.octets()[0] >= 240)
    && !(r.len == 32 && ip.is_unspecified())
}

/// Whether lodka connects to `ip` for the guest, a VPN's address: not the Mac's loopback, which
/// a connection to the gateway reaches, nor any address no host has.
pub fn is_reachable(ip: Ipv4Addr) -> bool {
  is_unicast(Route::new(ip, 32))
}

#[cfg(test)]
mod tests {
  use super::*;

  /// A route's message as the table's dump has it: the header, the destination, a gateway of
  /// the link (AF_LINK, 20 bytes), and a netmask of `mask` bytes, if any.
  fn msg(index: u16, flags: i32, dst: [u8; 4], mask: Option<&[u8]>) -> Vec<u8> {
    let hdr = size_of::<libc::rt_msghdr>();
    let mut m = vec![0u8; hdr];
    m.extend([16, libc::AF_INET as u8, 0, 0]);
    m.extend(dst);
    m.extend([0; 8]);
    m.extend([20, libc::AF_LINK as u8]);
    m.extend([0; 18]);

    let mut addrs = libc::RTA_DST | libc::RTA_GATEWAY;
    if let Some(mask) = mask {
      addrs |= libc::RTA_NETMASK;
      let len = if mask.is_empty() { 0 } else { 4 + mask.len() };
      let mut sa = vec![len as u8, 0, 0, 0];
      sa.extend(mask);
      sa.resize(if len == 0 { 4 } else { len.next_multiple_of(4) }, 0);
      m.extend(sa);
    }

    // SAFETY: rt_msghdr is plain data; the header is written over the zeros it starts as.
    let mut h: libc::rt_msghdr = unsafe { std::mem::zeroed() };
    h.rtm_msglen = m.len() as u16;
    h.rtm_version = libc::RTM_VERSION as u8;
    h.rtm_type = libc::RTM_GET as u8;
    h.rtm_index = index;
    h.rtm_flags = libc::RTF_UP | flags;
    h.rtm_addrs = addrs;
    // SAFETY: `m` starts with `hdr` bytes for the header.
    unsafe { std::ptr::write_unaligned(m.as_mut_ptr().cast(), h) };
    m
  }

  fn names(i: u16) -> Option<String> {
    ["", "en0", "utun4", "ipsec0", "utun5", "", "lo0"].get(i as usize).map(|x| x.to_string())
  }

  fn routes_in(msgs: &[Vec<u8>]) -> Vec<String> {
    tunnels(&msgs.concat(), names).iter().map(|x| x.to_string()).collect()
  }

  #[test]
  fn routes_into_a_vpn() {
    let (scope, host) = (libc::RTF_IFSCOPE, libc::RTF_HOST);
    let msgs = [
      msg(1, libc::RTF_GATEWAY, [0, 0, 0, 0], Some(&[])), // en0's default
      msg(1, 0, [192, 168, 8, 0], Some(&[255, 255, 255])), // the LAN
      msg(2, 0, [10, 0, 5, 0], Some(&[255, 255, 255])),   // a VPN's
      msg(2, host, [10, 0, 5, 200], None),                // inside it
      msg(2, scope, [0, 0, 0, 0], Some(&[])),             // its scoped default
      msg(2, 0, [224, 0, 0, 0], Some(&[240])),            // multicast
      msg(2, libc::RTF_WASCLONED | host, [10, 0, 9, 9], None),
      msg(3, 0, [172, 16, 0, 0], Some(&[255, 240])), // a corporate /12, on ipsec0
      msg(4, 0, [100, 64, 0, 0], Some(&[255, 192])), // Tailscale's
      msg(6, 0, [127, 0, 0, 0], Some(&[255])),
    ];
    assert_eq!(routes_in(&msgs), ["10.0.5.0/24", "100.64.0.0/10", "172.16.0.0/12"]);
    assert_eq!(routes_in(&msgs[..2]), Vec::<String>::new(), "no VPN");

    // All traffic: OpenVPN's two halves, or a tunnel's scoped default and no route of its own.
    let all = [
      msg(2, 0, [0, 0, 0, 0], Some(&[128])),
      msg(2, 0, [128, 0, 0, 0], Some(&[128])),
      msg(2, 0, [10, 0, 5, 0], Some(&[255, 255, 255])),
    ];
    assert_eq!(routes_in(&all), ["0.0.0.0/1", "128.0.0.0/1"]);
    let policy = [msg(3, scope, [0, 0, 0, 0], Some(&[])), msg(3, host, [10, 9, 0, 1], None)];
    assert_eq!(routes_in(&policy), ["0.0.0.0/0"]);
  }

  #[test]
  fn tunnel_names() {
    for x in ["utun0", "utun12", "ipsec0", "ppp0", "gpd0", "feth3"] {
      assert!(is_tunnel(x), "{x}");
    }

    for x in ["en0", "utun", "bridge100", "utunx", "lo0"] {
      assert!(!is_tunnel(x), "{x}");
    }
  }

  #[test]
  fn reachable() {
    assert!(is_reachable([10, 0, 5, 1].into()) && is_reachable([8, 8, 8, 8].into()));
    for x in [[127, 0, 0, 1], [169, 254, 1, 1], [224, 0, 0, 1], [255, 255, 255, 255], [0, 0, 0, 0]]
    {
      assert!(!is_reachable(x.into()), "{x:?}");
    }
  }

  #[test]
  fn reads_the_macs_table() {
    assert!(!dump().unwrap().is_empty());
    routes().unwrap();
  }
}
