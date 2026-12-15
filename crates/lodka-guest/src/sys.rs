// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! Thin wrappers over the Linux calls PID 1 needs: mounts, vsock sockets and the streams joined
//! over them, the clock, addresses.

use std::collections::HashSet;
use std::ffi::CString;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpStream, UdpSocket};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{fs, thread};

use lodka_proto::{Port, Proto};

fn cstr(s: &str) -> CString {
  CString::new(s).unwrap_or_default()
}

fn check(rc: i32, what: &str) -> io::Result<()> {
  match rc {
    0 => Ok(()),
    _ => {
      let e = io::Error::last_os_error();
      Err(io::Error::new(e.kind(), format!("{what}: {e}")))
    }
  }
}

pub fn mount(src: &str, dst: &str, kind: &str, flags: libc::c_ulong, data: &str) -> io::Result<()> {
  let _ = fs::create_dir_all(dst);
  let (src_c, dst_c, kind_c, data_c) = (cstr(src), cstr(dst), cstr(kind), cstr(data));
  let data_p = if data.is_empty() { std::ptr::null() } else { data_c.as_ptr().cast() };
  // SAFETY: NUL-terminated strings that outlive the call.
  let rc = unsafe { libc::mount(src_c.as_ptr(), dst_c.as_ptr(), kind_c.as_ptr(), flags, data_p) };
  check(rc, &format!("mount {dst}"))
}

pub fn umount(dst: &str) -> io::Result<()> {
  let dst_c = cstr(dst);
  // SAFETY: a NUL-terminated path.
  check(unsafe { libc::umount2(dst_c.as_ptr(), 0) }, &format!("umount {dst}"))
}

/// Unmounts at once, a file system in use too: its pending calls are cut short (`umount_begin`).
pub fn umount_force(dst: &str) -> io::Result<()> {
  let dst_c = cstr(dst);
  let flags = libc::MNT_FORCE | libc::MNT_DETACH;
  // SAFETY: a NUL-terminated path.
  check(unsafe { libc::umount2(dst_c.as_ptr(), flags) }, &format!("umount {dst}"))
}

/// Fails the SMB mount at `dir`'s calls from now on with EIO, without writing out what it holds.
pub fn smb_shutdown(dir: &str) -> io::Result<()> {
  const CIFS_IOC_SHUTDOWN: u32 = 0x8004_587d; // _IOR('X', 125, u32), fs/smb/client/cifs_ioctl.h
  const NOLOGFLUSH: u32 = 2;
  let f = fs::File::open(dir)?;
  // SAFETY: the kernel reads one u32 of flags.
  let rc = unsafe { libc::ioctl(f.as_raw_fd(), CIFS_IOC_SHUTDOWN as libc::Ioctl, &NOLOGFLUSH) };
  check(rc, &format!("shut down {dir}"))
}

/// Makes a mounted file system read-only, all its mounts at once: ext4 then writes out its
/// journal and marks itself clean, as an unmount does.
pub fn remount_ro(dst: &str) -> io::Result<()> {
  let dst_c = cstr(dst);
  let flags = libc::MS_REMOUNT | libc::MS_RDONLY;
  // SAFETY: a NUL-terminated path; a remount takes no source, type or data.
  let rc = unsafe {
    libc::mount(std::ptr::null(), dst_c.as_ptr(), std::ptr::null(), flags, std::ptr::null())
  };
  check(rc, &format!("remount {dst} read-only"))
}

/// What to unmount before `dir`, a mount of the device `dev` (`major:minor`), children first:
/// the device's other mounts and whatever is mounted below one of them or below `dir`. Taken
/// from `/proc/self/mountinfo`, whose order is the mounts' ids, not their tree.
pub fn mounts_of(mountinfo: &str, dev: &str, dir: &str) -> Vec<String> {
  let mut all = Vec::new();
  for line in mountinfo.lines() {
    // id, parent's id, major:minor, root in the file system, mount point, ...
    let mut f = line.split(' ').skip(2);
    if let (Some(maj_min), Some(_), Some(path)) = (f.next(), f.next(), f.next()) {
      all.push((maj_min == dev, unescape(path)));
    }
  }

  let dir = dir.trim_end_matches('/');
  let tops: Vec<String> = all.iter().filter(|x| x.0).map(|x| format!("{}/", x.1)).collect();
  let below =
    |path: &str| path.starts_with(&format!("{dir}/")) || tops.iter().any(|x| path.starts_with(x));
  let mut out: Vec<String> =
    all.into_iter().filter(|x| x.1 != dir && (x.0 || below(&x.1))).map(|x| x.1).collect();
  // Deepest first; a path mounted twice is unmounted twice, the top one first.
  out.sort_by_key(|x| std::cmp::Reverse(x.matches('/').count()));
  out
}

/// The mount points of NFS and SMB file systems in `/proc/self/mountinfo`, with their type.
pub fn network_mounts(mountinfo: &str) -> Vec<(String, String)> {
  let mut out = Vec::new();
  for line in mountinfo.lines() {
    // id, parent's id, major:minor, root, mount point, options, optional fields - type, ...
    let Some((head, tail)) = line.split_once(" - ") else { continue };
    let path = head.split(' ').nth(4);
    let kind = tail.split(' ').next().unwrap_or_default();
    if let Some(path) = path
      && matches!(kind, "nfs" | "nfs4" | "cifs" | "smb3")
    {
      out.push((unescape(path), kind.to_string()));
    }
  }

  out
}

