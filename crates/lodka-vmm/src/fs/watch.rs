// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! Changes on the Mac under a folder, from FSEvents: the path of each file changed, how, and the
//! file's number, as they happen, in the batches FSEvents gives, without those this process made
//! (the guest's own).
//! https://developer.apple.com/documentation/coreservices/file_system_events

use std::ffi::{CStr, c_char, c_void};
use std::io;
use std::ptr::{null, null_mut};

/// kFSEventStreamCreateFlag*: deliver each event at once, not this process's, per file, each
/// path in a dictionary with the file's number.
const CF_TYPES: u32 = 0x01;
const NO_DEFER: u32 = 0x02;
const IGNORE_SELF: u32 = 0x08;
const FILE_EVENTS: u32 = 0x10;
const EXTENDED_DATA: u32 = 0x40;
const SINCE_NOW: u64 = u64::MAX;
const UTF8: u32 = 0x0800_0100;
/// kCFNumberSInt64Type.
const SINT64: isize = 4;

type Ref = *const c_void;

#[repr(C)]
struct Context {
  version: isize,
  info: *mut c_void,
  retain: Ref,
  release: Ref,
  copy_description: Ref,
}

/// CFArrayCallBacks, used only by its address.
#[repr(C)]
struct ArrayCallBacks([usize; 5]);

type Callback = extern "C" fn(Ref, *mut c_void, usize, *mut c_void, *const u32, *const u64);

#[link(name = "CoreServices", kind = "framework")]
unsafe extern "C" {
  fn FSEventStreamCreate(
    alloc: Ref,
    callback: Callback,
    context: *const Context,
    paths: Ref,
    since: u64,
    latency: f64,
    flags: u32,
  ) -> Ref;
  fn FSEventStreamSetDispatchQueue(stream: Ref, queue: *mut c_void);
  fn FSEventStreamStart(stream: Ref) -> u8;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
  static kCFTypeArrayCallBacks: ArrayCallBacks;
  fn CFStringCreateWithBytes(alloc: Ref, b: *const u8, len: isize, enc: u32, ext: u8) -> Ref;
  fn CFArrayCreate(
    alloc: Ref,
    values: *const Ref,
    n: isize,
    callbacks: *const ArrayCallBacks,
  ) -> Ref;
  fn CFRelease(x: Ref);
  fn CFArrayGetValueAtIndex(a: Ref, i: isize) -> Ref;
  fn CFDictionaryGetValue(d: Ref, key: Ref) -> Ref;
  fn CFStringGetLength(s: Ref) -> isize;
  fn CFStringGetMaximumSizeForEncoding(len: isize, enc: u32) -> isize;
  fn CFStringGetCString(s: Ref, buf: *mut c_char, size: isize, enc: u32) -> u8;
  fn CFNumberGetValue(n: Ref, kind: isize, out: *mut c_void) -> u8;
}

unsafe extern "C" {
  fn dispatch_queue_create(label: *const c_char, attr: *mut c_void) -> *mut c_void;
}

/// A change FSEvents saw.
pub struct Event {
  pub path: Vec<u8>,
  /// kFSEventStreamEventFlag*, which a file keeps from its earlier events.
  pub flags: u32,
  /// The file's inode number: of the file renamed, or of one renamed over, at either path.
  pub file: Option<u64>,
}

/// Gets each batch of changes, in the order they happened.
pub type Handler = Box<dyn Fn(&[Event]) + Send + Sync>;

/// The callback's: the handler, and the keys of an event's dictionary, which FSEvents.h makes
/// with CFSTR (kFSEventStreamEventExtendedDataPathKey, kFSEventStreamEventExtendedFileIDKey).
struct Info {
  f: Handler,
  path: Ref,
  file: Ref,
}

/// Watches `root` for the rest of the process's life, calling `f` on a queue of its own.
pub fn start(root: &CStr, f: Handler) -> io::Result<()> {
  // The stream is never stopped, so its handler is never freed.
  let info =
    Box::into_raw(Box::new(Info { f, path: string_of(b"path"), file: string_of(b"fileID") }));
  let flags = CF_TYPES | NO_DEFER | IGNORE_SELF | FILE_EVENTS | EXTENDED_DATA;
  // SAFETY: CoreFoundation and FSEvents calls on objects made here; the stream copies the
  // context and keeps the paths it needs.
  unsafe {
    let path = string_of(root.to_bytes());
    let paths = CFArrayCreate(null(), &path, 1, &raw const kCFTypeArrayCallBacks);
    let ctx = Context {
      version: 0,
      info: info.cast(),
      retain: null(),
      release: null(),
      copy_description: null(),
    };
    let stream = FSEventStreamCreate(null(), changed, &ctx, paths, SINCE_NOW, 0.0, flags);

    CFRelease(paths);
    CFRelease(path);
    if stream.is_null() {
      drop(Box::from_raw(info));
      return Err(io::Error::other("FSEvents: no stream"));
    }

    let queue = dispatch_queue_create(c"lodka.fsevents".as_ptr(), null_mut());
    FSEventStreamSetDispatchQueue(stream, queue);
    if FSEventStreamStart(stream) == 0 {
      return Err(io::Error::other("FSEvents: the stream did not start"));
    }
  }

  Ok(())
}

