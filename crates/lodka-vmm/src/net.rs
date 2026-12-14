// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! The virtio network card on a vmnet shared network: macOS does the NAT, DHCP and DNS, and the
//! Mac reaches the guest's address directly. Since macOS 26 a process signed with
//! com.apple.security.virtualization may start one without root. Packets move between vmnet
//! and guest memory with no copy in between. The guest's MTU is the Mac's route's: vmnet's NAT
//! sends the guest's packets on as they are, and a bigger one than the route takes is lost.
//! The interface stops with the VM: vmnet keeps the subnet of one whose process ended without
//! stopping it for an hour, and gives a network one of 64, so the 65th start within the hour
//! failed. vmnet takes some 50 ms to start one, which the guest's boot doesn't wait for.

use std::ffi::{c_char, c_void};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use block2::RcBlock;

use crate::machine::{Stop, Stopper};
use crate::mem::Mem;
use crate::virtio::{Chain, Device, Irq, Queue, Wake, worker};

const F_MTU: u64 = 1 << 3;
const F_MAC: u64 = 1 << 5;
const F_STATUS: u64 = 1 << 16;
/// The guest's MTU: IPv6's least, an Ethernet's most.
const MTU: (u16, u16) = (1280, 1500);
/// struct virtio_net_hdr_v1, all zero: no offloads, one buffer per packet.
const HDR: usize = 12;
const BATCH: usize = 32;

// MARK: vmnet

const VMNET_SHARED_MODE: u32 = 1001;
const VMNET_SUCCESS: u32 = 1000;
const PACKETS_AVAILABLE: u32 = 1;

#[repr(C)]
struct PktDesc {
  size: usize,
  iov: *mut libc::iovec,
  iovcnt: u32,
  flags: u32,
}

type Handle = *mut c_void;

#[link(name = "vmnet", kind = "framework")]
unsafe extern "C" {
  fn vmnet_network_configuration_create(mode: u32, status: *mut u32) -> Handle;
  fn vmnet_network_create(config: Handle, status: *mut u32) -> Handle;
  fn vmnet_interface_start_with_network(
    network: Handle,
    desc: Handle,
    queue: Handle,
    handler: &block2::Block<dyn Fn(u32, Handle)>,
  ) -> Handle;
  fn vmnet_interface_set_event_callback(
    iface: Handle,
    mask: u32,
    queue: Handle,
    callback: &block2::Block<dyn Fn(u32, Handle)>,
  ) -> u32;
  fn vmnet_stop_interface(
    iface: Handle,
    queue: Handle,
    handler: &block2::Block<dyn Fn(u32)>,
  ) -> u32;
  fn vmnet_read(iface: Handle, packets: *mut PktDesc, count: *mut i32) -> u32;
  fn vmnet_write(iface: Handle, packets: *mut PktDesc, count: *mut i32) -> u32;
  static vmnet_allocate_mac_address_key: *const c_char;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
  fn CFRelease(x: *const c_void);
}

unsafe extern "C" {
  fn dispatch_queue_create(label: *const c_char, attr: Handle) -> Handle;
  fn xpc_dictionary_create(keys: *const c_void, values: *const c_void, count: usize) -> Handle;
  fn xpc_dictionary_set_bool(dict: Handle, key: *const c_char, value: bool);
  fn xpc_dictionary_get_uint64(dict: Handle, key: *const c_char) -> u64;
}

/// The vmnet interface and its network; used only from the net thread once started. Dropped,
/// the interface stops and the network goes.
struct Iface {
  iface: Handle,
  queue: Handle,
  network: Handle,
}

// SAFETY: vmnet_read, vmnet_write and vmnet_stop_interface may be called from any thread.
unsafe impl Send for Iface {}

impl Drop for Iface {
  fn drop(&mut self) {
    let (tx, rx) = mpsc::channel();
    let done = RcBlock::new(move |_status: u32| {
      let _ = tx.send(());
    });

    // SAFETY: the interface is started and stopped once, here; the handler runs on `queue`.
    // The network is released once, after its interface.
    unsafe {
      if vmnet_stop_interface(self.iface, self.queue, &done) == VMNET_SUCCESS
        && rx.recv_timeout(Duration::from_secs(2)).is_err()
      {
        eprintln!(
          "lodka: vmnet: the interface didn't stop in 2s: its subnet may stay taken an hour"
        );
      }

      CFRelease(self.network.cast_const());
    }
  }
}

