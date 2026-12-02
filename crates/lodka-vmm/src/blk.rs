// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! The virtio block device over a raw image file: the read-only root and the data disk. Reads
//! and writes go straight between the file and guest memory (`preadv`/`pwritev`), a queue per
//! vCPU, each served on a thread of its own; a discard punches a hole, so space Docker frees in
//! the guest goes back to the Mac, and so does a write of zeroes: ext4's inode tables, which the
//! guest zeroes after making or growing the file system, are 1 GiB of zeroes on a 64 GiB disk.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::thread::JoinHandle;

use crate::mem::Mem;
use crate::virtio::{Chain, Device, Irq, Queue, Wake, worker};

const F_SEG_MAX: u64 = 1 << 2;
const F_RO: u64 = 1 << 5;
const F_BLK_SIZE: u64 = 1 << 6;
const F_FLUSH: u64 = 1 << 9;
const F_MQ: u64 = 1 << 12;
const F_DISCARD: u64 = 1 << 13;
const F_WRITE_ZEROES: u64 = 1 << 14;

const T_IN: u32 = 0;
const T_OUT: u32 = 1;
const T_FLUSH: u32 = 4;
const T_GET_ID: u32 = 8;
const T_DISCARD: u32 = 11;
const T_WRITE_ZEROES: u32 = 13;

/// virtio_blk_discard_write_zeroes.flags, in its low byte: the zeroes may be a hole.
const UNMAP: u8 = 1 << 0;

const S_OK: u8 = 0;
const S_IOERR: u8 = 1;
const S_UNSUPP: u8 = 2;

const SECTOR: u64 = 512;
const SEG_MAX: u32 = 126;
/// The host file system's block: holes are punched in whole blocks only.
const HOLE: u64 = 4096;

pub struct Blk {
  disk: Arc<Disk>,
  /// One per queue.
  wakes: Vec<Arc<Wake>>,
  /// The queues' threads, once the driver started them.
  threads: Vec<JoinHandle<()>>,
}

/// What every queue's thread serves.
struct Disk {
  file: File,
  ro: bool,
  /// Bytes, whole sectors: requests past it fail.
  size: u64,
  id: String,
}

impl Blk {
  pub fn new(file: File, ro: bool, id: &str, queues: usize) -> io::Result<Blk> {
    let size = file.metadata()?.len() / SECTOR * SECTOR;
    let disk = Arc::new(Disk { file, ro, size, id: id.to_string() });
    let wakes = (0..queues.max(1)).map(|_| Wake::new().map(Arc::new)).collect::<io::Result<_>>()?;
    Ok(Blk { disk, wakes, threads: Vec::new() })
  }
}

/// A machine that stopped drops its devices: the queues' threads end, and the disk's file closes
/// with the last of them. Only then is the disk free for the next VM: a flock lasts as long as
/// the file is open.
impl Drop for Blk {
  fn drop(&mut self) {
    for x in &self.wakes {
      x.stop();
    }

    for x in self.threads.drain(..) {
      let _ = x.join();
    }
  }
}

impl Device for Blk {
  fn kind(&self) -> u32 {
    2
  }

  fn features(&self) -> u64 {
    let rw = if self.disk.ro { F_RO } else { F_DISCARD | F_WRITE_ZEROES };
    F_SEG_MAX | F_BLK_SIZE | F_FLUSH | F_MQ | rw
  }

  fn queues(&self) -> Vec<u16> {
    vec![256; self.wakes.len()]
  }

  /// struct virtio_blk_config, up to the write zeroes fields.
  fn config(&self) -> Vec<u8> {
    let mut c = vec![0u8; 60];
    c[0..8].copy_from_slice(&(self.disk.size / SECTOR).to_le_bytes());
    c[12..16].copy_from_slice(&SEG_MAX.to_le_bytes());
    c[20..24].copy_from_slice(&(SECTOR as u32).to_le_bytes());
    c[34..36].copy_from_slice(&(self.wakes.len() as u16).to_le_bytes()); // num_queues
    c[36..40].copy_from_slice(&(1u32 << 22).to_le_bytes()); // max_discard_sectors: 2 GiB
    c[40..44].copy_from_slice(&1u32.to_le_bytes()); // max_discard_seg
    c[44..48].copy_from_slice(&((HOLE / SECTOR) as u32).to_le_bytes());
    c[48..52].copy_from_slice(&(1u32 << 22).to_le_bytes()); // max_write_zeroes_sectors: 2 GiB
    c[52..56].copy_from_slice(&1u32.to_le_bytes()); // max_write_zeroes_seg
    c[56] = 1; // write_zeroes_may_unmap
    c
  }

  fn activate(&mut self, mem: Arc<Mem>, queues: Vec<Queue>, irq: Irq) -> io::Result<()> {
    for (i, mut q) in queues.into_iter().enumerate() {
      let (mem, irq, disk) = (mem.clone(), irq.clone(), self.disk.clone());
      let t = worker(&format!("blk-{}-{i}", disk.id), self.wakes[i].clone(), move || {
        let used = drain(&mut q, &mem, &disk)?;
        if used && q.wants_irq(&mem) {
          irq.used();
        }

        Ok(())
      })?;
      self.threads.push(t);
    }

    Ok(())
  }