/// A path as mountinfo writes it: space, tab, newline and backslash as octal escapes.
fn unescape(s: &str) -> String {
  let mut out = Vec::with_capacity(s.len());
  let b = s.as_bytes();
  let mut i = 0;
  while i < b.len() {
    let oct =
      b.get(i + 1..i + 4).and_then(|x| u8::from_str_radix(std::str::from_utf8(x).ok()?, 8).ok());
    match (b[i], oct) {
      (b'\\', Some(x)) => {
        out.push(x);
        i += 4;
      }
      (x, _) => {
        out.push(x);
        i += 1;
      }
    }
  }

  String::from_utf8_lossy(&out).into_owned()
}

pub fn sethostname(name: &str) -> io::Result<()> {
  // SAFETY: the name's bytes and length.
  check(unsafe { libc::sethostname(name.as_ptr().cast(), name.len()) }, "sethostname")
}

/// Sets the clock to the Mac's: the first time whatever the gap, as the guest's starts from the
/// RTC's whole seconds, up to one off, and a file the Mac just wrote looks made in the future
/// (make's clock skew); then when it is off by more than half a second, as after the Mac slept.
/// A smaller gap after, as the Mac's NTP makes, is slewed away, not stepped. Whether it was set.
pub fn set_time(secs: u64, nanos: u32) -> io::Result<bool> {
  static SET: AtomicBool = AtomicBool::new(false);
  let mut now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
  // SAFETY: fills one timespec.
  unsafe { libc::clock_gettime(libc::CLOCK_REALTIME, &mut now) };
  let off = (now.tv_sec - secs as i64) as f64 + (now.tv_nsec - nanos as i64) as f64 / 1e9;
  if off.abs() < 0.5 && SET.load(Ordering::Relaxed) {
    let delta = libc::timeval { tv_sec: 0, tv_usec: (-off * 1e6) as _ };
    // SAFETY: one valid timeval; the adjustment left from before isn't asked for.
    check(unsafe { libc::adjtime(&delta, std::ptr::null_mut()) }, "adjtime")?;
    return Ok(false);
  }

  let ts = libc::timespec { tv_sec: secs as i64, tv_nsec: nanos as i64 };
  // SAFETY: one valid timespec.
  check(unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &ts) }, "clock_settime")?;
  SET.store(true, Ordering::Relaxed);
  Ok(true)
}

/// Whether the file system at `path` is the Mac's, a shared folder (virtio-fs, FUSE's magic),
/// and whether it is read-only.
pub fn mac_or_ro(path: &str) -> io::Result<(bool, bool)> {
  const FUSE_SUPER_MAGIC: u64 = 0x6573_5546;
  let path_c = cstr(path);
  // SAFETY: a plain C struct, valid zeroed; statfs fills it.
  let mut st: libc::statfs = unsafe { std::mem::zeroed() };
  // SAFETY: a NUL-terminated path and the struct to fill.
  check(unsafe { libc::statfs(path_c.as_ptr(), &mut st) }, &format!("statfs {path}"))?;
  Ok((st.f_type as u64 == FUSE_SUPER_MAGIC, st.f_flags as u64 & libc::ST_RDONLY != 0))
}

/// Sets this process's limit of open files, soft and hard; returns the one it had.
pub fn set_files(n: u64) -> io::Result<libc::rlimit> {
  // SAFETY: a plain C struct, valid zeroed; getrlimit fills it.
  let mut old: libc::rlimit = unsafe { std::mem::zeroed() };
  // SAFETY: as above.
  check(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut old) }, "getrlimit")?;
  let new = libc::rlimit { rlim_cur: n, rlim_max: n };
  // SAFETY: one valid rlimit.
  check(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &new) }, "setrlimit")?;
  Ok(old)
}

/// Powers the VM off, or restarts it: PSCI SYSTEM_OFF or SYSTEM_RESET.
pub fn poweroff(restart: bool) -> ! {
  let how = if restart { libc::RB_AUTOBOOT } else { libc::RB_POWER_OFF };
  // SAFETY: flushes the file systems, then ends the VM.
  unsafe {
    libc::sync();
    libc::reboot(how);
  }

  std::process::exit(1)
}

/// A process, by its `/proc/<pid>/stat`.
#[derive(Debug, Clone, PartialEq)]
pub struct Proc {
  pub pid: u32,
  pub ppid: u32,
  pub name: String,
}

/// The processes other than PID 1 that haven't ended: not yet zombies, so they may still hold
/// files open. Kernel threads aren't among them.
pub fn procs() -> Vec<Proc> {
  let Ok(dir) = fs::read_dir("/proc") else { return Vec::new() };
  let mut out = Vec::new();
  for x in dir.flatten() {
    let pid = x.file_name().to_str().and_then(|x| x.parse::<u32>().ok());
    if pid.is_none_or(|x| x == 1) {
      continue;
    }

    // A process names itself: its name may be any bytes.
    if let Some(p) = fs::read(x.path().join("stat")).ok().and_then(|x| proc_of(&x)) {
      out.push(p);
    }
  }

  out
}

/// The names of the processes `procs` finds.
pub fn others() -> Vec<String> {
  procs().into_iter().map(|x| x.name).collect()
}

/// A process from its `/proc/<pid>/stat` if it runs or is still ending: not a zombie or dead,
/// and not a kernel thread (PF_KTHREAD in its flags).
fn proc_of(stat: &[u8]) -> Option<Proc> {
  const PF_KTHREAD: u64 = 0x0020_0000;
  let stat = String::from_utf8_lossy(stat);
  // The name in parentheses may hold spaces and parentheses: up to the last one. After it:
  // state, ppid, pgrp, session, tty, tpgid, flags.
  let (head, rest) = stat.rsplit_once(')')?;
  let (pid, name) = head.split_once(" (")?;
  let f: Vec<&str> = rest.split_whitespace().collect();
  let flags: u64 = f.get(6)?.parse().ok()?;
  if matches!(f.first(), Some(&("Z" | "X" | "x"))) || flags & PF_KTHREAD != 0 {
    return None;
  }

  Some(Proc { pid: pid.parse().ok()?, ppid: f.get(1)?.parse().ok()?, name: name.into() })
}