pub struct Net {
  /// The interface once vmnet started it, for the net thread; none comes if it failed.
  started: Option<mpsc::Receiver<Iface>>,
  /// The thread that starts the interface.
  starting: Option<JoinHandle<()>>,
  /// The net thread, which holds the interface once started.
  thread: Option<JoinHandle<()>>,
  pub mac: [u8; 6],
  /// The guest's MTU, fixed at its start: Linux takes no change of it from the device.
  pub mtu: u16,
  wake: Arc<Wake>,
}

impl Net {
  /// A card with a new MAC address of its own, on an interface of a new shared network, which
  /// vmnet starts meanwhile: until it does, the guest's packets wait in their queue. Each start
  /// gets a new subnet, so a new address for the guest. If vmnet fails, `stopper` stops the VM.
  pub fn start(stopper: Stopper) -> io::Result<Net> {
    let wake = Arc::new(Wake::new()?);
    let (mac, mtu) = (new_mac(), guest_mtu(route_mtu(), 0));
    let (tx, rx) = mpsc::channel();
    let waker = wake.clone();
    let starting =
      thread::Builder::new().name("vmnet".into()).spawn(move || match iface(waker) {
        Ok((iface, vmnet_mtu)) => {
          if (1..mtu as u64).contains(&vmnet_mtu) {
            eprintln!(
              "lodka: vmnet's MTU is {vmnet_mtu}, the guest's {mtu}: bigger packets are lost"
            );
          }

          let _ = tx.send(iface);
        }
        Err(e) => stopper.stop(Stop::Error(e.to_string())),
      })?;

    Ok(Net { started: Some(rx), starting: Some(starting), thread: None, mac, mtu, wake })
  }
}

/// Starts an interface on a new shared network for a guest that brings its own MAC address: one
/// vmnet allocated would be known only once the interface is up. Returns it and vmnet's MTU.
fn iface(wake: Arc<Wake>) -> io::Result<(Iface, u64)> {
  let (tx, rx) = mpsc::channel();
  // SAFETY: plain vmnet and libdispatch calls; the handler runs once on `queue`, and the
  // objects it gets are valid while it runs.
  unsafe {
    let mut status = 0;
    let config = vmnet_network_configuration_create(VMNET_SHARED_MODE, &mut status);
    if config.is_null() {
      return Err(io::Error::other(format!("vmnet configuration: status {status}")));
    }

    let network = vmnet_network_create(config, &mut status);
    if network.is_null() {
      let msg = format!(
        "vmnet network: status {status} (signed with the virtualization entitlement? macOS 26+?)"
      );
      return Err(io::Error::other(msg));
    }

    let desc = xpc_dictionary_create(std::ptr::null(), std::ptr::null(), 0);
    xpc_dictionary_set_bool(desc, vmnet_allocate_mac_address_key, false);
    let queue = dispatch_queue_create(c"lodka.vmnet".as_ptr(), std::ptr::null_mut());
    let done = RcBlock::new(move |status: u32, params: Handle| {
      let mtu = match params.is_null() {
        true => 0,
        false => xpc_dictionary_get_uint64(params, c"vmnet_mtu".as_ptr()),
      };

      let _ = tx.send((status, mtu));
    });

    // Owned once made, so a start that fails below stops it again.
    let made = vmnet_interface_start_with_network(network, desc, queue, &done);
    let iface = match made.is_null() {
      true => {
        CFRelease(network.cast_const());
        None
      }
      false => Some(Iface { iface: made, queue, network }),
    };

    let (status, mtu) = rx
      .recv_timeout(Duration::from_secs(10))
      .map_err(|_| io::Error::other("vmnet interface did not start"))?;
    let Some(iface) = iface.filter(|_| status == VMNET_SUCCESS) else {
      return Err(io::Error::other(format!("vmnet interface: status {status}")));
    };

    let event = RcBlock::new(move |_event: u32, _info: Handle| wake.wake());
    let status = vmnet_interface_set_event_callback(iface.iface, PACKETS_AVAILABLE, queue, &event);
    if status != VMNET_SUCCESS {
      return Err(io::Error::other(format!("vmnet events: status {status}")));
    }

    std::mem::forget(event);
    Ok((iface, mtu))
  }
}

/// A random MAC address, unicast and locally administered.
fn new_mac() -> [u8; 6] {
  let mut mac = [0u8; 6];
  // SAFETY: fills the 6 bytes it is given.
  unsafe { libc::arc4random_buf(mac.as_mut_ptr().cast(), mac.len()) };
  mac[0] = (mac[0] & !1) | 2;
  mac
}

/// The guest's MTU for the Mac's route now, at most `most`, the one it started with: Linux takes
/// none bigger.
pub fn mtu_now(most: u16) -> u16 {
  guest_mtu(route_mtu(), most as u64)
}

