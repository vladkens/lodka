// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! Thin wrappers over the Linux calls PID 1 needs: mounts, vsock sockets, the clock, addresses.

use std::ffi::CString;
use std::fs;
use std::io::{self, Read};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;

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

/// Sets the clock when it is off by more than half a second.
pub fn set_time(secs: u64, nanos: u32) -> io::Result<bool> {
  let mut now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
  // SAFETY: fills one timespec.
  unsafe { libc::clock_gettime(libc::CLOCK_REALTIME, &mut now) };
  let off = (now.tv_sec - secs as i64) as f64 + (now.tv_nsec - nanos as i64) as f64 / 1e9;
  if off.abs() < 0.5 {
    return Ok(false);
  }

  let ts = libc::timespec { tv_sec: secs as i64, tv_nsec: nanos as i64 };
  // SAFETY: one valid timespec.
  check(unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &ts) }, "clock_settime")?;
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

/// The names of the processes other than PID 1 that haven't ended: not yet zombies, so they may
/// still hold files open. Kernel threads aren't among them.
pub fn others() -> Vec<String> {
  let Ok(dir) = fs::read_dir("/proc") else { return Vec::new() };
  let mut out = Vec::new();
  for x in dir.flatten() {
    let pid = x.file_name().to_str().and_then(|x| x.parse::<u32>().ok());
    if pid.is_none_or(|x| x == 1) {
      continue;
    }

    // A process names itself: its name may be any bytes.
    if fs::read(x.path().join("stat")).is_ok_and(|x| alive(&String::from_utf8_lossy(&x))) {
      let name = fs::read(x.path().join("comm")).unwrap_or_default();
      out.push(String::from_utf8_lossy(&name).trim().to_string());
    }
  }

  out
}

/// Whether a process, by its `/proc/<pid>/stat`, runs or is still ending: not a zombie or dead,
/// and not a kernel thread (PF_KTHREAD in its flags).
fn alive(stat: &str) -> bool {
  const PF_KTHREAD: u64 = 0x0020_0000;
  // After the name in parentheses, which may hold spaces: state, ppid, pgrp, session, tty,
  // tpgid, flags.
  let Some((_, rest)) = stat.rsplit_once(')') else { return false };
  let f: Vec<&str> = rest.split_whitespace().collect();
  let flags = f.get(6).and_then(|x| x.parse::<u64>().ok());
  match (f.first(), flags) {
    (Some(&("Z" | "X" | "x")), _) | (_, None) => false,
    (_, Some(x)) => x & PF_KTHREAD == 0,
  }
}

/// Whether a block device holds an ext2/3/4 file system: its superblock's magic at 1080.
pub fn is_ext4(dev: &str) -> io::Result<bool> {
  let mut buf = [0u8; 1082];
  fs::File::open(dev)?.read_exact(&mut buf)?;
  Ok(buf[1080..1082] == [0x53, 0xef])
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

/// The IPv4 address of interface `name`, once it has one.
pub fn ipv4(name: &str) -> Option<Ipv4Addr> {
  let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
  // SAFETY: getifaddrs fills a list freed below; each entry is read while it lives.
  unsafe {
    if libc::getifaddrs(&mut list) != 0 {
      return None;
    }

    let mut found = None;
    let mut cur = list;
    while !cur.is_null() {
      let x = &*cur;
      let addr = x.ifa_addr;
      let ours = std::ffi::CStr::from_ptr(x.ifa_name).to_bytes() == name.as_bytes();
      if ours && !addr.is_null() && (*addr).sa_family as i32 == libc::AF_INET {
        let sin = &*(addr as *const libc::sockaddr_in);
        found = Some(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)));
        break;
      }

      cur = x.ifa_next;
    }

    libc::freeifaddrs(list);
    found
  }
}

/// The TCP ports listened on for every address or the loopback, from /proc/net/tcp and tcp6:
/// those `agent::forward` reaches. A port Docker publishes on 127.0.0.1 only
/// (`-p 127.0.0.1:5432:5432`) is one, as Docker Desktop has it on the Mac's localhost.
pub fn listening_ports() -> Vec<u16> {
  let mut ports: Vec<u16> = ["/proc/net/tcp", "/proc/net/tcp6"]
    .into_iter()
    .filter_map(|x| fs::read_to_string(x).ok())
    .flat_map(|x| parse_listening(&x))
    .collect();
  ports.sort_unstable();
  ports.dedup();
  ports
}