pub fn is_ext4(dev: &str) -> io::Result<bool> {
  let mut buf = [0u8; 1082];
  fs::File::open(dev)?.read_exact(&mut buf)?;
  Ok(buf[1080..1082] == [0x53, 0xef])
}

/// The UUID of the ext4 file system on `dev`, in hex: the superblock's `s_uuid`.
pub fn ext4_uuid(dev: &str) -> io::Result<String> {
  let mut buf = [0u8; 1144];
  fs::File::open(dev)?.read_exact(&mut buf)?;
  Ok(buf[1128..].iter().map(|x| format!("{x:02x}")).collect())
}

/// Grows the ext4 file system mounted at `dir` to fill its device `dev`, online, as resize2fs
/// does: a no-op when it already fills it.
pub fn grow_ext4(dir: &str, dev: &str) -> io::Result<()> {
  const BLKGETSIZE64: u32 = 0x8008_1272; // _IOR(0x12, 114, u64)
  const EXT4_IOC_RESIZE_FS: u32 = 0x4008_6610; // _IOW('f', 16, u64)
  let disk = fs::File::open(dev)?;
  let mut size = 0u64;
  // SAFETY: writes the device's size in bytes to one u64.
  let rc = unsafe { libc::ioctl(disk.as_raw_fd(), BLKGETSIZE64 as libc::Ioctl, &mut size) };
  check(rc, "BLKGETSIZE64")?;

  let dir_c = cstr(dir);
  // SAFETY: an all-zero statvfs is valid; statvfs fills it.
  let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
  // SAFETY: a NUL-terminated path and one statvfs.
  check(unsafe { libc::statvfs(dir_c.as_ptr(), &mut st) }, "statvfs")?;

  let blocks = size / st.f_bsize;
  let root = fs::File::open(dir)?;
  // SAFETY: reads the new block count from one u64.
  let rc = unsafe { libc::ioctl(root.as_raw_fd(), EXT4_IOC_RESIZE_FS as libc::Ioctl, &blocks) };
  check(rc, &format!("grow {dir}"))
}

/// Discards the free space of the ext4 at `dir` (FITRIM, as fstrim does), with what its running
/// transaction frees, a piece at a time until `wait` is spent. ext4 skips groups trimmed since the
/// mount with nothing freed in since, so the first trim takes all the free space.
pub fn trim(dir: &str, wait: Duration) -> io::Result<()> {
  const FITRIM: u32 = 0xc018_5879; // _IOWR('X', 121, struct fstrim_range)
  #[repr(C)]
  struct Range {
    start: u64,
    len: u64,
    minlen: u64,
  }

  let t0 = Instant::now();
  let root = fs::File::open(dir)?;
  // A folder's fsync commits ext4's running transaction; on a read-only one it does nothing.
  root.sync_all()?;
  // SAFETY: an all-zero statvfs is valid; fstatvfs fills it.
  let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
  // SAFETY: an open file and one statvfs.
  check(unsafe { libc::fstatvfs(root.as_raw_fd(), &mut st) }, "statvfs")?;
  // The clock picks the first piece, so trims cut short reach all of a disk over the stops.
  let first = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |x| x.subsec_nanos());
  for start in pieces(st.f_blocks * st.f_frsize, first as u64) {
    if t0.elapsed() >= wait {
      return Err(io::Error::other(format!("trim {dir}: stopped after {wait:?}")));
    }

    let mut range = Range { start, len: TRIM_PIECE, minlen: 0 };
    // SAFETY: FITRIM reads and writes one fstrim_range.
    let rc = unsafe { libc::ioctl(root.as_raw_fd(), FITRIM as libc::Ioctl, &mut range) };
    check(rc, &format!("trim {dir}"))?;
  }

  Ok(())
}

/// What one FITRIM takes: whole block groups, 128 MiB each with 4 KiB blocks.
const TRIM_PIECE: u64 = 4 << 30;

/// Where each piece of a file system of `size` bytes starts, all of them once, from the one `n`
/// picks on.
fn pieces(size: u64, n: u64) -> impl Iterator<Item = u64> {
  let count = size.div_ceil(TRIM_PIECE).max(1);
  (0..count).map(move |i| (n % count + i) % count * TRIM_PIECE)
}

// MARK: vsock

/// The connections a vsock listener holds until `accept` takes them: lodka opens one for each
/// connection to a forwarded port, hundreds at once under load, and the kernel refuses those past
/// this. net.core.somaxconn (main.rs) caps it.
const BACKLOG: i32 = 4096;

fn vsock_addr(cid: u32, port: u32) -> libc::sockaddr_vm {
  libc::sockaddr_vm {
    svm_family: libc::AF_VSOCK as libc::sa_family_t,
    svm_reserved1: 0,
    svm_port: port,
    svm_cid: cid,
    svm_zero: [0; 4],
  }
}