/// Calls `f` after the Mac's routes, addresses or interfaces change, as when a VPN comes up or
/// goes: once for a burst of changes, a second after it ends. The routes TCP clones for each
/// host it reaches don't count. Returns only on the routing socket's error.
pub fn watch_routes(mut f: impl FnMut()) -> io::Result<()> {
  // SAFETY: a routing socket of our own, owned by `fd` from here on; reads fill `buf` alone, and
  // a header is read from it only when as many bytes came.
  unsafe {
    let fd = libc::socket(libc::PF_ROUTE, libc::SOCK_RAW, libc::AF_UNSPEC);
    if fd < 0 {
      return Err(io::Error::last_os_error());
    }

    let fd = OwnedFd::from_raw_fd(fd);
    let mut buf = [0u8; 2048];
    // A second after the last change, once something changed.
    let mut due: Option<Instant> = None;
    loop {
      if due.is_some_and(|x| x <= Instant::now()) {
        due = None;
        f();
      }

      // Until then, or for good: 0 waits for good, so at least a microsecond.
      let left = due.map_or(Duration::ZERO, |x| x.saturating_duration_since(Instant::now()));
      let us = left.as_micros().max(due.is_some() as u128);
      let wait = libc::timeval { tv_sec: (us / 1_000_000) as _, tv_usec: (us % 1_000_000) as _ };
      let (opt, size) = ((&raw const wait).cast(), size_of::<libc::timeval>() as u32);
      libc::setsockopt(fd.as_raw_fd(), libc::SOL_SOCKET, libc::SO_RCVTIMEO, opt, size);

      let got = libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len());
      if got < 0 {
        match io::Error::last_os_error() {
          e if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {}
          e => return Err(e),
        }

        continue;
      }

      // Every message starts with its length, version and type; a route's goes on as rt_msghdr.
      let kind = if got >= 4 { buf[3] as i32 } else { continue };
      let flags = match got >= size_of::<libc::rt_msghdr>() as isize {
        true => std::ptr::read_unaligned(buf.as_ptr().cast::<libc::rt_msghdr>()).rtm_flags,
        false => 0,
      };

      if is_change(kind, flags) {
        due = Some(Instant::now() + Duration::from_secs(1));
      }
    }
  }
}

/// Whether a routing message of this type and flags says routes or interfaces changed; another
/// process's RTM_GET, an ARP entry's or a host route's TCP cloned don't.
fn is_change(kind: i32, flags: i32) -> bool {
  match kind {
    libc::RTM_ADD | libc::RTM_DELETE | libc::RTM_CHANGE => {
      flags & (libc::RTF_WASCLONED | libc::RTF_LLINFO) == 0
    }
    libc::RTM_NEWADDR | libc::RTM_DELADDR | libc::RTM_IFINFO => true,
    _ => false,
  }
}

/// The MTU for the guest: the route's, at most vmnet's own; unknown ones count as an Ethernet's.
fn guest_mtu(route: Option<u32>, vmnet: u64) -> u16 {
  let (least, most) = (MTU.0 as u64, MTU.1 as u64);
  let most = match vmnet {
    0 => most,
    x => x.clamp(least, most),
  };

  let route = route.filter(|x| *x > 0).map_or(most, u64::from);
  route.clamp(least, most) as u16
}