  fn notify(&mut self, queue: u16) {
    if let Some(x) = self.wakes.get(queue as usize) {
      x.wake();
    }
  }
}

/// Serves the queue until it is empty; returns whether it used any buffers.
fn drain(q: &mut Queue, mem: &Mem, disk: &Disk) -> io::Result<bool> {
  let mut used = false;
  loop {
    q.set_notify(mem, false)?;
    while let Some(chain) = q.pop(mem)? {
      let len = serve(mem, &chain, disk);
      q.push(mem, chain.head, len)?;
      used = true;
    }

    q.set_notify(mem, true)?;
    if !q.pending(mem)? {
      return Ok(used);
    }
  }
}

/// Serves one request; returns how many bytes it wrote into the chain (data and status).
fn serve(mem: &Mem, chain: &Chain, disk: &Disk) -> u32 {
  let wlen = chain.write_len();
  if wlen == 0 {
    return 0;
  }

  let mut hdr = [0u8; 16];
  let (status, data) = match chain.read_at(mem, 0, &mut hdr) {
    Ok(16) => {
      let kind = u32::from_le_bytes(hdr[..4].try_into().unwrap());
      let off = u64::from_le_bytes(hdr[8..].try_into().unwrap()).saturating_mul(SECTOR);
      match request(mem, chain, disk, kind, off) {
        Ok(x) => x,
        Err(e) => {
          eprintln!("lodka: blk-{}: {e}", disk.id);
          (S_IOERR, 0)
        }
      }
    }
    _ => (S_IOERR, 0),
  };

  let _ = chain.write_at(mem, wlen - 1, &[status]);
  (data + 1) as u32
}

fn request(mem: &Mem, chain: &Chain, disk: &Disk, kind: u32, off: u64) -> io::Result<(u8, usize)> {
  let fd = disk.file.as_raw_fd();
  let inside = |len: usize| off.checked_add(len as u64).is_some_and(|x| x <= disk.size);
  let rep = match kind {
    T_IN if !inside(chain.write_len() - 1) => (S_IOERR, 0),
    T_IN => {
      let len = chain.write_len() - 1;
      let iov = chain.iovecs(mem, true, 0, len)?;
      // SAFETY: the iovecs point into guest memory, checked by `iovecs`.
      let n = unsafe { libc::preadv(fd, iov.as_ptr(), iov.len() as i32, off as i64) };
      if n < 0 {
        return Err(io::Error::last_os_error());
      }

      if (n as usize) < len {
        return Err(io::Error::other(format!("read {n} of {len} bytes at {off}")));
      }

      (S_OK, len)
    }
    T_OUT if disk.ro || !inside(chain.read_len() - 16) => (S_IOERR, 0),
    T_OUT => {
      let len = chain.read_len() - 16;
      let iov = chain.iovecs(mem, false, 16, len)?;
      // SAFETY: as for T_IN.
      let n = unsafe { libc::pwritev(fd, iov.as_ptr(), iov.len() as i32, off as i64) };
      if n < 0 {
        return Err(io::Error::last_os_error());
      }

      if (n as usize) < len {
        return Err(io::Error::other(format!("wrote {n} of {len} bytes at {off}")));
      }

      (S_OK, 0)
    }
    T_FLUSH => {
      // A barrier, not F_FULLFSYNC (File::sync_data on macOS): earlier writes reach the disk
      // first, so the guest's journal holds across a power loss, at a quarter of the cost.
      // SAFETY: fcntl on an open file.
      if unsafe { libc::fcntl(fd, libc::F_BARRIERFSYNC) } != 0 {
        return Err(io::Error::last_os_error());
      }

      (S_OK, 0)
    }
    T_GET_ID => {
      let mut buf = [0u8; 20];
      let n = disk.id.len().min(20);
      buf[..n].copy_from_slice(&disk.id.as_bytes()[..n]);
      (S_OK, chain.write_at(mem, 0, &buf)?)
    }
    T_DISCARD | T_WRITE_ZEROES if !disk.ro => {
      // struct virtio_blk_discard_write_zeroes: sector, num_sectors, flags
      let mut seg = [0u8; 16];
      chain.read_at(mem, 16, &mut seg)?;
      let start = u64::from_le_bytes(seg[..8].try_into().unwrap()).saturating_mul(SECTOR);
      let len = u32::from_le_bytes(seg[8..12].try_into().unwrap()) as u64 * SECTOR;
      let unmap = seg[12] & UNMAP != 0;
      if start.checked_add(len).is_none_or(|x| x > disk.size) {
        return Ok((S_IOERR, 0));
      }

      match kind {
        T_DISCARD => punch(&disk.file, start, len)?,
        _ => zero(&disk.file, start, len, unmap)?,
      }

      (S_OK, 0)
    }
    _ => (S_UNSUPP, 0),
  };

  Ok(rep)
}