fn vsock_socket() -> io::Result<OwnedFd> {
  // SAFETY: a new socket; owned below.
  let fd = unsafe { libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
  if fd < 0 {
    return Err(io::Error::last_os_error());
  }

  // SAFETY: a fresh descriptor nothing else owns.
  Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Dials lodka on the Mac. The stream is a vsock socket in a `UnixStream`, which only reads,
/// writes and shuts down its descriptor.
pub fn vsock_connect(port: u32) -> io::Result<UnixStream> {
  let fd = vsock_socket()?;
  let addr = vsock_addr(libc::VMADDR_CID_HOST, port);
  let len = size_of::<libc::sockaddr_vm>() as libc::socklen_t;
  // SAFETY: a valid sockaddr_vm of `len` bytes.
  let rc = unsafe { libc::connect(fd.as_raw_fd(), (&raw const addr).cast(), len) };
  check(rc, &format!("vsock connect {port}"))?;
  Ok(UnixStream::from(fd))
}

/// Copies between two streams both ways until both are done.
pub fn splice(a: UnixStream, b: UnixStream) -> io::Result<()> {
  let (a2, b2) = (a.try_clone()?, b.try_clone()?);
  let one = thread::Builder::new().spawn(move || {
    let _ = copy(&mut &a, &mut &b2);
    let _ = b2.shutdown(Shutdown::Write);
  })?;

  let _ = copy(&mut &b, &mut &a2);
  let _ = a2.shutdown(Shutdown::Write);
  let _ = one.join();
  Ok(())
}

/// io::copy with a buffer of 256 KiB, not 8: a fast stream moves in fewer calls.
fn copy(from: &mut impl Read, to: &mut impl Write) -> io::Result<()> {
  let mut buf = vec![0u8; 256 * 1024];
  loop {
    match from.read(&mut buf) {
      Ok(0) => return Ok(()),
      Ok(n) => to.write_all(&buf[..n])?,
      Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
      Err(e) => return Err(e),
    }
  }
}

pub struct VsockListener(OwnedFd);

impl VsockListener {
  pub fn bind(port: u32) -> io::Result<VsockListener> {
    let fd = vsock_socket()?;
    let addr = vsock_addr(libc::VMADDR_CID_ANY, port);
    let len = size_of::<libc::sockaddr_vm>() as libc::socklen_t;
    // SAFETY: a valid sockaddr_vm of `len` bytes.
    check(unsafe { libc::bind(fd.as_raw_fd(), (&raw const addr).cast(), len) }, "vsock bind")?;
    // SAFETY: listen on a bound socket.
    check(unsafe { libc::listen(fd.as_raw_fd(), BACKLOG) }, "vsock listen")?;
    Ok(VsockListener(fd))
  }

  pub fn accept(&self) -> io::Result<UnixStream> {
    // SAFETY: accept on a listening socket; the peer address isn't wanted.
    let fd = unsafe {
      libc::accept4(
        self.0.as_raw_fd(),
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        libc::SOCK_CLOEXEC,
      )
    };
    if fd < 0 {
      return Err(io::Error::last_os_error());
    }

    // SAFETY: a fresh descriptor nothing else owns.
    Ok(UnixStream::from(unsafe { OwnedFd::from_raw_fd(fd) }))
  }
}

// MARK: Network

/// A UDP socket, non-blocking, connected to `to` and never bound before: one bound alone is
/// listed among the ports listened on (`listening`).
pub fn udp_connect(to: SocketAddr) -> io::Result<UdpSocket> {
  let family = if to.is_ipv4() { libc::AF_INET } else { libc::AF_INET6 };
  let kind = libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
  // SAFETY: a new socket; owned at once below.
  let fd = unsafe { libc::socket(family, kind, 0) };
  if fd < 0 {
    return Err(io::Error::last_os_error());
  }

  // SAFETY: a fresh descriptor nothing else owns.
  let fd = unsafe { OwnedFd::from_raw_fd(fd) };
  let rc = match to {
    SocketAddr::V4(x) => {
      let addr = libc::sockaddr_in {
        sin_family: libc::AF_INET as libc::sa_family_t,
        sin_port: x.port().to_be(),
        sin_addr: libc::in_addr { s_addr: u32::from(*x.ip()).to_be() },
        sin_zero: [0; 8],
      };
      let len = size_of_val(&addr) as libc::socklen_t;
      // SAFETY: a valid sockaddr_in of `len` bytes.
      unsafe { libc::connect(fd.as_raw_fd(), (&raw const addr).cast(), len) }
    }
    SocketAddr::V6(x) => {
      let addr = libc::sockaddr_in6 {
        sin6_family: libc::AF_INET6 as libc::sa_family_t,
        sin6_port: x.port().to_be(),
        sin6_flowinfo: 0,
        sin6_addr: libc::in6_addr { s6_addr: x.ip().octets() },
        sin6_scope_id: 0,
      };
      let len = size_of_val(&addr) as libc::socklen_t;
      // SAFETY: a valid sockaddr_in6 of `len` bytes.
      unsafe { libc::connect(fd.as_raw_fd(), (&raw const addr).cast(), len) }
    }
  };

  check(rc, &format!("udp connect {to}"))?;
  Ok(UdpSocket::from(fd))
}

/// An epoll instance: waits for any of many descriptors to be readable.
pub struct Epoll(OwnedFd);

impl Epoll {
  pub fn new() -> io::Result<Epoll> {
    // SAFETY: a new epoll instance; owned at once below.
    let fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
    if fd < 0 {
      return Err(io::Error::last_os_error());
    }

    // SAFETY: a fresh descriptor nothing else owns.
    Ok(Epoll(unsafe { OwnedFd::from_raw_fd(fd) }))
  }

  /// Watches `fd` until it closes: `wait` gives `id` while it has something to read.
  pub fn add(&self, fd: &impl AsRawFd, id: u64) -> io::Result<()> {
    let mut ev = libc::epoll_event { events: libc::EPOLLIN as u32, u64: id };
    // SAFETY: epoll_ctl reads one epoll_event.
    let rc =
      unsafe { libc::epoll_ctl(self.0.as_raw_fd(), libc::EPOLL_CTL_ADD, fd.as_raw_fd(), &mut ev) };
    check(rc, "epoll_ctl")
  }

  /// The ids of the descriptors readable now, waiting up to `wait` for one; none on a signal.
  pub fn wait(&self, ids: &mut Vec<u64>, wait: Duration) -> io::Result<()> {
    let mut evs = [libc::epoll_event { events: 0, u64: 0 }; 64];
    // SAFETY: epoll_wait writes at most `evs.len()` events into `evs`.
    let n = unsafe {
      libc::epoll_wait(
        self.0.as_raw_fd(),
        evs.as_mut_ptr(),
        evs.len() as i32,
        wait.as_millis() as i32,
      )
    };
    ids.clear();
    match n {
      n if n >= 0 => ids.extend(evs[..n as usize].iter().map(|x| x.u64)),
      _ if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => {}
      _ => return Err(io::Error::last_os_error()),
    }

    Ok(())
  }
}

/// The IPv4 address of interface `name`, once it has one.
pub fn ipv4(name: &str) -> Option<Ipv4Addr> {
  addresses().into_iter().find_map(|x| match x {
    (n, IpAddr::V4(ip)) if n == name.as_bytes() => Some(ip),
    _ => None,
  })
}

/// Whether one of the guest's interfaces has this address.
pub fn has_address(ip: IpAddr) -> bool {
  addresses().iter().any(|x| x.1 == ip)
}

/// The interfaces' addresses, by their names.
fn addresses() -> Vec<(Vec<u8>, IpAddr)> {
  let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
  let mut found = Vec::new();
  // SAFETY: getifaddrs fills a list freed below; each entry is read while it lives, its address
  // as the struct its family names.
  unsafe {
    if libc::getifaddrs(&mut list) != 0 {
      return found;
    }

    let mut cur = list;
    while !cur.is_null() {
      let x = &*cur;
      let (name, addr) = (std::ffi::CStr::from_ptr(x.ifa_name).to_bytes(), x.ifa_addr);
      let ip = match addr.as_ref().map(|x| x.sa_family as i32) {
        Some(libc::AF_INET) => {
          let sin = &*(addr as *const libc::sockaddr_in);
          Some(IpAddr::from(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr))))
        }
        Some(libc::AF_INET6) => {
          let sin6 = &*(addr as *const libc::sockaddr_in6);
          Some(IpAddr::from(Ipv6Addr::from(sin6.sin6_addr.s6_addr)))
        }
        _ => None,
      };

      if let Some(ip) = ip {
        found.push((name.to_vec(), ip));
      }

      cur = x.ifa_next;
    }

    libc::freeifaddrs(list);
  }

  found
}