/// The MTU of the Mac's route to the internet, as `route -n get 1.1.1.1` shows it: en0's, or a
/// VPN's when it takes all traffic. None with no route.
fn route_mtu() -> Option<u32> {
  #[repr(C)]
  struct Msg {
    hdr: libc::rt_msghdr,
    dst: libc::sockaddr_in,
  }

  // SAFETY: a routing socket of our own; Msg is plain data, zeroed then filled as the kernel
  // reads an RTM_GET, and a reply is read into a buffer of its size, then checked before use.
  unsafe {
    let fd = libc::socket(libc::PF_ROUTE, libc::SOCK_RAW, libc::AF_INET);
    if fd < 0 {
      return None;
    }

    let fd = OwnedFd::from_raw_fd(fd);
    let wait = libc::timeval { tv_sec: 1, tv_usec: 0 };
    let (opt, size) = ((&raw const wait).cast(), size_of::<libc::timeval>() as u32);
    libc::setsockopt(fd.as_raw_fd(), libc::SOL_SOCKET, libc::SO_RCVTIMEO, opt, size);

    let mut m: Msg = std::mem::zeroed();
    m.hdr.rtm_msglen = size_of::<Msg>() as u16;
    m.hdr.rtm_version = libc::RTM_VERSION as u8;
    m.hdr.rtm_type = libc::RTM_GET as u8;
    m.hdr.rtm_addrs = libc::RTA_DST;
    m.hdr.rtm_seq = 1;
    m.dst.sin_len = size_of::<libc::sockaddr_in>() as u8;
    m.dst.sin_family = libc::AF_INET as u8;
    m.dst.sin_addr.s_addr = u32::from_ne_bytes([1, 1, 1, 1]);

    let n = size_of::<Msg>();
    if libc::write(fd.as_raw_fd(), (&raw const m).cast(), n) != n as isize {
      return None;
    }

    // Other processes' messages come too: ours is the RTM_GET with our pid and seq.
    let pid = libc::getpid();
    let mut buf = [0u8; 512];
    for _ in 0..64 {
      let got = libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len());
      if got < size_of::<libc::rt_msghdr>() as isize {
        return None;
      }

      let hdr: libc::rt_msghdr = std::ptr::read_unaligned(buf.as_ptr().cast());
      if hdr.rtm_pid == pid && hdr.rtm_seq == 1 && hdr.rtm_type == libc::RTM_GET as u8 {
        return (hdr.rtm_errno == 0).then_some(hdr.rtm_rmx.rmx_mtu);
      }
    }

    None
  }
}

/// Ends the net thread, which stops the interface it holds, before the VM goes; and one not
/// taken yet, as its thread ends.
impl Drop for Net {
  fn drop(&mut self) {
    self.wake.stop();
    if let Some(x) = self.thread.take() {
      let _ = x.join();
    }

    self.started = None;
    if let Some(x) = self.starting.take() {
      let _ = x.join();
    }
  }
}

impl Device for Net {
  fn kind(&self) -> u32 {
    1
  }

  fn features(&self) -> u64 {
    F_MTU | F_MAC | F_STATUS
  }

  fn queues(&self) -> Vec<u16> {
    vec![256, 256] // receiveq, transmitq
  }

  /// struct virtio_net_config, up to `mtu`.
  fn config(&self) -> Vec<u8> {
    let mut c = self.mac.to_vec();
    c.extend_from_slice(&1u16.to_le_bytes()); // status: link up
    c.extend_from_slice(&0u16.to_le_bytes()); // max_virtqueue_pairs: no VIRTIO_NET_F_MQ
    c.extend_from_slice(&self.mtu.to_le_bytes());
    c
  }

  fn activate(&mut self, mem: Arc<Mem>, queues: Vec<Queue>, irq: Irq) -> io::Result<()> {
    let started = self.started.take().ok_or_else(|| io::Error::other("net started twice"))?;
    let (mut rxq, mut txq) = (queues[0].clone(), queues[1].clone());
    let mut spare: Vec<Chain> = Vec::new();
    let mut iface = None;
    let thread = worker("net", self.wake.clone(), move || {
      let iface = match &iface {
        Some(x) => x,
        None => {
          // The queues wait for the interface; with none, the VM is stopping.
          let Ok(x) = started.recv() else { return Ok(()) };
          iface.insert(x)
        }
      };

      let sent = transmit(iface, &mem, &mut txq)?;
      let got = receive(iface, &mem, &mut rxq, &mut spare)?;
      if sent && txq.wants_irq(&mem) || got && rxq.wants_irq(&mem) {
        irq.used();
      }

      Ok(())
    })?;
    self.thread = Some(thread);
    Ok(())
  }

  fn notify(&mut self, _queue: u16) {
    self.wake.wake();
  }
}

// MARK: Packets

/// Sends what the guest queued; returns whether it used any buffers.
fn transmit(iface: &Iface, mem: &Mem, txq: &mut Queue) -> io::Result<bool> {
  let mut used = false;
  loop {
    txq.set_notify(mem, false)?;
    while let Some(chain) = txq.pop(mem)? {
      let len = chain.read_len().saturating_sub(HDR);
      let mut iov = chain.iovecs(mem, false, HDR, len)?;
      let mut pkt =
        PktDesc { size: len, iov: iov.as_mut_ptr(), iovcnt: iov.len() as u32, flags: 0 };
      let mut count = 1;
      // SAFETY: one packet whose iovecs point into guest memory checked by `iovecs`.
      let status = unsafe { vmnet_write(iface.iface, &mut pkt, &mut count) };
      if status != VMNET_SUCCESS {
        eprintln!("lodka: net: vmnet_write: status {status}");
      }

      txq.push(mem, chain.head, 0)?;
      used = true;
    }

    txq.set_notify(mem, true)?;
    if !txq.pending(mem)? {
      return Ok(used);
    }
  }
}