fn parse_listening(text: &str) -> Vec<u16> {
  let mut ports = Vec::new();
  for line in text.lines().skip(1) {
    let mut cols = line.split_whitespace().skip(1);
    let (Some(local), Some(_), Some(state)) = (cols.next(), cols.next(), cols.next()) else {
      continue;
    };

    let Some((addr, port)) = local.split_once(':') else { continue };
    if state != "0A" || !reachable(addr) {
      continue; // not LISTEN, or on an address `forward` doesn't dial
    }

    if let Ok(port) = u16::from_str_radix(port, 16) {
      ports.push(port);
    }
  }

  ports
}

/// Whether a local address of /proc/net/tcp or tcp6 is every address or the loopback. The kernel
/// prints each 32-bit word of the address as hex in the CPU's order, little-endian here.
fn reachable(addr: &str) -> bool {
  if !addr.len().is_multiple_of(8) {
    return false;
  }

  let mut bytes = Vec::new();
  for i in (0..addr.len()).step_by(8) {
    let Some(word) = addr.get(i..i + 8).and_then(|x| u32::from_str_radix(x, 16).ok()) else {
      return false;
    };

    bytes.extend(word.to_le_bytes());
  }

  if let Ok(x) = <[u8; 4]>::try_from(bytes.as_slice()) {
    let ip = Ipv4Addr::from(x);
    return ip.is_unspecified() || ip == Ipv4Addr::LOCALHOST;
  }

  let ip = <[u8; 16]>::try_from(bytes.as_slice()).map(Ipv6Addr::from);
  ip.is_ok_and(|x| x.is_unspecified() || x == Ipv6Addr::LOCALHOST)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn listening() {
    let tcp = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 1 1
   1: 0100007F:1538 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 2 1
   2: 0F02000A:0016 0202000A:C350 01 00000000:00000000 00:00000000 00000000     0        0 3 1
   3: 0200007F:0CEA 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 4 1
   4: 0F02000A:1F91 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 5 1";
    assert_eq!(parse_listening(tcp), [8080, 5432]);

    let tcp6 = "  sl  local_address remote_address st
   0: 00000000000000000000000000000000:01BB 00000000000000000000000000000000:0000 0A 0
   1: 00000000000000000000000001000000:1F92 00000000000000000000000000000000:0000 0A 0
   2: 000080FE00000000FF0F0002FE0A0F00:1F93 00000000000000000000000000000000:0000 0A 0";
    assert_eq!(parse_listening(tcp6), [443, 8082]);
  }

  #[test]
  fn reachable_addresses() {
    for (addr, want) in [
      ("00000000", true),
      ("0100007F", true),  // 127.0.0.1
      ("0200007F", false), // 127.0.0.2
      ("0F02000A", false), // 10.0.2.15
      ("00000000000000000000000000000000", true),
      ("00000000000000000000000001000000", true),  // ::1
      ("0000000000000000FFFF00000100007F", false), // ::ffff:127.0.0.1
      ("0100007", false),
      ("zz00007F", false),
      ("", false),
    ] {
      assert_eq!(reachable(addr), want, "{addr}");
    }
  }

  #[test]
  fn alive_processes() {
    for (stat, want) in [
      ("812 (dockerd) S 1 812 812 0 -1 4194560 7516 0 0 0", true),
      ("90 (my (odd) name) R 1 90 90 0 -1 4194304 0 0 0 0", true),
      ("812 (dockerd) D 1 812 812 0 -1 4194564 7516 0 0 0", true), // ending, files still open
      ("813 (sh) Z 1 813 813 0 -1 4227084 0 0 0 0", false),
      ("2 (kthreadd) S 0 0 0 0 -1 2129984 0 0 0 0", false),
      ("71 (jbd2/vdb-8) S 2 0 0 0 -1 2129984 0 0 0 0", false),
      ("", false),
    ] {
      assert_eq!(alive(stat), want, "{stat}");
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
}