/// The default route's gateway, once DHCP set it.
pub fn gateway() -> Option<Ipv4Addr> {
  gateway_of(&fs::read_to_string("/proc/net/route").ok()?)
}

/// The gateway of the first default route in /proc/net/route: Iface, Destination, Gateway, Flags,
/// and more, addresses in hex as the kernel holds them, in network order.
fn gateway_of(table: &str) -> Option<Ipv4Addr> {
  const RTF_GATEWAY: u32 = 2;
  table.lines().skip(1).find_map(|x| {
    let f: Vec<&str> = x.split_whitespace().collect();
    let hex = |i: usize| u32::from_str_radix(f.get(i)?, 16).ok();
    let (dest, gw, flags) = (hex(1)?, hex(2)?, hex(3)?);
    (dest == 0 && flags & RTF_GATEWAY != 0).then(|| Ipv4Addr::from(gw.to_ne_bytes()))
  })
}

/// Where a connection iptables redirected was going, from conntrack; for one not redirected, its
/// own address.
pub fn original_dst(s: &TcpStream) -> io::Result<SocketAddr> {
  // SAFETY: a plain C struct, valid zeroed; getsockopt fills it.
  let mut sin: libc::sockaddr_in = unsafe { std::mem::zeroed() };
  let mut len = size_of::<libc::sockaddr_in>() as libc::socklen_t;
  // SAFETY: one sockaddr_in of `len` bytes.
  let rc = unsafe {
    libc::getsockopt(
      s.as_raw_fd(),
      libc::SOL_IP,
      libc::SO_ORIGINAL_DST,
      (&raw mut sin).cast(),
      &mut len,
    )
  };
  check(rc, "SO_ORIGINAL_DST")?;
  let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
  Ok(SocketAddr::from((ip, u16::from_be(sin.sin_port))))
}

/// Marks what a socket sends, for iptables to tell it from others'.
pub fn mark(s: &impl AsRawFd, mark: u32) -> io::Result<()> {
  let len = size_of::<u32>() as libc::socklen_t;
  // SAFETY: setsockopt reads one u32.
  let rc = unsafe {
    libc::setsockopt(s.as_raw_fd(), libc::SOL_SOCKET, libc::SO_MARK, (&raw const mark).cast(), len)
  };
  check(rc, "SO_MARK")
}

/// Closes a TCP connection with a reset rather than an end, as a refused one ends for its client.
pub fn reset(s: TcpStream) {
  let now = libc::linger { l_onoff: 1, l_linger: 0 };
  let len = size_of::<libc::linger>() as libc::socklen_t;
  // SAFETY: setsockopt reads one linger.
  unsafe {
    libc::setsockopt(s.as_raw_fd(), libc::SOL_SOCKET, libc::SO_LINGER, (&raw const now).cast(), len)
  };
}

/// The ports of a protocol listened on, but for this process's own sockets, sorted: those on
/// every address or the loopback, which `agent::forward` reaches there, by their number alone;
/// the others by their address too.
pub fn listening_ports(proto: Proto) -> io::Result<Vec<Port>> {
  let own = own_sockets();
  let at = |x: SocketAddr| Port { ip: (!forwarded(x.ip())).then_some(x.ip()), num: x.port() };
  let all = sockets(proto)?;
  let mut ports: Vec<Port> =
    all.into_iter().filter(|x| !own.contains(&x.1)).map(|x| at(x.0)).collect();
  ports.sort_unstable();
  ports.dedup();
  Ok(ports)
}