/// Reads packets from vmnet straight into the guest's receive buffers; returns whether it
/// filled any. Buffers taken but not filled wait in `spare` for the next packets.
fn receive(iface: &Iface, mem: &Mem, rxq: &mut Queue, spare: &mut Vec<Chain>) -> io::Result<bool> {
  let mut used = false;
  loop {
    while spare.len() < BATCH {
      match rxq.pop(mem)? {
        Some(x) => spare.push(x),
        None => break,
      }
    }

    if spare.is_empty() {
      return Ok(used); // the guest gives more buffers with a notify, which wakes us again
    }

    let mut iovs = spare
      .iter()
      .map(|x| x.iovecs(mem, true, HDR, x.write_len().saturating_sub(HDR)))
      .collect::<io::Result<Vec<_>>>()?;

    let mut pkts: Vec<PktDesc> = iovs
      .iter_mut()
      .map(|iov| {
        let size = iov.iter().map(|x| x.iov_len).sum();
        PktDesc { size, iov: iov.as_mut_ptr(), iovcnt: iov.len() as u32, flags: 0 }
      })
      .collect();

    let mut count = pkts.len() as i32;
    // SAFETY: each packet's iovecs point into guest memory checked by `iovecs`.
    let status = unsafe { vmnet_read(iface.iface, pkts.as_mut_ptr(), &mut count) };
    if status != VMNET_SUCCESS {
      return Err(io::Error::other(format!("vmnet_read: status {status}")));
    }

    if count <= 0 {
      return Ok(used);
    }

    let sizes: Vec<usize> = pkts[..count as usize].iter().map(|x| x.size).collect();
    let mut hdr = [0u8; HDR];
    hdr[10] = 1; // num_buffers
    for (chain, size) in spare.drain(..count as usize).zip(sizes) {
      chain.write_at(mem, 0, &hdr)?;
      rxq.push(mem, chain.head, (HDR + size) as u32)?;
      used = true;
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn macs_are_new_unicast_and_local() {
    let (a, b) = (new_mac(), new_mac());
    assert_ne!(a, b);
    for x in [a, b] {
      assert_eq!(x[0] & 3, 2, "{x:02x?}");
    }
  }

  #[test]
  fn route_changes() {
    let host = libc::RTF_UP | libc::RTF_HOST;
    assert!(is_change(libc::RTM_ADD, libc::RTF_UP | libc::RTF_GATEWAY | libc::RTF_STATIC));
    assert!(is_change(libc::RTM_DELETE, libc::RTF_UP));
    assert!(is_change(libc::RTM_IFINFO, 0));
    assert!(is_change(libc::RTM_NEWADDR, 0));
    assert!(!is_change(libc::RTM_ADD, host | libc::RTF_WASCLONED));
    assert!(!is_change(libc::RTM_DELETE, host | libc::RTF_LLINFO));
    assert!(!is_change(libc::RTM_GET, libc::RTF_UP));
    assert!((MTU.0..=1400).contains(&mtu_now(1400)));
  }

  #[test]
  fn mtus() {
    assert_eq!(guest_mtu(Some(1400), 1500), 1400);
    assert_eq!(guest_mtu(Some(1500), 1500), 1500);
    assert_eq!(guest_mtu(Some(16384), 1500), 1500); // the loopback's, with no network
    assert_eq!(guest_mtu(Some(9000), 0), 1500);
    assert_eq!(guest_mtu(Some(1400), 1300), 1300);
    assert_eq!(guest_mtu(Some(576), 1500), 1280);
    assert_eq!(guest_mtu(Some(0), 1500), 1500);
    assert_eq!(guest_mtu(None, 1500), 1500);
  }

  #[test]
  fn route() {
    let mtu = route_mtu();
    assert!(mtu.is_none_or(|x| x >= 576), "{mtu:?}");
  }

  #[test]
  fn config() {
    let net = Net {
      started: None,
      starting: None,
      thread: None,
      mac: [2, 0, 0, 0, 0, 1],
      mtu: 1400,
      wake: Arc::new(Wake::new().unwrap()),
    };
    assert_ne!(net.features() & F_MTU, 0);
    let c = net.config();
    assert_eq!(c.len(), 12);
    assert_eq!(c[..6], [2, 0, 0, 0, 0, 1]);
    assert_eq!(u16::from_le_bytes([c[6], c[7]]), 1); // link up
    assert_eq!(u16::from_le_bytes([c[10], c[11]]), 1400);
  }
}