/// Frees the whole host blocks inside `start..start + len`.
fn punch(file: &File, start: u64, len: u64) -> io::Result<()> {
  let (from, to) = (start.next_multiple_of(HOLE), (start + len) / HOLE * HOLE);
  if to <= from {
    return Ok(());
  }

  #[repr(C)]
  struct Punchhole {
    flags: u32,
    reserved: u32,
    offset: i64,
    length: i64,
  }

  let arg = Punchhole { flags: 0, reserved: 0, offset: from as i64, length: (to - from) as i64 };
  // SAFETY: F_PUNCHHOLE reads one fpunchhole_t.
  match unsafe { libc::fcntl(file.as_raw_fd(), libc::F_PUNCHHOLE, &arg) } {
    0 => Ok(()),
    _ => Err(io::Error::last_os_error()),
  }
}

/// Zeroes `start..start + len`: the whole host blocks inside become a hole when the guest lets
/// them go (`unmap`), the rest is written with zeroes.
fn zero(file: &File, start: u64, len: u64, unmap: bool) -> io::Result<()> {
  let end = start + len;
  let (from, to) = (start.next_multiple_of(HOLE), end / HOLE * HOLE);
  if !unmap || to <= from {
    return write_zeroes(file, start, end);
  }

  write_zeroes(file, start, from)?;
  // A file system without holes (APFS has them) gets the zeroes written instead.
  if punch(file, from, to - from).is_err() {
    write_zeroes(file, from, to)?;
  }

  write_zeroes(file, to, end)
}

/// Writes zeroes over `start..end`, at most 1 MiB at a time.
fn write_zeroes(file: &File, start: u64, end: u64) -> io::Result<()> {
  let buf = vec![0u8; end.saturating_sub(start).min(1 << 20) as usize];
  let mut at = start;
  while at < end {
    let n = (end - at).min(buf.len() as u64) as usize;
    file.write_all_at(&buf[..n], at)?;
    at += n as u64;
  }

  Ok(())
}

#[cfg(test)]
mod tests {
  use std::os::unix::fs::MetadataExt;

  use super::*;

  /// A file of `blocks` host blocks of 0xff.
  fn full(name: &str, blocks: u64) -> File {
    let path = std::env::temp_dir().join(format!("lodka-blk-{name}-{}", std::process::id()));
    let file = File::options().read(true).write(true).create(true).truncate(true).open(&path);
    let file = file.unwrap();
    std::fs::remove_file(&path).unwrap();
    file.write_all_at(&vec![0xff; (blocks * HOLE) as usize], 0).unwrap();
    file.sync_all().unwrap();
    file
  }

  fn bytes(file: &File) -> Vec<u8> {
    let mut buf = vec![0u8; file.metadata().unwrap().len() as usize];
    file.read_exact_at(&mut buf, 0).unwrap();
    buf
  }

  fn zeroed(buf: &[u8], start: usize, end: usize) -> bool {
    buf.iter().enumerate().all(|(i, x)| *x == if (start..end).contains(&i) { 0 } else { 0xff })
  }

  #[test]
  fn write_zeroes_punch_the_whole_blocks_and_write_the_edges() {
    let file = full("unmap", 4);
    let before = file.metadata().unwrap().blocks();
    let (start, len) = (HOLE - 512, 2 * HOLE + 1024);
    zero(&file, start, len, true).unwrap();

    assert!(zeroed(&bytes(&file), start as usize, (start + len) as usize));
    // Two whole blocks are a hole now: st_blocks counts 512 bytes.
    assert_eq!(file.metadata().unwrap().blocks(), before - 2 * HOLE / 512);
  }

  #[test]
  fn write_zeroes_without_unmap_keep_the_blocks() {
    let file = full("keep", 4);
    let before = file.metadata().unwrap().blocks();
    zero(&file, 512, 3 * HOLE, false).unwrap();

    assert!(zeroed(&bytes(&file), 512, 512 + 3 * HOLE as usize));
    assert_eq!(file.metadata().unwrap().blocks(), before);
  }

  #[test]
  fn write_zeroes_inside_one_block_are_written() {
    let file = full("small", 2);
    zero(&file, 1024, 1024, true).unwrap();

    assert!(zeroed(&bytes(&file), 1024, 2048));
  }

  #[test]
  fn a_dropped_device_frees_its_disk() {
    let path = std::env::temp_dir().join(format!("lodka-blk-lock-{}", std::process::id()));
    let open = || File::options().read(true).write(true).create(true).truncate(false).open(&path);
    // SAFETY: flock on an open file.
    let lock = |f: &File| unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
    let file = open().unwrap();
    file.set_len(1 << 20).unwrap();
    assert!(lock(&file));

    let mut blk = Blk::new(file, false, "lock", 2).unwrap();
    let mem = Arc::new(Mem::new(0x4000_0000, 0x10000).unwrap());
    let irq = Irq::new(0, Arc::new(|| {}));
    blk.activate(mem, vec![Queue::default(); 2], irq).unwrap();
    assert!(!lock(&open().unwrap()));

    drop(blk);
    assert!(lock(&open().unwrap()));
    std::fs::remove_file(&path).unwrap();
  }
}