/// Where sockets of a protocol listen on every address or the loopback: TCP's listeners, UDP's
/// unconnected sockets. From sock_diag(7), those alone: /proc/net/tcp's 11 000 TIME_WAIT lines
/// after 20 000 requests, read every second, kept 3% of a CPU busy for a minute.
pub fn listening(proto: Proto) -> Vec<SocketAddr> {
  let all = sockets(proto).unwrap_or_default();
  all.into_iter().map(|x| x.0).filter(|x| forwarded(x.ip())).collect()
}

/// The addresses and inodes of the sockets of a protocol that listen, at any address.
fn sockets(proto: Proto) -> io::Result<Vec<(SocketAddr, u32)>> {
  let mut all = listeners(libc::AF_INET, proto)?;
  all.extend(listeners(libc::AF_INET6, proto)?);
  Ok(all)
}

/// The inodes of this process's sockets: /proc/self/fd links each to `socket:[inode]`.
fn own_sockets() -> HashSet<u32> {
  let Ok(dir) = fs::read_dir("/proc/self/fd") else { return HashSet::new() };
  dir
    .flatten()
    .filter_map(|x| fs::read_link(x.path()).ok())
    .filter_map(|x| x.to_str()?.strip_prefix("socket:[")?.strip_suffix(']')?.parse().ok())
    .collect()
}

/// Whether a port listened on at this address is the Mac's localhost's: every address or the
/// loopback, those `agent::forward` dials.
pub fn forwarded(ip: IpAddr) -> bool {
  ip.is_unspecified() || ip == Ipv4Addr::LOCALHOST || ip == Ipv6Addr::LOCALHOST
}

/// linux/sock_diag.h's request type; TCP_LISTEN, from linux/tcp.h, as a bit of `idiag_states`,
/// and TCP_CLOSE, a UDP socket's state until it connects.
const SOCK_DIAG_BY_FAMILY: u16 = 20;
const LISTEN_STATE: u32 = 1 << 10;
const CLOSE_STATE: u32 = 1 << 7;
const NLMSG_HDRLEN: usize = 16;
/// A dump's batches are 32 KiB at most: the kernel sizes them by the reader's buffer, up to that.
const DIAG_BATCH: usize = 32 << 10;

/// The addresses and inodes of the sockets of a family (`AF_INET` or `AF_INET6`) and protocol
/// that listen, from a sock_diag dump asked for the LISTEN state, the CLOSE one for UDP: the
/// kernel then doesn't walk TCP's connections at all.
fn listeners(family: i32, proto: Proto) -> io::Result<Vec<(SocketAddr, u32)>> {
  // SAFETY: socket(2) with constant arguments; the descriptor is owned at once below.
  let fd = unsafe {
    libc::socket(libc::AF_NETLINK, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, libc::NETLINK_SOCK_DIAG)
  };
  if fd < 0 {
    return Err(io::Error::last_os_error());
  }

  // SAFETY: a fresh descriptor nothing else owns. A netlink socket that isn't connected sends
  // to the kernel, and each read takes one batch of the answer.
  let mut sock = fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
  sock.write_all(&diag_request(family, proto))?;

  let mut found = Vec::new();
  let mut buf = vec![0; DIAG_BATCH];
  loop {
    let n = match sock.read(&mut buf) {
      Ok(n) => n,
      Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
      Err(e) => return Err(e),
    };

    if parse_diag(&buf[..n], &mut found)? {
      return Ok(found);
    }
  }
}

/// A dump request for a family's listening sockets of a protocol: a netlink header, then
/// `inet_diag_req_v2` (linux/inet_diag.h) with the socket id left zero.
fn diag_request(family: i32, proto: Proto) -> Vec<u8> {
  let (proto, state) = match proto {
    Proto::Tcp => (libc::IPPROTO_TCP, LISTEN_STATE),
    Proto::Udp => (libc::IPPROTO_UDP, CLOSE_STATE),
  };

  let flags = (libc::NLM_F_REQUEST | libc::NLM_F_DUMP) as u16;
  let mut req = Vec::new();
  req.extend(72u32.to_ne_bytes()); // the whole message's length
  req.extend(SOCK_DIAG_BY_FAMILY.to_ne_bytes());
  req.extend(flags.to_ne_bytes());
  req.extend([0; 8]); // sequence number and port id
  req.extend([family as u8, proto as u8, 0, 0]);
  req.extend(state.to_ne_bytes());
  req.extend([0; 48]); // inet_diag_sockid
  req
}

/// Adds a batch of a sock_diag dump's sockets to `found`: whether it was the dump's last.
fn parse_diag(mut batch: &[u8], found: &mut Vec<(SocketAddr, u32)>) -> io::Result<bool> {
  let bad = || io::Error::new(io::ErrorKind::InvalidData, "sock_diag: a message cut short");
  while !batch.is_empty() {
    let head = batch.get(..NLMSG_HDRLEN).ok_or_else(bad)?;
    let len = u32::from_ne_bytes([head[0], head[1], head[2], head[3]]) as usize;
    let kind = u16::from_ne_bytes([head[4], head[5]]);
    let body = batch.get(NLMSG_HDRLEN..len).ok_or_else(bad)?;
    match i32::from(kind) {
      libc::NLMSG_DONE => return Ok(true),
      libc::NLMSG_ERROR => {
        let errno = body.get(..4).ok_or_else(bad)?;
        let errno = i32::from_ne_bytes([errno[0], errno[1], errno[2], errno[3]]);
        return Err(io::Error::from_raw_os_error(-errno));
      }
      _ if kind == SOCK_DIAG_BY_FAMILY => found.extend(diag_addr(body)),
      _ => {}
    }

    batch = batch.get(len.next_multiple_of(4)..).unwrap_or_default();
  }

  Ok(false)
}