extern "C" fn changed(
  _stream: Ref,
  info: *mut c_void,
  n: usize,
  paths: *mut c_void,
  flags: *const u32,
  _ids: *const u64,
) {
  // SAFETY: FSEvents passes a CFArray of `n` dictionaries and as many flags, and the `info` that
  // `start` leaked.
  unsafe {
    let info = &*(info as *const Info);
    let flags = std::slice::from_raw_parts(flags, n);
    let mut events = Vec::with_capacity(n);
    for (i, &flags) in flags.iter().enumerate() {
      let d = CFArrayGetValueAtIndex(paths.cast_const(), i as isize);
      let Some(path) = string(CFDictionaryGetValue(d, info.path)) else { continue };
      let number = CFDictionaryGetValue(d, info.file);
      let mut file = 0i64;
      let got = !number.is_null() && CFNumberGetValue(number, SINT64, (&raw mut file).cast()) != 0;
      events.push(Event { path, flags, file: got.then_some(file as u64) });
    }

    (info.f)(&events);
  }
}

/// A CFString of UTF-8 bytes, to release.
fn string_of(b: &[u8]) -> Ref {
  // SAFETY: the bytes are read for their length.
  unsafe { CFStringCreateWithBytes(null(), b.as_ptr(), b.len() as isize, UTF8, 0) }
}

/// A CFString's UTF-8 bytes; None for none.
fn string(s: Ref) -> Option<Vec<u8>> {
  if s.is_null() {
    return None;
  }

  // SAFETY: a CFString FSEvents passed, read into a buffer of the size CoreFoundation asks.
  unsafe {
    let size = CFStringGetMaximumSizeForEncoding(CFStringGetLength(s), UTF8) + 1;
    let mut buf = vec![0u8; size as usize];
    if CFStringGetCString(s, buf.as_mut_ptr().cast(), size, UTF8) == 0 {
      return None;
    }

    Some(CStr::from_ptr(buf.as_ptr().cast()).to_bytes().to_vec())
  }
}

#[cfg(test)]
mod tests {
  use std::ffi::CString;
  use std::process::Command;
  use std::sync::mpsc;
  use std::time::{Duration, Instant};

  use super::*;

  /// Another process's rename: two events of the file's number, the old path then the new, in
  /// one batch.
  #[test]
  fn renames_come_as_two_events_of_one_file() {
    let dir = std::env::temp_dir().join(format!("lodka-watch-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dir = dir.canonicalize().unwrap();
    let (tx, rx) = mpsc::channel();
    let f = move |x: &[Event]| {
      let x = x.iter().map(|e| (e.path.clone(), e.flags, e.file)).collect::<Vec<_>>();
      let _ = tx.send(x);
    };

    let root = CString::new(dir.as_os_str().as_encoded_bytes()).unwrap();
    start(&root, Box::new(f)).unwrap();
    let (a, b) = (dir.join("a"), dir.join("b"));
    let sh = format!("echo x > {0} && mv {0} {1}", a.display(), b.display());
    assert!(Command::new("sh").args(["-c", &sh]).status().unwrap().success());

    let path = |p: &std::path::Path| p.as_os_str().as_encoded_bytes().to_vec();
    let deadline = Instant::now() + Duration::from_secs(10);
    let found = loop {
      let left = deadline.saturating_duration_since(Instant::now());
      let Ok(batch) = rx.recv_timeout(left) else { break false };
      let pair = batch.windows(2).any(|x| {
        let renamed = x[0].1 & x[1].1 & 0x800 != 0;
        x[0].0 == path(&a) && x[1].0 == path(&b) && renamed && x[0].2.is_some() && x[0].2 == x[1].2
      });

      if pair {
        break true;
      }
    };

    let _ = std::fs::remove_dir_all(&dir);
    assert!(found, "no rename of a to b");
  }
}