/// The local address and inode of an `inet_diag_msg`: its family, then the port and address in
/// network order (`inet_diag_sockid`); the inode after the 48 bytes of that and 16 more.
fn diag_addr(msg: &[u8]) -> Option<(SocketAddr, u32)> {
  let port = u16::from_be_bytes(msg.get(4..6)?.try_into().ok()?);
  let ip = match i32::from(*msg.first()?) {
    libc::AF_INET => IpAddr::from(<[u8; 4]>::try_from(msg.get(8..12)?).ok()?),
    _ => IpAddr::from(<[u8; 16]>::try_from(msg.get(8..24)?).ok()?),
  };

  let inode = u32::from_ne_bytes(msg.get(68..72)?.try_into().ok()?);
  Some((SocketAddr::new(ip, port), inode))
}

#[cfg(test)]
mod tests {
  use std::net::{TcpListener, TcpStream};

  use super::*;

  #[test]
  fn a_trim_takes_each_piece_once() {
    let gib = 1u64 << 30;
    let starts: Vec<u64> = pieces(10 * gib, 7).collect();
    assert_eq!(starts, [4, 8, 0].map(|x| x * gib));
    assert_eq!(pieces(64 * gib, 0).count(), 16);
    assert_eq!(pieces(9 * gib, u64::MAX).collect::<Vec<_>>(), [0, 4, 8].map(|x| x * gib));
    assert_eq!(pieces(0, 3).collect::<Vec<_>>(), [0]);
  }

  #[test]
  fn listeners_alone() {
    // Closed from the client first: each client socket then waits in TIME_WAIT.
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let mut gone = Vec::new();
    for _ in 0..100 {
      let c = TcpStream::connect(("127.0.0.1", port)).unwrap();
      let (s, _) = l.accept().unwrap();
      gone.push(c.local_addr().unwrap());
      drop(c);
      drop(s);
    }

    let other = TcpListener::bind("127.0.0.2:0").unwrap();
    let six = TcpListener::bind("[::1]:0").unwrap();
    let addrs = |family| -> Vec<SocketAddr> {
      listeners(family, Proto::Tcp).unwrap().into_iter().map(|x| x.0).collect()
    };
    let found = addrs(libc::AF_INET);
    assert!(found.contains(&l.local_addr().unwrap()), "{found:?}");
    assert!(found.contains(&other.local_addr().unwrap()), "{found:?}");
    assert!(!found.iter().any(|x| gone.contains(x)), "TIME_WAIT in {found:?}");
    assert!(addrs(libc::AF_INET6).contains(&six.local_addr().unwrap()));

    let found = listening(Proto::Tcp);
    assert!(found.contains(&l.local_addr().unwrap()) && found.contains(&six.local_addr().unwrap()));
    assert!(!found.contains(&other.local_addr().unwrap()), "127.0.0.2 isn't forwarded");
    assert!(!listening_ports(Proto::Tcp).unwrap().contains(&port.into()), "this process's own");
  }

  #[test]
  fn udp_sockets_unconnected_alone() {
    let any = UdpSocket::bind("0.0.0.0:0").unwrap();
    let six = UdpSocket::bind("[::1]:0").unwrap();
    let other = UdpSocket::bind("127.0.0.2:0").unwrap();
    let port = any.local_addr().unwrap().port();
    let flow = udp_connect(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).unwrap();
    let found = listening(Proto::Udp);
    for x in [&any, &six] {
      assert!(found.contains(&x.local_addr().unwrap()), "{found:?}");
    }

    assert!(!found.contains(&other.local_addr().unwrap()), "127.0.0.2 isn't forwarded");
    assert!(!found.iter().any(|x| x.port() == flow.local_addr().unwrap().port()), "connected");
    assert!(!listening_ports(Proto::Udp).unwrap().contains(&port.into()), "this process's own");
    assert!(!listening_ports(Proto::Tcp).unwrap().contains(&port.into()));

    // A flow's socket: readable once the port answers.
    let ep = Epoll::new().unwrap();
    ep.add(&flow, 7).unwrap();
    let mut ids = Vec::new();
    ep.wait(&mut ids, Duration::ZERO).unwrap();
    assert!(ids.is_empty());
    flow.send(b"x").unwrap();
    let (_, from) = any.recv_from(&mut [0; 4]).unwrap();
    assert_eq!(from, flow.local_addr().unwrap());
    any.send_to(b"y", from).unwrap();
    ep.wait(&mut ids, Duration::from_secs(5)).unwrap();
    assert_eq!(ids, [7]);
  }

  fn message(kind: u16, body: &[u8]) -> Vec<u8> {
    let mut x = ((NLMSG_HDRLEN + body.len()) as u32).to_ne_bytes().to_vec();
    x.extend(kind.to_ne_bytes());
    x.extend([0; 10]);
    x.extend(body);
    x.resize(x.len().next_multiple_of(4), 0);
    x
  }

  fn diag_msg(family: i32, ip: &[u8], port: u16, inode: u32) -> Vec<u8> {
    let mut x = vec![family as u8, 10, 0, 0];
    x.extend(port.to_be_bytes());
    x.extend([0; 2]);
    x.extend(ip);
    x.resize(68, 0);
    x.extend(inode.to_ne_bytes());
    x
  }

  #[test]
  fn diag_batches() {
    let mut batch = message(SOCK_DIAG_BY_FAMILY, &diag_msg(libc::AF_INET, &[0; 4], 8080, 7));
    let six = diag_msg(libc::AF_INET6, &Ipv6Addr::LOCALHOST.octets(), 443, 9);
    batch.extend(message(SOCK_DIAG_BY_FAMILY, &six));
    let mut found = Vec::new();
    assert!(!parse_diag(&batch, &mut found).unwrap(), "more batches to come");

    let done = message(libc::NLMSG_DONE as u16, &[0; 4]);
    assert!(parse_diag(&done, &mut found).unwrap());
    let want =
      [(SocketAddr::from(([0; 4], 8080)), 7), (SocketAddr::from((Ipv6Addr::LOCALHOST, 443)), 9)];
    assert_eq!(found, want);

    let refused = message(libc::NLMSG_ERROR as u16, &(-libc::ENOENT).to_ne_bytes());
    let e = parse_diag(&refused, &mut found).unwrap_err();
    assert_eq!(e.raw_os_error(), Some(libc::ENOENT));
    let e = parse_diag(&batch[..20], &mut found).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidData);
  }

  #[test]
  fn the_default_gateway() {
    let table = "\
Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT
docker0\t000011AC\t00000000\t0001\t0\t0\t0\t0000FFFF\t0\t0\t0
eth0\t0042A8C0\t00000000\t0001\t0\t0\t0\t00FFFFFF\t0\t0\t0
eth0\t00000000\t0142A8C0\t0003\t0\t0\t0\t00000000\t0\t0\t0
";
    assert_eq!(gateway_of(table), Some(Ipv4Addr::new(192, 168, 66, 1)));
    let none = table.lines().take(3).collect::<Vec<_>>().join("\n");
    assert_eq!(gateway_of(&none), None);
    assert_eq!(gateway_of(""), None);
  }

  #[test]
  fn alive_processes() {
    let p = |pid, ppid, name: &str| Some(Proc { pid, ppid, name: name.into() });
    for (stat, want) in [
      ("812 (dockerd) S 1 812 812 0 -1 4194560 7516 0 0 0", p(812, 1, "dockerd")),
      ("90 (my (odd) name) R 7 90 90 0 -1 4194304 0 0 0 0", p(90, 7, "my (odd) name")),
      ("812 (dockerd) D 1 812 812 0 -1 4194564 7516 0 0 0", p(812, 1, "dockerd")), // ending
      ("813 (sh) Z 1 813 813 0 -1 4227084 0 0 0 0", None),
      ("2 (kthreadd) S 0 0 0 0 -1 2129984 0 0 0 0", None),
      ("71 (jbd2/vdb-8) S 2 0 0 0 -1 2129984 0 0 0 0", None),
      ("", None),
    ] {
      assert_eq!(proc_of(stat.as_bytes()), want, "{stat}");
    }
  }

  #[test]
  fn data_disk_mounts() {
    // 45, made before the bind at /root it was moved below, comes first.
    let info = "\
22 1 254:0 / / ro,relatime - erofs /dev/vda ro
30 22 0:24 / /var rw,nosuid,nodev - tmpfs tmpfs rw,mode=755
31 30 254:16 / /var/lib rw,noatime - ext4 /dev/vdb rw,discard
33 22 0:30 / /Users/me/My\\040Code rw - virtiofs share0 rw
34 46 0:44 / /root/cache/tmp rw - tmpfs tmpfs rw
40 31 254:16 /docker /var/lib/docker rw,noatime shared:1 - ext4 /dev/vdb rw,discard
41 40 0:45 / /var/lib/docker/overlay2/ab/merged rw shared:2 - overlay overlay rw
42 40 0:46 / /var/lib/docker/containers/ab/mounts/shm rw - tmpfs shm rw
43 22 0:47 / /var/lib-other rw - tmpfs tmpfs rw
46 32 0:48 / /root/cache rw - tmpfs tmpfs rw
47 22 254:16 /lodka/root /root rw,noatime - ext4 /dev/vdb rw,discard";
    let want = [
      "/var/lib/docker/containers/ab/mounts/shm",
      "/var/lib/docker/overlay2/ab/merged",
      "/root/cache/tmp",
      "/var/lib/docker",
      "/root/cache",
      "/root",
    ];
    assert_eq!(mounts_of(info, "254:16", "/var/lib"), want);
    assert_eq!(unescape("/a\\040b\\134c\\0"), "/a b\\c\\0");
  }

  #[test]
  fn network_mounts_alone() {
    let info = "\
31 30 254:16 / /var/lib rw,noatime - ext4 /dev/vdb rw,discard
50 40 0:52 / /var/lib/docker/volumes/a/_data rw,relatime shared:5 - nfs4 :/export rw,vers=4.2
51 40 0:53 / /var/lib/docker/volumes/b\\040c/_data rw - nfs :/export rw,vers=3,nolock
52 40 0:54 / /var/lib/docker/volumes/d/_data rw - cifs //10.0.0.2/share rw,vers=3.1.1
53 22 0:55 / /mnt/x rw - smb3 //10.0.0.2/x rw
54 22 0:56 / /mnt/nfsd rw - nfsd nfsd rw";
    let want = [
      ("/var/lib/docker/volumes/a/_data", "nfs4"),
      ("/var/lib/docker/volumes/b c/_data", "nfs"),
      ("/var/lib/docker/volumes/d/_data", "cifs"),
      ("/mnt/x", "smb3"),
    ];
    let want: Vec<_> = want.iter().map(|x| (x.0.to_string(), x.1.to_string())).collect();
    assert_eq!(network_mounts(info), want);
  }
}
