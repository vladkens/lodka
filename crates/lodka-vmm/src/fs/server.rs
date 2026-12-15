// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! The FUSE server behind the virtio file system: the guest kernel's requests, answered from
//! the Mac folder it shares. A node is a file's `(dev, ino)` with the guest's lookup count,
//! reached again through its path from `fsgetpath` and checked to be the same file; only open
//! files and directories hold descriptors. A volume that finds no path by inode (exFAT, FAT)
//! keeps each node's path instead, the one the guest found it by and moved it to. Each node has a
//! class from the share's rules (`rules`): what the guest may neither see nor change is refused
//! here, whatever it asks.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStringExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use std::{io, thread};

use super::Ioctls;
use super::abi::{self, Pod};
use super::mac::{self, Entry, S_IFDIR, S_IFLNK, S_IFMT, S_IFREG, Stat};
use super::rules::{Class, Place, Rules};
use super::watch::Event;
use crate::mem::Mem;
use crate::virtio::Chain;

// Linux's numbers, which the guest reads.
const EPERM: i32 = 1;
const ENOENT: i32 = 2;
const EIO: i32 = 5;
const E2BIG: i32 = 7;
const EAGAIN: i32 = 11;
const ENOMEM: i32 = 12;
const EACCES: i32 = 13;
const EBUSY: i32 = 16;
const EEXIST: i32 = 17;
const ENOTDIR: i32 = 20;
const EINVAL: i32 = 22;
const ENFILE: i32 = 23;
const ENOTTY: i32 = 25;
const EROFS: i32 = 30;
const ERANGE: i32 = 34;
const EDEADLK: i32 = 35;
const ENAMETOOLONG: i32 = 36;
const ENOSYS: i32 = 38;
const ELOOP: i32 = 40;
const ENODATA: i32 = 61;
const ESTALE: i32 = 116;
/// lodka's: the guest sends the request again on a request queue (guest/patches).
const SYNC_AGAIN: i32 = 1024;

/// The extended attribute Linux keeps a file's capabilities in.
const CAPABILITY: &CStr = c"security.capability";

/// kFSEventStreamEventFlag*: events were lost; a name was made, removed or renamed; the contents
/// changed; a directory's.
const LOST: u32 = 0x01 | 0x02 | 0x04;
const CREATED: u32 = 0x100;
const REMOVED: u32 = 0x200;
const RENAMED: u32 = 0x800;
const MOVED: u32 = REMOVED | RENAMED;
const NAME: u32 = CREATED | MOVED;
const DATA: u32 = 0x1000;
const IS_DIR: u32 = 0x20000;
/// Its mode, ACL or owner changed.
const META: u32 = 0x400 | 0x4000;

/// How long the guest may trust a name, its absence and attributes without asking again: long
/// while FSEvents tells it what changes on the Mac, else a second.
const TTL: Duration = Duration::from_secs(3600);
const UNWATCHED_TTL: Duration = Duration::from_secs(1);
/// The largest READ or WRITE: 256 guest pages.
const MAX_IO: u32 = 1 << 20;
/// The largest COPY_FILE_RANGE: a shorter copy is an answer too, and a request holds its thread
/// no longer.
const MAX_COPY: u64 = 64 << 20;
/// Linux's largest extended attribute, and list of their names.
const MAX_XATTR: usize = 64 * 1024;
/// Directories whose descriptors are kept for lookups in them.
const DIRS: usize = 256;
/// Files released and not yet closed: past this many, the next is closed at once.
const CLOSING: usize = 4096;
/// Listings the guest is reading at once, each with a descriptor: past this, the oldest goes.
const LISTS: usize = 64;
/// Nodes the guest may hold at once, some 150 bytes each: a guest kernel keeps far fewer inodes,
/// one that never forgets gets ENOMEM.
const NODES: usize = 4 << 20;
/// Files made on the Mac that the guest heard of before it had nodes for them, kept for when it
/// does: past this many, forgotten.
const TOLD: usize = 16 << 10;
/// Missing names the guest caches as long as a name, kept for when the Mac makes a file by another
/// spelling (`Misses`), some 100 bytes each: past this many, a miss is cached for no time.
const MISSES: usize = 128 << 10;

/// Where the notifications of the guest's own changes go, as `changed`'s do.
pub type Tell = Box<dyn Fn(Vec<Vec<u8>>) + Send + Sync>;

pub struct Server {
  root: CString,
  rules: Rules,
  nodes: Mutex<Nodes>,
  max_nodes: usize,
  handles: Mutex<HashMap<u64, Arc<Handle>>>,
  /// Half the descriptors the process may have: the rest stay for its disks, network and
  /// FSEvents.
  max_handles: usize,
  next_fh: AtomicU64,
  /// Descriptors of directories the guest works in, by node.
  dirs: Mutex<HashMap<u64, Arc<OwnedFd>>>,
  /// How many times they were dropped, counted with `dirs` held.
  dropped: AtomicU64,
  /// The listings the guest is reading, oldest first.
  lists: Mutex<Vec<Arc<Dirlist>>>,
  /// The guest's kernel opens directories with no OPENDIR, told ENOSYS once.
  no_opendir: AtomicBool,
  /// FSEvents tells the guest what changes on the Mac.
  watched: AtomicBool,
  /// The changes FSEvents saw so far: what was found before the last may be old.
  mac_changes: AtomicU64,
  /// Those and the guest's own: what was listed before the last may be old.
  changes: AtomicU64,
  /// The moves FSEvents saw so far: a class found before the last may be old.
  moves: AtomicU64,
  /// The ioctls answered, on one file.
  ioctls: Option<Ioctls>,
  misses: Mutex<Misses>,
  /// Whether each volume, by number, is a disk of the Mac's, as told at a written file's close.
  locals: Mutex<HashMap<i32, bool>>,
  tell: OnceLock<Tell>,
}

#[derive(Clone, Copy)]
struct Node {
  dev: i32,
  ino: u64,
  kind: u32,
  /// The guest's lookups not yet forgotten.
  refs: u64,
  /// The file's mtime and size as the guest was last told them. Unchanged at an open, its
  /// attributes and pages in the guest are good: the guest drops pages when either changes.
  seen: Option<((i64, u32), u64)>,
  /// The guest knows the name was made: it made the file, or was told that FSEvents saw it made.
  told: bool,
  /// The guest made the file, and neither it nor the Mac has changed it since but by writes and
  /// the guest's renames: it has no capability (`security.capability`). Holds `moves` then: a
  /// move on the Mac may take it out of the share, where its changes go unseen.
  bare: Option<u64>,
  /// The strictest it was found by: a file has one class however the guest reaches it.
  place: Place,
  /// `moves` when its class was last found from its path.
  placed: u64,
  /// Its volume finds no path by inode: the node keeps its own (`Nodes::paths`).
  by_path: bool,
  /// `Nodes::finds` when the guest last found it by its path.
  found: u64,
}

struct Nodes {
  ids: HashMap<u64, Node>,
  /// The nodes by their files. On a volume found by path, by the number each had when last seen,
  /// which may have passed to another file since.
  keys: HashMap<(i32, u64), u64>,
  /// On volumes found by path, each node's path, and the nodes at a path by its spelling folded
  /// (`mac::fold`), as exFAT and FAT find names and FSEvents spells them in any case; several for
  /// names a volume keeps apart (ß and ss). A node without a path is gone, as a file removed.
  paths: HashMap<u64, Arc<[u8]>>,
  at: BTreeSet<(Vec<u8>, u64)>,
  /// Counts the moves of paths: a path found before one may lead nowhere.
  moved: u64,
  /// Counts the nodes found by their paths.
  finds: u64,
  /// Each volume the guest reached, by `dev`: whether it finds no path by inode.
  vols: HashMap<i32, bool>,
  next: u64,
  /// Files without a node the guest was told were made, by `(dev, ino)`: at most TOLD.
  told: HashSet<(i32, u64)>,
}

/// Missing names the guest trusts for long, by folder node and the name folded as the volume
/// compares names (`mac::fold`), for a file the Mac makes by another spelling (`found`). Two
/// generations, each a TTL long: the older goes as one begins, a TTL after the last of it was told.
#[derive(Default)]
struct Misses {
  new: HashMap<(u64, Vec<u8>), Vec<Vec<u8>>>,
  old: HashMap<(u64, Vec<u8>), Vec<Vec<u8>>>,
  since: Option<Instant>,
}

/// A node found by its file, and on a volume found by path the node's path, which must still
/// hold that file (`Server::checked`).
type Found = Option<(u64, Option<Arc<[u8]>>)>;

/// The path a node keeps on a volume found by path, with `Nodes::moved` from before it was found.
type Kept = Option<(Arc<[u8]>, u64)>;

/// A name a change FSEvents saw is of, for a move: its folder's node, and its spellings
/// (`spellings`), FSEvents' first; None where the guest has no node for the folder.
type Named = Option<(u64, Vec<Vec<u8>>)>;

impl Nodes {
  /// The node of `st`, found at `path`: on a volume found by path, by the path while it holds a
  /// file of the node's kind, else by the file. Spelled otherwise, as in another case, which FAT
  /// may keep apart (Ж and ж, and ß and ss on each), only while its own path holds that file.
  fn find(&self, path: &[u8], st: &Stat) -> Found {
    if self.vols.get(&st.dev) == Some(&true)
      && let Some(id) = self.found_at(path, st)
    {
      let other = self.paths.get(&id).filter(|x| !same_name(x, path));
      return Some((id, other.cloned()));
    }

    self.numbered_as(st)
  }

  /// The node of `st` by its number. On a volume found by path, only while the file at the node's
  /// path has it: a number there passes to another file once its own is written again.
  fn numbered_as(&self, st: &Stat) -> Found {
    let id = self.keys.get(&(st.dev, st.ino)).copied()?;
    match self.vols.get(&st.dev) {
      Some(true) => Some((id, Some(self.paths.get(&id)?.clone()))),
      _ => Some((id, None)),
    }
  }

  /// The node at `path` in any spelling, if `st` is of its kind: the file there now is the
  /// node's. Of names folded alike, the one spelled so, else the one numbered so.
  fn found_at(&self, path: &[u8], st: &Stat) -> Option<u64> {
    let kind = |id: &u64| self.ids.get(id).is_some_and(|x| (x.dev, x.kind) == (st.dev, st.kind()));
    let found: Vec<u64> = self.at(&mac::fold(path)).into_iter().filter(kind).collect();
    if found.len() < 2 {
      return found.first().copied();
    }

    let spelled = |id: &&u64| self.paths.get(id).is_some_and(|x| same_name(x, path));
    let numbered = |id: &&u64| self.ids.get(id).is_some_and(|x| x.ino == st.ino);
    found.iter().find(spelled).or_else(|| found.iter().find(numbered)).or(found.first()).copied()
  }

  /// The nodes at a path folded to `key`.
  fn at(&self, key: &[u8]) -> Vec<u64> {
    let range = (key.to_vec(), 0)..=(key.to_vec(), u64::MAX);
    self.at.range(range).map(|x| x.1).collect()
  }

  /// Gives a node its path, or takes it with None; a node at the same name loses it, but a name a
  /// volume may keep apart, in another case.
  fn set_path(&mut self, id: u64, path: Option<Arc<[u8]>>) {
    if let Some(old) = self.paths.remove(&id) {
      self.at.remove(&(mac::fold(&old), id));
    }

    let Some(path) = path else { return };
    let key = mac::fold(&path);
    for other in self.at(&key) {
      if self.paths.get(&other).is_some_and(|x| same_name(x, &path)) {
        self.paths.remove(&other);
        self.at.remove(&(key.clone(), other));
      }
    }

    self.at.insert((key, id));
    self.paths.insert(id, path);
  }

  /// The node's file has the number of `st` now.
  fn numbered(&mut self, id: u64, st: &Stat) {
    let Some(x) = self.ids.get_mut(&id) else { return };
    let old = (x.dev, x.ino);
    (x.dev, x.ino) = (st.dev, st.ino);
    x.bare = None;
    if self.keys.get(&old) == Some(&id) {
      self.keys.remove(&old);
    }

    self.keys.insert((st.dev, st.ino), id);
  }

  /// The guest's `move_paths`, for paths found at `moved`: false, with nothing moved, after
  /// another move since, as a guest rename of a folder on the way may run meanwhile.
  fn move_paths_at(&mut self, moved: u64, moves: &[(&[u8], Option<&[u8]>)]) -> bool {
    if self.moved != moved {
      return false;
    }

    self.move_paths(moves, None);
    true
  }

  /// The paths of the nodes at `path` in any spelling.
  fn paths_at(&self, path: &[u8]) -> Vec<Arc<[u8]>> {
    let at = if self.at.is_empty() { Vec::new() } else { self.at(&mac::fold(path)) };
    at.iter().filter_map(|x| self.paths.get(x).cloned()).collect()
  }

  /// The node at `path` in any spelling and those under it lose their paths, but for those found
  /// since `since` and those at the `alive` paths; the path the node had, as spelled.
  fn gone(&mut self, path: &[u8], since: u64, alive: &[Arc<[u8]>]) -> Option<Arc<[u8]>> {
    let at: Vec<_> = self.paths_at(path).into_iter().filter(|x| !alive.contains(x)).collect();
    let kept = at.iter().find(|x| same_name(x, path)).or(at.first()).cloned();
    self.move_paths(&[(path, None)], Some((since, alive)));
    kept
  }

  /// The nodes at `from` but for the normalization (FAT keeps Ж and ж apart), and under it, move
  /// to its `to`; with None they lose their paths. A removal FSEvents `told` of takes them in any
  /// spelling, as the Mac's call did, but those found since and those under the `alive` paths.
  fn move_paths(&mut self, moves: &[(&[u8], Option<&[u8]>)], told: Option<(u64, &[Arc<[u8]>])>) {
    // None kept, as on APFS.
    if self.at.is_empty() {
      return;
    }

    let mut moved = Vec::new();
    for &(from, to) in moves {
      let key = mac::fold(from);
      let under = [&key[..], b"/"].concat();
      let below = self.at.range((under.clone(), 0)..).take_while(|x| x.0.starts_with(&under));
      let found: Vec<u64> = self.at(&key).into_iter().chain(below.map(|x| x.1)).collect();
      // The rest of a path after as many names as `from` has: spelled otherwise, those may be of
      // another length.
      let names = from.iter().filter(|&&x| x == b'/').count();
      for id in found {
        let (Some(p), Some(x)) = (self.paths.get(&id), self.ids.get(&id)) else { continue };
        let cut = p.iter().enumerate().filter(|x| *x.1 == b'/').nth(names).map_or(p.len(), |x| x.0);
        let take = match told {
          Some((since, alive)) => x.found <= since && !alive.iter().any(|x| x[..] == p[..cut]),
          None => same_name(&p[..cut], from),
        };

        if take {
          moved.push((id, to.map(|to| Arc::from([to, &p[cut..]].concat()))));
        }
      }
    }

    self.moved += 1;
    // All moved off first: an exchange puts each where the other was.
    for (id, _) in &moved {
      self.set_path(*id, None);
    }

    // Found at their new paths now, as by a lookup: a removal FSEvents told of before keeps them.
    self.finds += 1;
    for (id, path) in moved {
      if path.is_some() {
        self.set_path(id, path);
        if let Some(x) = self.ids.get_mut(&id) {
          x.found = self.finds;
        }
      }
    }
  }
}

/// A descriptor of a node's file: the guest's open file, or one opened for a request alone.
enum Fd {
  Open(Arc<Handle>),
  Own(OwnedFd),
}

impl AsRawFd for Fd {
  fn as_raw_fd(&self) -> RawFd {
    match self {
      Fd::Open(x) => x.fd.as_raw_fd(),
      Fd::Own(x) => x.as_raw_fd(),
    }
  }
}

struct Handle {
  fd: OwnedFd,
  /// Its volume's number.
  dev: i32,
  /// The node it is open for, whose class counts as it is now: stricter as the guest finds the
  /// file by a read-only name too.
  node: u64,
  /// On a volume found by path, the class of its own file and `moves` when found: the node's
  /// path may hold another file by now. Out of the share, as it was at the open.
  place: Mutex<(Class, u64)>,
}

/// A directory node's listing the guest reads, by a descriptor opened for it at offset 0: the
/// guest's opens of a directory reach the server as no request.
struct Dirlist {
  node: u64,
  fd: OwnedFd,
  list: Mutex<Listing>,
}

/// A directory's entries as the guest reads them, listed from the descriptor as it goes: those
/// from index `base` on, to the end if `done`.
#[derive(Default)]
struct Listing {
  base: usize,
  /// Each with the count of changes before it was listed.
  entries: Vec<(Entry, u64)>,
  done: bool,
  /// Where the descriptor is is unknown after an error: listed again from the start.
  lost: bool,
  /// The offset after the last entry replied.
  next: u64,
}

impl Listing {
  /// The next entries, those `keep` keeps, listed after `changes` changes.
  fn more(&mut self, fd: RawFd, changes: u64, keep: impl Fn(&[u8]) -> bool) -> Result<(), i32> {
    let mut new = Vec::new();
    let r = mac::list(fd, &mut new);
    let new = new.into_iter().filter(|(name, _)| keep(name));
    self.entries.extend(new.map(|x| (x, changes)));
    self.done = !matches!(r, Ok(true));
    self.lost = r.is_err();
    r.map(|_| ()).map_err(err)
  }
}

/// A request: its header and arguments, and the chain its data and reply go through.
struct Req<'a> {
  h: abi::InHeader,
  args: &'a [u8],
  mem: &'a Mem,
  chain: &'a Chain,
}

enum Out {
  /// No reply: FORGET, INTERRUPT.
  None,
  Bytes(Vec<u8>),
  /// The reply's body is in the chain already, this long: READ.
  Written(usize),
}

type Res = Result<Out, i32>;

fn reply<T: Pod>(x: &T) -> Res {
  Ok(Out::Bytes(abi::bytes(x).to_vec()))
}

fn os() -> i32 {
  mac::errno(&io::Error::last_os_error())
}

fn err(e: io::Error) -> i32 {
  mac::errno(&e)
}

impl Server {
  /// Serves `root`, of which `rules` tell what the guest may see and change.
  pub fn new(root: &Path, rules: Rules) -> io::Result<Server> {
    // Opened with no symlink on the way, as every node is.
    let path = CString::new(root.canonicalize()?.into_os_string().into_vec())?;
    // `open` gives Linux's errno, for the guest; errno is still macOS's.
    let fd =
      open(&path, libc::O_RDONLY | libc::O_DIRECTORY).map_err(|_| io::Error::last_os_error())?;
    // As the Mac spells it for a descriptor or an inode, as their paths are matched to it byte
    // for byte: `canonicalize` keeps `/System/Volumes/Data` where those give `/private/tmp`.
    let root = mac::fd_path(fd.as_raw_fd()).unwrap_or(path);
    let st = mac::fstat(fd.as_raw_fd())?;
    let place = rules.root();
    let (dev, ino) = (st.dev, st.ino);
    let probed = finds_no_path(&st, root.as_bytes());
    let by_path = probed == Some(true);
    let (refs, seen, told, bare, placed, found) = (1, None, true, None, 0, 0);
    let node =
      Node { dev, ino, kind: S_IFDIR, refs, seen, told, bare, place, placed, by_path, found };
    let mut nodes = Nodes {
      ids: HashMap::from([(abi::ROOT_ID, node)]),
      keys: HashMap::from([((dev, ino), abi::ROOT_ID)]),
      paths: HashMap::new(),
      at: BTreeSet::new(),
      moved: 0,
      finds: 0,
      vols: probed.map(|x| (dev, x)).into_iter().collect(),
      next: abi::ROOT_ID + 1,
      told: HashSet::new(),
    };

    if by_path {
      nodes.set_path(abi::ROOT_ID, Some(Arc::from(root.as_bytes())));
    }

    // SAFETY: a plain C struct, valid zeroed.
    let mut rl: libc::rlimit = unsafe { std::mem::zeroed() };
    // SAFETY: getrlimit fills one rlimit.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) } != 0 {
      return Err(io::Error::last_os_error());
    }

    Ok(Server {
      root,
      rules,
      nodes: Mutex::new(nodes),
      max_nodes: NODES,
      handles: Mutex::default(),
      max_handles: (rl.rlim_cur / 2) as usize,
      next_fh: AtomicU64::new(1),
      dirs: Mutex::new(HashMap::from([(abi::ROOT_ID, Arc::new(fd))])),
      dropped: AtomicU64::new(0),
      lists: Mutex::default(),
      no_opendir: AtomicBool::new(false),
      watched: AtomicBool::new(false),
      mac_changes: AtomicU64::new(0),
      changes: AtomicU64::new(0),
      moves: AtomicU64::new(0),
      ioctls: None,
      misses: Mutex::default(),
      locals: Mutex::default(),
      tell: OnceLock::new(),
    })
  }

  /// Answers these ioctls on their file; every other ioctl gets ENOTTY.
  pub fn answering(mut self, ioctls: Option<Ioctls>) -> Server {
    self.ioctls = ioctls;
    self
  }

  /// The folder shared, with no symlink on the way.
  pub fn root(&self) -> &CStr {
    &self.root
  }

  /// FSEvents reports the Mac's changes to the guest from now on: it may cache for long.
  pub fn watched(&self) {
    self.watched.store(true, Ordering::Relaxed);
  }

  /// Sends the notifications of the guest's own changes through `f`.
  pub fn telling(&self, f: Tell) {
    let _ = self.tell.set(f);
  }

  fn tell(&self, notes: Vec<Vec<u8>>) {
    if let Some(f) = self.tell.get()
      && !notes.is_empty()
    {
      f(notes);
    }
  }

  fn ttl(&self) -> Duration {
    if self.watched.load(Ordering::Relaxed) { TTL } else { UNWATCHED_TTL }
  }

  /// The notifications for a batch of changes FSEvents saw, each as `change` tells, in order: a
  /// file's two events of a rename, its old path then its new, are one move, as inotify hears of
  /// one in the guest, by which file watchers follow a save.
  pub fn changed(&self, events: &[Event]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(e) = events.get(at) {
      match events.get(at + 1).filter(|x| self.renamed_to(e, x)) {
        Some(to) => {
          out.extend(self.moved(e, to));
          at += 2;
        }
        None => {
          out.extend(self.change(e, false).0);
          at += 1;
        }
      }
    }

    out
  }

  /// `changed` for one event, of a file with no number.
  #[cfg(test)]
  fn changed_at(&self, path: &[u8], flags: u32) -> Vec<Vec<u8>> {
    self.changed(&[Event { path: path.to_vec(), flags, file: None }])
  }

  /// Whether FSEvents' `a` and `b` are a rename's two events: one file's, each renamed, at `b`'s
  /// path and gone from `a`'s but in another case (not a hard link, as pnpm makes after a save),
  /// both paths ones the guest may see. Else each is told alone, as made or removed.
  fn renamed_to(&self, a: &Event, b: &Event) -> bool {
    let seen = |x: &Event| {
      let path = x.path.strip_suffix(b"/").unwrap_or(&x.path);
      let rel = self.rel(path);
      rel.is_some_and(|x| !x.is_empty() && self.rules.path(x).class != Class::Hidden)
    };

    a.file.is_some()
      && a.file == b.file
      && a.flags & b.flags & RENAMED != 0
      && (a.flags | b.flags) & LOST == 0
      && a.path != b.path
      && seen(a)
      && seen(b)
      && lstat(&b.path).is_some_and(|st| Some(st.ino) == b.file)
      && lstat(&a.path)
        .is_none_or(|st| Some(st.ino) != a.file || mac::fold(&a.path) == mac::fold(&b.path))
  }

  /// The notifications for a file FSEvents saw renamed from `a`'s path to `b`'s: as for each
  /// alone (`change`), but the two names one move (NOTIFY_MOVE), their other spellings dropped
  /// with nothing told.
  fn moved(&self, a: &Event, b: &Event) -> Vec<Vec<u8>> {
    let (mut out, from) = self.change(a, true);
    let (more, to) = self.change(b, true);
    out.extend(more);
    if from.is_none() && to.is_none() {
      return out;
    }

    for (parent, names) in from.iter().chain(&to) {
      for name in &names[1..] {
        out.push(inval_entry(*parent, name, abi::INVAL_QUIET));
      }
    }

    // A folder the guest has no node for has nothing cached, nor watchers.
    fn first(x: &Named) -> (u64, &[u8]) {
      x.as_ref().map_or((0, &[]), |(parent, names)| (*parent, &names[0]))
    }

    let ((old_parent, old), (new_parent, new)) = (first(&from), first(&to));
    let child = lstat(&b.path).and_then(|st| self.known(&b.path, &st)).unwrap_or(0);
    let flags = if b.flags & IS_DIR != 0 { abi::INVAL_DIR } else { 0 };
    let x = abi::NotifyMoveOut {
      old_parent,
      new_parent,
      child,
      old_namelen: old.len() as u32,
      new_namelen: new.len() as u32,
      flags,
      padding: 0,
    };

    out.push(note(abi::NOTIFY_MOVE, &[abi::bytes(&x), old, &[0], new, &[0]]));
    out
  }

  /// The notifications for a change FSEvents saw: the guest drops what it cached of the file and
  /// of its name, and inotify hears of it; only for what it knows. For a move, the name's folder
  /// node and spellings in place of its notes.
  fn change(&self, e: &Event, moving: bool) -> (Vec<Vec<u8>>, Named) {
    let (path, flags) = (&e.path[..], e.flags);
    // Counted before the guest hears of it: attributes found before are old then.
    self.mac_changes.fetch_add(1, Ordering::SeqCst);
    self.changes.fetch_add(1, Ordering::SeqCst);
    // A file moved, or a folder with what is in it: the files the guest has open are found again
    // before they change anything, maybe now where they are read-only or hidden.
    if flags & (LOST | MOVED) != 0 {
      self.moves.fetch_add(1, Ordering::SeqCst);
    }

    // A directory moved, maybe out of the share, or its permissions changed: a descriptor kept
    // for lookups in it, or in one under it, would still lead there as before. The others are
    // opened again as needed.
    if flags & LOST != 0 || (flags & IS_DIR != 0 && flags & (MOVED | META) != 0) {
      self.drop_dirs();
    }

    if flags & LOST != 0 {
      return (vec![inc_epoch()], None);
    }

    let path = path.strip_suffix(b"/").unwrap_or(path);
    let Some((dir, name)) = split(path) else { return (Vec::new(), None) };
    if name.is_empty() || path == self.root.as_bytes() {
      return (Vec::new(), None);
    }

    // Nothing of what the guest can't see, not even that it changed. But a folder it knows that
    // moved to a hidden name drops its listing, which the guest would list again from its cache:
    // listed by the server, it is ESTALE.
    match path.strip_prefix(self.root.as_bytes()) {
      Some(rel) if rel.starts_with(b"/") && self.rules.path(rel).class != Class::Hidden => {}
      Some(rel) if rel.starts_with(b"/") && flags & MOVED != 0 => {
        let st = lstat(path).filter(|x| x.is_dir());
        let known = st.and_then(|x| self.known(path, &x));
        return (known.map(|x| inval_inode(x, 0)).into_iter().collect(), None);
      }
      _ => return (Vec::new(), None),
    }

    // For inotify's IN_ISDIR: the guest has no inode for a name made or removed.
    let is_dir = if flags & IS_DIR != 0 { abi::INVAL_DIR } else { 0 };
    let parent = lstat(dir).and_then(|st| self.known(dir, &st));
    let since = self.nodes.lock().unwrap().finds;
    let mut out = Vec::new();
    let named = |names: Vec<Vec<u8>>| if moving { parent.map(|x| (x, names)) } else { None };
    let Some(st) = lstat(path) else {
      // On a volume found by path, a node whose name is gone is gone too: a file made there later
      // is another. One under a folder moved away leads nowhere, or to another file.
      // One folded alike whose own path still holds a file stays, as FAT's `Ж` beside `ж` (M2).
      let at = self.nodes.lock().unwrap().paths_at(path);
      let alive: Vec<_> = at.into_iter().filter(|x| lstat(x).is_some()).collect();
      let kept = self.nodes.lock().unwrap().gone(path, since, &alive);

      // By the name as the guest knows it too, which FSEvents spells as the call did.
      let mut names = spellings(name);
      for x in kept.as_ref().and_then(|x| split(x)).map(|x| spellings(x.1)).unwrap_or_default() {
        if !names.contains(&x) {
          names.push(x);
        }
      }

      if !moving && let Some(parent) = parent {
        out.extend(names.iter().map(|x| deleted(parent, x, is_dir)));
      }

      return (out, named(names));
    };

    // Of a file no longer at the path, saved over or removed, with another there now: that one's
    // own event tells of it. On a volume found by path the node is the path's already.
    if let Some(file) = e.file
      && file != st.ino
      && flags & MOVED != 0
      && self.nodes.lock().unwrap().vols.get(&st.dev) != Some(&true)
    {
      // Its removal is news but where the guest made the file there itself (IGNORE_SELF).
      let made = self.known(path, &st).is_some();
      let place = self.rules.path(&path[self.root.as_bytes().len()..]);
      out.extend(self.replaced(file, &st, place).map(|x| inval_inode(x, 0)));
      let names = spellings(name);
      if flags & REMOVED != 0
        && !made
        && !moving
        && let Some(parent) = parent
      {
        out.extend(names.iter().map(|x| deleted(parent, x, is_dir)));
      }

      return (out, named(names));
    }

    let known = self.known(path, &st);
    if let Some(ino) = known {
      self.dressed(ino);
      // Contents dropped too, or only the attributes. A folder's contents are its listing, which
      // the guest keeps across opens: dropped when it moved or its mode changed, as each may
      // take it away from the guest.
      let off = match st.is_dir() {
        false if flags & (DATA | NAME) != 0 => 0,
        true if flags & (MOVED | META) != 0 => 0,
        _ => -1,
      };

      out.push(inval_inode(ino, off));
    }

    let names = spellings(name);
    let Some(parent) = parent else { return (out, None) };
    out.extend(self.found(parent, name, &names));
    if moving {
      return (out, Some((parent, names)));
    }

    // FSEvents keeps a file's Created flag on its later events: a name is news once, as the
    // guest may have looked it up first, unless it was moved or is a hard link's.
    if flags & MOVED != 0
      || (flags & CREATED != 0 && (self.untold(path, &st) || (!st.is_dir() && st.nlink > 1)))
    {
      out.extend(names.iter().map(|x| inval_entry(parent, x, is_dir)));
    }

    // A known file's modification reaches its directory's watchers through its inode.
    if flags & DATA != 0 && known.is_none() && !st.is_dir() {
      out.extend(names.iter().map(|x| inval_entry(parent, x, abi::INVAL_MODIFIED)));
    }

    (out, None)
  }

  /// The node of the file numbered `file`, saved over on the Mac or made anew, as `st` at `place`:
  /// a single-file bind mount holds it, so it takes the new file, as on Docker Desktop, if both are
  /// regular, the new has no node and the old is gone and not open (an inode caches one's pages).
  fn replaced(&self, file: u64, st: &Stat, place: Place) -> Option<u64> {
    let id = self.nodes.lock().unwrap().keys.get(&(st.dev, file)).copied()?;
    let gone = matches!(mac::path(st.dev, file), Err(e) if e.raw_os_error() == Some(libc::ENOENT));
    // Under the lock an open's handle, added before it checks the node's file, waits for.
    let mut n = self.nodes.lock().unwrap();
    let node = n.ids.get(&id)?;
    let follow = gone
      && (node.dev, node.ino, node.kind) == (st.dev, file, S_IFREG)
      && st.kind() == S_IFREG
      && !n.keys.contains_key(&(st.dev, st.ino))
      && !self.handles.lock().unwrap().values().any(|x| x.node == id);
    if follow {
      n.numbered(id, st);
      // Its attributes are told anew at its next open, its pages dropped; its class is the
      // path's, never the old file's, a hard link's too, which `place_file` keeps.
      let x = n.ids.get_mut(&id)?;
      x.seen = None;
      (x.place, x.placed) = (place, self.moves.load(Ordering::SeqCst));
    }

    Some(id)
  }

  /// Serves one request; returns how many bytes of reply it wrote into the chain.
  pub fn serve(&self, mem: &Mem, chain: &Chain) -> u32 {
    self.serve_on(mem, chain, false)
  }

  /// Serves one request on a vCPU's thread, which must not wait long: a file still in iCloud
  /// is sent back to the guest for a request queue instead (VIRTIO_FS_SYNC_AGAIN).
  pub fn serve_vcpu(&self, mem: &Mem, chain: &Chain) -> u32 {
    self.serve_on(mem, chain, true)
  }

  fn serve_on(&self, mem: &Mem, chain: &Chain, vcpu: bool) -> u32 {
    let mut hdr = [0u8; size_of::<abi::InHeader>()];
    if chain.read_at(mem, 0, &mut hdr).ok() != Some(hdr.len()) {
      return 0;
    }

    let h: abi::InHeader = abi::read(&hdr).unwrap_or_default();
    // A WRITE's data goes from guest memory straight to the file; read only its arguments.
    let rest = chain.read_len().saturating_sub(hdr.len());
    let len = match h.opcode {
      abi::WRITE => size_of::<abi::WriteIn>(),
      _ => rest.min(256 * 1024),
    };

    let mut args = vec![0u8; len];
    if chain.read_at(mem, hdr.len(), &mut args).ok() != Some(len) {
      return self.send(mem, chain, &h, Err(EIO));
    }

    let req = Req { h, args: &args, mem, chain };
    let out = match self.handle(&req) {
      Err(EDEADLK) if vcpu => Err(SYNC_AGAIN),
      x => x,
    };

    // Counted once done, before the guest hears: FSEvents doesn't tell of the guest's changes.
    if changes(&h, &args) {
      self.changes.fetch_add(1, Ordering::SeqCst);
    }

    self.send(mem, chain, &h, out)
  }

  fn send(&self, mem: &Mem, chain: &Chain, h: &abi::InHeader, out: Res) -> u32 {
    let hdr_len = size_of::<abi::OutHeader>();
    let (error, len) = match out {
      Ok(Out::None) => return 0,
      Ok(Out::Bytes(b)) if hdr_len + b.len() <= chain.write_len() => {
        match chain.write_at(mem, hdr_len, &b) {
          Ok(_) => (0, b.len()),
          Err(_) => (-EIO, 0),
        }
      }
      Ok(Out::Bytes(_)) => (-EIO, 0),
      Ok(Out::Written(n)) => (0, n),
      Err(e) => (-e, 0),
    };

    let oh = abi::OutHeader { len: (hdr_len + len) as u32, error, unique: h.unique };
    // A chain with no room for the header gets what fits: the guest reads no reply from it.
    match chain.write_at(mem, 0, abi::bytes(&oh)) {
      Ok(n) if n == hdr_len => oh.len,
      Ok(n) => n as u32,
      Err(_) => 0,
    }
  }

  fn handle(&self, r: &Req) -> Res {
    let id = r.h.nodeid;

    match r.h.opcode {
      abi::INIT => self.init(r),
      abi::DESTROY => Ok(Out::Bytes(Vec::new())),
      abi::LOOKUP => {
        let (name, _) = name(r.args, 0)?;
        self.lookup(id, name)
      }
      abi::FORGET => {
        let x: abi::ForgetIn = arg(r.args, 0)?;
        self.forget(id, x.nlookup);
        Ok(Out::None)
      }
      abi::BATCH_FORGET => {
        let x: abi::BatchForgetIn = arg(r.args, 0)?;
        let at = size_of::<abi::BatchForgetIn>();
        for i in 0..x.count as usize {
          let f: abi::ForgetOne = arg(r.args, at + i * size_of::<abi::ForgetOne>())?;
          self.forget(f.nodeid, f.nlookup);
        }

        Ok(Out::None)
      }
      abi::INTERRUPT => Ok(Out::None),
      abi::GETATTR => {
        let x: abi::GetattrIn = arg(r.args, 0)?;
        let st = match x.getattr_flags & abi::GETATTR_FH {
          0 => self.stat(id)?,
          _ => {
            let h = self.handle_fd(x.fh)?;
            self.open_for_reading(&h)?;
            mac::fstat(h.fd.as_raw_fd()).map_err(err)?
          }
        };

        self.attr_out(id, &st)
      }
      abi::SETATTR => {
        self.writable(id)?;
        let out = self.setattr(r)?;
        // A folder's mode may take away the permission to search it, which a descriptor kept
        // for lookups in a folder under it would skip.
        let x: abi::SetattrIn = arg(r.args, 0)?;
        if x.valid & abi::FATTR_MODE != 0 && self.node(id)?.kind == S_IFDIR {
          self.drop_dirs();
        }

        Ok(out)
      }
      abi::READLINK => {
        let (dir, name) = self.parent_of(id)?;
        let mut buf = vec![0u8; libc::PATH_MAX as usize];
        // SAFETY: readlinkat writes at most the buffer's size.
        let n = unsafe {
          libc::readlinkat(dir.as_raw_fd(), name.as_ptr(), buf.as_mut_ptr().cast(), buf.len())
        };
        if n < 0 {
          return Err(os());
        }

        buf.truncate(n as usize);
        Ok(Out::Bytes(buf))
      }
      abi::SYMLINK => {
        let (name, at) = name(r.args, 0)?;
        let (target, _) = cstr(r.args, at)?;
        self.may_make(id, name, false)?;

        let dir = self.dir(id)?;
        // SAFETY: both strings are NUL-terminated.
        if unsafe { libc::symlinkat(target.as_ptr(), dir.as_raw_fd(), name.as_ptr()) } != 0 {
          return Err(os());
        }

        self.entry_at(id, &dir, name, true)
      }
      abi::MKNOD => {
        let x: abi::MknodIn = arg(r.args, 0)?;
        let (name, _) = name(r.args, size_of::<abi::MknodIn>())?;
        self.may_make(id, name, false)?;

        let dir = self.dir(id)?;
        mknod(dir.as_raw_fd(), name, x.mode)?;
        self.entry_at(id, &dir, name, true)
      }
      abi::MKDIR => {
        let x: abi::MkdirIn = arg(r.args, 0)?;
        let (name, _) = name(r.args, size_of::<abi::MkdirIn>())?;
        self.may_make(id, name, false)?;

        let dir = self.dir(id)?;
        let mode = (x.mode & 0o7777) as u16;
        // SAFETY: a NUL-terminated name in an open directory.
        if unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), mode) } != 0 {
          return Err(os());
        }

        // SAFETY: as for mkdirat. The mode as the guest asks, as in CREATE.
        unsafe { libc::fchmodat(dir.as_raw_fd(), name.as_ptr(), mode, libc::AT_SYMLINK_NOFOLLOW) };
        self.entry_at(id, &dir, name, true)
      }
      abi::UNLINK | abi::RMDIR => {
        let (asked, _) = name(r.args, 0)?;
        let flag = if r.h.opcode == abi::RMDIR { libc::AT_REMOVEDIR } else { 0 };
        let dir = self.dir(id)?;
        let name = self.may_remove(id, &dir, asked)?;
        // SAFETY: as for MKDIR.
        if unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), flag) } != 0 {
          return Err(os());
        }

        self.removed(id, &name);
        self.tell(unaliased(id, &name, asked));
        Ok(Out::Bytes(Vec::new()))
      }
      abi::RENAME => {
        let x: abi::RenameIn = arg(r.args, 0)?;
        self.rename(id, x.newdir, 0, r.args, size_of::<abi::RenameIn>())
      }
      abi::RENAME2 => {
        let x: abi::Rename2In = arg(r.args, 0)?;
        self.rename(id, x.newdir, x.flags, r.args, size_of::<abi::Rename2In>())
      }
      abi::LINK => {
        let x: abi::LinkIn = arg(r.args, 0)?;
        let (name, _) = name(r.args, size_of::<abi::LinkIn>())?;
        // A second name for a read-only file would be one by which it can be changed.
        self.writable(x.oldnodeid)?;
        self.may_make(id, name, false)?;

        let (from, old) = self.parent_of(x.oldnodeid)?;
        let dir = self.dir(id)?;
        // SAFETY: NUL-terminated names in open directories.
        if unsafe {
          libc::linkat(from.as_raw_fd(), old.as_ptr(), dir.as_raw_fd(), name.as_ptr(), 0)
        } != 0
        {
          return Err(os());
        }

        self.entry_at(id, &dir, name, true)
      }
      abi::OPEN => {
        let x: abi::OpenIn = arg(r.args, 0)?;
        self.open(id, x.flags, x.open_flags)
      }
      abi::CREATE => self.create(r),
      abi::READ => self.read(r),
      abi::WRITE => self.write(r),
      abi::STATFS => {
        let dir = self.dir(abi::ROOT_ID)?;
        // SAFETY: a plain C struct, valid zeroed.
        let mut s: libc::statfs = unsafe { std::mem::zeroed() };
        // SAFETY: fstatfs fills one statfs.
        if unsafe { libc::fstatfs(dir.as_raw_fd(), &mut s) } != 0 {
          return Err(os());
        }

        let st = abi::Kstatfs {
          blocks: s.f_blocks,
          bfree: s.f_bfree,
          bavail: s.f_bavail,
          files: s.f_files,
          ffree: s.f_ffree,
          bsize: s.f_bsize,
          namelen: 255,
          frsize: s.f_bsize,
          ..Default::default()
        };
        reply(&abi::StatfsOut { st })
      }
      // Writes reach the file at once, so a close has nothing to flush: ENOSYS, and the guest
      // sends no more FLUSHes.
      abi::FLUSH => Err(ENOSYS),
      abi::SYNCFS => {
        let dir = self.dir(id)?;
        // SAFETY: an open directory on the volume; the flag waits for the writes to end.
        if unsafe { fsync_volume_np(dir.as_raw_fd(), SYNC_VOLUME_WAIT) } != 0 {
          return Err(os());
        }

        Ok(Out::Bytes(Vec::new()))
      }
      abi::RELEASE | abi::RELEASEDIR => {
        let x: abi::ReleaseIn = arg(r.args, 0)?;
        let h = self.handles.lock().unwrap().remove(&x.fh);
        // Not O_RDONLY.
        match h {
          Some(h) if x.flags & 3 != 0 && self.local(&h) => close_later(h),
          h => drop(h),
        }

        Ok(Out::Bytes(Vec::new()))
      }
      abi::FSYNC | abi::FSYNCDIR => {
        let x: abi::FsyncIn = arg(r.args, 0)?;
        // A directory's by its node: the guest opens none here.
        let (h, dir);
        let fd = match r.h.opcode {
          abi::FSYNCDIR => {
            dir = self.dir(id)?;
            dir.as_raw_fd()
          }
          _ => {
            h = self.handle_fd(x.fh)?;
            h.fd.as_raw_fd()
          }
        };

        // A barrier, as the data disk's flush: earlier writes reach the disk first.
        // SAFETY: fcntl and fsync on an open file.
        let ok = unsafe { libc::fcntl(fd, libc::F_BARRIERFSYNC) == 0 || libc::fsync(fd) == 0 };
        if !ok {
          return Err(os());
        }

        Ok(Out::Bytes(Vec::new()))
      }
      abi::OPENDIR => {
        // While FSEvents tells the guest of changes, which drop its listings, it keeps each across
        // opens: told ENOSYS once, it sends no OPENDIR or RELEASEDIR, two round trips a directory
        // (12 µs on an M2), keeps them (its default) and asks READDIR by the node.
        let watched = self.watched.load(Ordering::Relaxed);
        if watched && self.no_opendir.load(Ordering::Relaxed) {
          return Err(ENOSYS);
        }

        // Else opened as a check, and listed by its node all the same.
        self.open_node(id, libc::O_RDONLY | libc::O_DIRECTORY)?;
        let keep = if watched { abi::FOPEN_KEEP_CACHE } else { 0 };
        let open_flags = abi::FOPEN_CACHE_DIR | keep;
        reply(&abi::OpenOut { fh: 0, open_flags, ..Default::default() })
      }
      abi::READDIR => self.readdir(r, false),
      abi::READDIRPLUS => self.readdir(r, true),
      abi::ACCESS => {
        let x: abi::AccessIn = arg(r.args, 0)?;
        // W_OK, as on a read-only mount.
        if x.mask & 2 != 0 {
          self.writable(id)?;
        }

        let (dir, name) = self.parent_of(id)?;
        // SAFETY: a NUL-terminated name in an open directory; the mask's bits are the same on
        // both systems.
        if unsafe {
          libc::faccessat(dir.as_raw_fd(), name.as_ptr(), x.mask as i32, libc::AT_SYMLINK_NOFOLLOW)
        } != 0
        {
          return Err(os());
        }

        Ok(Out::Bytes(Vec::new()))
      }
      abi::GETXATTR => {
        let x: abi::GetxattrIn = arg(r.args, 0)?;
        let (name, _) = cstr(r.args, size_of::<abi::GetxattrIn>())?;
        if hidden(name.to_bytes()) {
          return Err(ENODATA);
        }

        // Linux asks for it at a file's first write since its attributes were last fetched, to
        // drop it: found missing on the Mac in 7.5 µs (M2), once for each file `npm ci` writes.
        // Known while FSEvents tells of the Mac's changes, and none was lost or moved a file since.
        let bare = self.node(id)?.bare;
        if name == CAPABILITY
          && bare == Some(self.moves.load(Ordering::SeqCst))
          && self.watched.load(Ordering::Relaxed)
        {
          return Err(ENODATA);
        }

        self.xattr_get(id, Some(name), x.size)
      }
      abi::LISTXATTR => {
        let x: abi::GetxattrIn = arg(r.args, 0)?;
        self.xattr_get(id, None, x.size)
      }
      abi::SETXATTR => self.setxattr(r),
      abi::REMOVEXATTR => {
        let (name, _) = cstr(r.args, 0)?;
        if hidden(name.to_bytes()) {
          return Err(EPERM);
        }

        self.writable(id)?;
        let done = |r: i32| if r == 0 { Ok(Out::Bytes(Vec::new())) } else { Err(os()) };
        self.on_file(
          id,
          true,
          // SAFETY: NUL-terminated strings.
          |fd| done(unsafe { libc::fremovexattr(fd, name.as_ptr(), 0) }),
          // SAFETY: as for a descriptor.
          |file| {
            done(unsafe { libc::removexattr(file.as_ptr(), name.as_ptr(), libc::XATTR_NOFOLLOW) })
          },
        )
      }
      abi::COPY_FILE_RANGE | abi::COPY_FILE_RANGE_64 => {
        let x: abi::CopyFileRangeIn = arg(r.args, 0)?;
        let n = self.copy(&x)?;
        match r.h.opcode {
          abi::COPY_FILE_RANGE => reply(&abi::WriteOut { size: n as u32, padding: 0 }),
          _ => reply(&abi::CopyFileRangeOut { bytes_copied: n }),
        }
      }
      abi::LSEEK => {
        let x: abi::LseekIn = arg(r.args, 0)?;
        // Linux's SEEK_DATA and SEEK_HOLE are 3 and 4, macOS's 4 and 3.
        let whence = match x.whence {
          3 => libc::SEEK_DATA,
          4 => libc::SEEK_HOLE,
          w => w as i32,
        };

        let h = self.handle_fd(x.fh)?;
        self.open_for_reading(&h)?;
        // SAFETY: lseek on an open file.
        let at = unsafe { libc::lseek(h.fd.as_raw_fd(), x.offset as i64, whence) };
        if at < 0 {
          return Err(os());
        }

        reply(&abi::LseekOut { offset: at as u64 })
      }
      abi::IOCTL => {
        let x: abi::IoctlIn = arg(r.args, 0)?;
        let n = self.node(id)?;
        let ioctls = self.ioctls.as_ref().filter(|i| i.file == (n.dev, n.ino));
        let data = ioctls.and_then(|i| i.answers.iter().find(|a| a.0 == x.cmd)).map(|a| &a.1);
        match data {
          Some(data) if data.len() <= x.out_size as usize => {
            Ok(Out::Bytes([abi::bytes(&abi::IoctlOut::default()), data].concat()))
          }
          _ => Err(ENOTTY),
        }
      }
      _ => Err(ENOSYS),
    }
  }

  fn init(&self, r: &Req) -> Res {
    let x: abi::InitIn = arg(r.args, 0)?;
    let mut out = abi::InitOut {
      major: abi::KERNEL_VERSION,
      minor: abi::KERNEL_MINOR_VERSION,
      ..Default::default()
    };
    if x.major != abi::KERNEL_VERSION {
      return reply(&out);
    }

    let offered = x.flags as u64 | ((x.flags2 as u64) << 32);
    // Not WRITEBACK_CACHE: the guest would then trust its own size and mtime over the Mac's.
    // Not the lock flags: the driver never interrupts a lock that waits.
    let want = abi::ASYNC_READ
      | abi::ATOMIC_O_TRUNC
      | abi::AUTO_INVAL_DATA
      | abi::DO_READDIRPLUS
      | abi::READDIRPLUS_AUTO
      | abi::ASYNC_DIO
      | abi::PARALLEL_DIROPS
      | abi::MAX_PAGES
      | abi::CACHE_SYMLINKS
      | abi::SUBMOUNTS
      | abi::HANDLE_KILLPRIV_V2
      | abi::BIG_WRITES
      | abi::INIT_EXT;
    let flags = offered & want;
    // The kernel's to offer, not ours to agree to.
    self.no_opendir.store(offered & abi::NO_OPENDIR_SUPPORT != 0, Ordering::Relaxed);
    out.max_readahead = x.max_readahead;
    out.flags = flags as u32;
    out.flags2 = (flags >> 32) as u32;
    out.max_background = 256;
    out.congestion_threshold = 192;
    out.max_write = MAX_IO;
    out.time_gran = 1;
    out.max_pages = (MAX_IO / 4096) as u16;
    reply(&out)
  }

  // MARK: Nodes

  fn node(&self, id: u64) -> Result<Node, i32> {
    self.nodes.lock().unwrap().ids.get(&id).copied().ok_or(ESTALE)
  }

  /// `st` if it is the node's file: a path can lead elsewhere once renamed. On a volume found by
  /// path, the file at the node's path of its kind: exFAT and FAT number a file by its first
  /// cluster, anew once emptied or rewritten, so no number tells a file saved over from one edited.
  fn same(&self, id: u64, st: Stat) -> Result<Stat, i32> {
    let n = self.node(id)?;
    if (st.dev, st.ino) == (n.dev, n.ino) {
      return Ok(st);
    }

    if !n.by_path || (st.dev, st.kind()) != (n.dev, n.kind) {
      return Err(ESTALE);
    }

    self.nodes.lock().unwrap().numbered(id, &st);
    Ok(st)
  }

  /// The guest looked `st` up once more, at `place`, and on a volume found by path at the path
  /// with `Nodes::moved` as it was found: its node, made on the first lookup. A file found by two
  /// paths, as a hard link, keeps the stricter class of the two. EAGAIN for a path moved since.
  fn add(&self, st: &Stat, place: Place, path: Kept) -> Result<u64, i32> {
    // A node at the name in another case, numbered so, is the file's only where its own path
    // holds no other: FAT keeps Ж and ж apart, and a cluster freed by one may number the other.
    let other = path.as_ref().and_then(|(p, _)| {
      let n = self.nodes.lock().unwrap();
      n.paths.get(&n.found_at(p, st)?).filter(|x| !same_name(x, p)).cloned()
    });
    let apart =
      other.is_some_and(|x| lstat(&x).is_some_and(|x| (x.dev, x.ino) != (st.dev, st.ino)));

    let mut n = self.nodes.lock().unwrap();
    if path.as_ref().is_some_and(|x| x.1 != n.moved) {
      return Err(EAGAIN);
    }

    let path = path.map(|x| x.0);
    let found = match &path {
      // In another case, which the volume may tell from this one (FAT folds only Latin's), the
      // same file only by its number. Each of the Mac's volumes takes either normalization.
      Some(p) => n.found_at(p, st).filter(|id| {
        let x = n.paths.get(id).is_some_and(|x| same_name(x, p));
        x || !apart && n.ids.get(id).is_some_and(|x| (x.dev, x.ino) == (st.dev, st.ino))
      }),
      None => n.keys.get(&(st.dev, st.ino)).copied(),
    };

    let finds = n.finds + path.is_some() as u64;
    n.finds = finds;
    if let Some(id) = found
      && let Some(x) = n.ids.get_mut(&id)
    {
      let renumbered = (x.dev, x.ino) != (st.dev, st.ino);
      x.refs += 1;
      x.kind = st.kind();
      x.seen = Some((st.mtime, st.size));
      x.found = finds;
      if place.class > x.place.class {
        x.place = place;
      }

      if renumbered {
        n.numbered(id, st);
      }

      // In another spelling, as the Mac renamed it in another case: it and what is under it take
      // the one the volume keeps now.
      if let Some(p) = path
        && let Some(old) = n.paths.get(&id).filter(|x| x[..] != p[..]).cloned()
      {
        n.move_paths(&[(&old, Some(&p))], None);
      }

      return Ok(id);
    }

    if n.ids.len() >= self.max_nodes {
      return Err(ENOMEM);
    }

    let id = n.next;
    n.next += 1;
    let seen = Some((st.mtime, st.size));
    let told = n.told.remove(&(st.dev, st.ino));
    // Found again before the first change through a file it opens: a move may come between.
    let (dev, ino, kind, by_path) = (st.dev, st.ino, st.kind(), path.is_some());
    let node = Node {
      dev,
      ino,
      kind,
      refs: 1,
      seen,
      told,
      bare: None,
      place,
      placed: 0,
      by_path,
      found: finds,
    };
    n.ids.insert(id, node);
    // A file of another kind at a node's path, as a folder made where a file was, takes the path.
    n.set_path(id, path);
    n.keys.insert((st.dev, st.ino), id);
    Ok(id)
  }

  fn forget(&self, id: u64, count: u64) {
    if id == abi::ROOT_ID {
      return;
    }

    let mut n = self.nodes.lock().unwrap();
    let Some(x) = n.ids.get_mut(&id) else { return };
    x.refs = x.refs.saturating_sub(count);
    if x.refs > 0 {
      return;
    }

    let key = (x.dev, x.ino);
    n.ids.remove(&id);
    n.set_path(id, None);
    if n.keys.get(&key) == Some(&id) {
      n.keys.remove(&key);
    }

    drop(n);
    self.dirs.lock().unwrap().remove(&id);
    self.lists.lock().unwrap().retain(|x| x.node != id);
  }

  /// A path to the node's file now; ESTALE once it is gone, from the share too.
  fn path(&self, id: u64) -> Result<CString, i32> {
    Ok(self.located(id)?.0)
  }

  /// `path`, and `moves` from before it was found: what a class found by it is as new as.
  fn located(&self, id: u64) -> Result<(CString, u64), i32> {
    let moves = self.moves.load(Ordering::SeqCst);
    if id == abi::ROOT_ID {
      return Ok((self.root.clone(), moves));
    }

    let n = self.node(id)?;
    let path = match n.by_path {
      // Where the guest found it and moved it: a file the Mac moved or removed is gone.
      true => {
        let path = self.nodes.lock().unwrap().paths.get(&id).cloned().ok_or(ESTALE)?;
        CString::new(path.to_vec()).map_err(|_| EINVAL)?
      }
      false => mac::path(n.dev, n.ino).map_err(|e| match err(e) {
        ENOENT => ESTALE,
        x => x,
      })?,
    };
    // Moved out of the share on the Mac, it is no longer the guest's.
    let rel = self.rel(path.as_bytes()).ok_or(ESTALE)?;

    // A directory has one path, which gives its class: moved on the Mac to a hidden name, it is
    // gone too. A file's path is one of its names, maybe a hard link's the guest may not see.
    if n.kind == S_IFDIR {
      self.place_at(id, rel, moves)?;
    }

    Ok((path, moves))
  }

  /// `path` under the share, if it is there.
  fn rel<'a>(&self, path: &'a [u8]) -> Option<&'a [u8]> {
    let root = self.root.as_bytes();
    match path.strip_prefix(root) {
      Some(rest) if rest.is_empty() || rest[0] == b'/' || root == b"/" => Some(rest),
      _ => None,
    }
  }

  /// The node takes the class of `rel`, its path under the share at `moves`; ESTALE where
  /// hidden, and hidden for the files the guest has open too. A class found by a newer path
  /// stays: a request may find a path, then a move be told, before it gets here.
  fn place_at(&self, id: u64, rel: &[u8], moves: u64) -> Result<(), i32> {
    let place = self.rules.path(rel);
    if let Some(x) = self.nodes.lock().unwrap().ids.get_mut(&id)
      && x.placed <= moves
    {
      x.place = place;
      x.placed = moves;
    }

    match place.class {
      Class::Hidden => Err(ESTALE),
      _ => Ok(()),
    }
  }

  /// A file with one name, `st` at `path` (found at `moves`), takes the class of where it is
  /// now, as a directory does in `path`. A hard link keeps the strictest the guest found it by.
  fn place_file(&self, id: u64, path: &CStr, st: &Stat, moves: u64) -> Result<(), i32> {
    if st.is_dir() || st.nlink != 1 || id == abi::ROOT_ID {
      return Ok(());
    }

    let root = self.root.as_bytes();
    match path.to_bytes().strip_prefix(root) {
      Some(rel) => self.place_at(id, rel, moves),
      None => Err(ESTALE),
    }
  }

  /// Whether `fd` is the node's file.
  fn check(&self, id: u64, fd: RawFd) -> Result<Stat, i32> {
    self.same(id, mac::fstat(fd).map_err(err)?)
  }

  /// The node's file opened, with `flags`: a regular file or a directory, never a FIFO, whose
  /// open waits for the other end, nor a socket or a device.
  fn open_node(&self, id: u64, flags: i32) -> Result<OwnedFd, i32> {
    // With O_NONBLOCK a FIFO opens at once, to be refused; with O_DIRECTORY none opens.
    let nonblock = if flags & libc::O_DIRECTORY == 0 { libc::O_NONBLOCK } else { 0 };
    // Truncated once known to be the node's file: a rename may have put another in its place.
    let (path, moves) = self.located(id)?;
    let fd = open(&path, (flags & !libc::O_TRUNC) | nonblock).map_err(gone)?;
    let st = self.check(id, fd.as_raw_fd())?;
    self.place_file(id, &path, &st, moves)?;
    let write = flags & libc::O_ACCMODE != libc::O_RDONLY || flags & libc::O_TRUNC != 0;
    if write && self.node(id)?.place.class != Class::Rw {
      return Err(EROFS);
    }

    let fd = plain(fd, &st, flags)?;
    // SAFETY: ftruncate on an open file.
    if flags & libc::O_TRUNC != 0 && unsafe { libc::ftruncate(fd.as_raw_fd(), 0) } != 0 {
      return Err(os());
    }

    Ok(fd)
  }

  /// No descriptor is kept but the share's own: each directory is opened again by its path.
  fn drop_dirs(&self) {
    let mut dirs = self.dirs.lock().unwrap();
    dirs.retain(|&x, _| x == abi::ROOT_ID);
    self.dropped.fetch_add(1, Ordering::Relaxed);
  }

  /// A directory node's descriptor, kept for the next lookup in it.
  fn dir(&self, id: u64) -> Result<Arc<OwnedFd>, i32> {
    let dropped = {
      let dirs = self.dirs.lock().unwrap();
      if let Some(x) = dirs.get(&id) {
        return Ok(x.clone());
      }

      self.dropped.load(Ordering::Relaxed)
    };

    // One the user may search but not read is opened for that alone, and not kept: macOS checks
    // a search-only descriptor's permission once, at its open, and a chmod since would not count.
    let fd = match self.open_node(id, libc::O_RDONLY | libc::O_DIRECTORY) {
      Err(EACCES) => return Ok(Arc::new(self.open_node(id, libc::O_SEARCH | libc::O_DIRECTORY)?)),
      x => Arc::new(x?),
    };

    // Kept only while FSEvents tells of the moves that drop it: else one moved out of the share
    // would still lead there.
    if !self.watched.load(Ordering::Relaxed) {
      return Ok(fd);
    }

    // Nor if they were dropped while it opened: it may be from before a move or a chmod.
    let mut dirs = self.dirs.lock().unwrap();
    if self.dropped.load(Ordering::Relaxed) != dropped {
      return Ok(fd);
    }

    if dirs.len() >= DIRS {
      dirs.retain(|&x, _| x == abi::ROOT_ID);
    }

    dirs.insert(id, fd.clone());
    Ok(fd)
  }

  /// The directory a node's file is in, and its name there: for what works on a symlink itself.
  fn parent_of(&self, id: u64) -> Result<(OwnedFd, CString), i32> {
    let (path, moves) = self.located(id)?;
    let bytes = path.as_bytes();
    let (parent, name) = split(bytes).ok_or(EINVAL)?;
    let parent = CString::new(parent).map_err(|_| EINVAL)?;
    let name = CString::new(name).map_err(|_| EINVAL)?;
    // For lookups only: a directory the user may search but not read works too.
    let dir = open(&parent, libc::O_SEARCH).map_err(gone)?;
    let (_, st) = mac::stat_at(dir.as_raw_fd(), &name).map_err(|e| gone(err(e)))?;
    let st = self.same(id, st)?;
    // Moved on the Mac to a hidden name, a symlink is gone too.
    self.place_file(id, &path, &st, moves)?;
    Ok((dir, name))
  }

  /// `f` on the node's name in its directory, which is this thread's working directory
  /// meanwhile: for the calls with no `*at` form. One name and no path, so nothing on the way
  /// to swap for a symlink, and the permissions are as by the path.
  fn in_dir<T>(&self, id: u64, f: impl FnOnce(&CStr) -> Result<T, i32>) -> Result<T, i32> {
    let (dir, name) = self.parent_of(id)?;
    // SAFETY: an open directory as the thread's working directory.
    if unsafe { pthread_fchdir_np(dir.as_raw_fd()) } != 0 {
      return Err(os());
    }

    let r = f(&name);
    // SAFETY: the process's working directory again.
    unsafe { pthread_fchdir_np(-1) };
    r
  }

  /// `fd` on a descriptor of the node's file, for a change with `write`, as a name may lead to
  /// another file by the time it is used: the guest's open file, or one opened for this alone.
  /// `name` on its name in its directory where none opens (`open_any`).
  fn on_file<T>(
    &self,
    id: u64,
    write: bool,
    fd: impl FnOnce(RawFd) -> Result<T, i32>,
    name: impl FnOnce(&CStr) -> Result<T, i32>,
  ) -> Result<T, i32> {
    match self.file_fd(id, self.node(id)?.kind, write)? {
      Some(x) => fd(x.as_raw_fd()),
      None => self.in_dir(id, name),
    }
  }

  /// A descriptor of the node's file, for a change with `write`: the guest's open file, else one
  /// opened for this alone; None where none opens. On a volume found by path, the file at the
  /// node's path first: the guest's open one may be one the Mac has saved over since, and is taken
  /// once the path is gone.
  fn file_fd(&self, id: u64, kind: u32, write: bool) -> Result<Option<Fd>, i32> {
    let by_path = self.node(id)?.by_path;
    // By its own class: on a volume found by path another file's than the node's path.
    let open = || {
      let h = self.handle_of(id, false).ok_or(ESTALE)?;
      match write {
        true => self.open_for_writing(&h)?,
        false => self.open_for_reading(&h)?,
      }

      Ok(Some(Fd::Open(h)))
    };

    if !by_path && self.handle_of(id, false).is_some() {
      return open();
    }

    match self.open_any(id, kind) {
      Err(ESTALE) if by_path => open(),
      x => Ok(x?.map(Fd::Own)),
    }
  }

  /// The node's attributes now: by its path, or, with none left, by a file the guest has open
  /// for it, as one removed while open.
  fn stat(&self, id: u64) -> Result<Stat, i32> {
    let n = self.node(id)?;
    if n.kind == S_IFDIR {
      return mac::fstat(self.dir(id)?.as_raw_fd()).map_err(err);
    }

    // Moved on the Mac to a hidden name, it is gone too.
    let st = self.located(id).and_then(|(path, moves)| {
      let st = self.same(id, mac::lstat(&path).map_err(|e| gone(err(e)))?)?;
      self.place_file(id, &path, &st, moves)?;
      Ok(st)
    });
    match st {
      Err(ESTALE | ENOENT) => {
        let h = self.handle_of(id, false).ok_or(ESTALE)?;
        self.open_for_reading(&h)?;
        mac::fstat(h.fd.as_raw_fd()).map_err(err)
      }
      x => x,
    }
  }

  fn lookup(&self, parent: u64, name: &CStr) -> Res {
    let dir = self.dir(parent)?;
    let changes = self.mac_changes.load(Ordering::SeqCst);
    match self.entry_at(parent, &dir, name, false) {
      Err(ENOENT) if self.missing(parent, name.to_bytes(), changes) => reply(&abi::EntryOut {
        entry_valid: self.ttl().as_secs(),
        entry_valid_nsec: self.ttl().subsec_nanos(),
        ..Default::default()
      }),
      x => x,
    }
  }

  /// Whether the guest may cache as long as a name that `name` is missing in the folder node
  /// `parent`, found since `changes`: FSEvents tells when it appears, `found` in another case;
  /// not when the guest makes it, as Linux keeps the miss (MySQL's case check, compat.py's F8).
  fn missing(&self, parent: u64, name: &[u8], changes: u64) -> bool {
    self.watched.load(Ordering::Relaxed)
      && noted(name)
      && self.missed(parent, name)
      && self.mac_changes.load(Ordering::SeqCst) == changes
  }

  /// Keeps that the guest was told `name` is missing in `parent` while it trusts that. False past
  /// MISSES or beside another case kept: git's checkout looks up `Makefile` and `makefile`, then
  /// finds the first it made by the second.
  fn missed(&self, parent: u64, name: &[u8]) -> bool {
    let key = (parent, mac::fold(name));
    let mut m = self.misses.lock().unwrap();
    if m.since.is_none_or(|x| x.elapsed() >= TTL) {
      m.old = std::mem::take(&mut m.new);
      m.since = Some(Instant::now());
    }

    let other = |x: &Vec<Vec<u8>>| x.iter().any(|x| !same_name(x, name));
    if m.new.get(&key).is_some_and(other) || m.old.get(&key).is_some_and(other) {
      return false;
    }

    if m.new.len() + m.old.len() >= MISSES && !m.new.contains_key(&key) {
      return false;
    }

    let names = m.new.entry(key).or_default();
    if !names.iter().any(|x| x == name) {
      names.push(name.to_vec());
    }

    true
  }

  /// The guest's notes for `name`, made on the Mac in the folder node `parent`: the names it was
  /// told are missing there that the volume finds it by, in another case or normalization, but
  /// `told`, each dropped with nothing told, as inotify hears of the file by its own name.
  fn found(&self, parent: u64, name: &[u8], told: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let none = |m: &Misses| m.new.is_empty() && m.old.is_empty();
    if none(&self.misses.lock().unwrap()) {
      return Vec::new();
    }

    let key = (parent, mac::fold(name));
    let mut m = self.misses.lock().unwrap();
    let mut names = m.new.remove(&key).unwrap_or_default();
    names.extend(m.old.remove(&key).unwrap_or_default());
    drop(m);

    names.sort();
    names.dedup();
    let names = names.iter().filter(|x| !told.contains(x));
    names.map(|x| inval_entry(parent, x, abi::INVAL_QUIET)).collect()
  }

  /// The entry for `name` in the directory node `parent`, open as `dir`; a lookup for the guest,
  /// or the reply to its making the file (`made`).
  fn entry_at(&self, parent: u64, dir: &OwnedFd, name: &CStr, made: bool) -> Res {
    // The guest's own changes reach its inodes with their replies.
    let changes = self.mac_changes.load(Ordering::SeqCst);
    let p = self.node(parent)?;
    let place = self.rules.child(p.place, name.to_bytes());
    if place.class == Class::Hidden {
      return Err(ENOENT);
    }

    let (stored, st) = self.stat_at(dir.as_raw_fd(), name).map_err(err)?;
    // Another spelling the volume finds the file by, as another case on a case-insensitive one,
    // is the file, as on Docker Desktop, where the rules give it the same place.
    if !self.spelled(p.place, &stored, name.to_bytes()) {
      return Err(ENOENT);
    }

    // A node's path as the volume spells it, which any spelling of the guest's finds the same.
    let mut e = self.entry(&st, parent, &p, &stored, place)?;
    if !reached(name.to_bytes(), &stored) {
      (e.entry_valid, e.entry_valid_nsec) = (0, 0);
    }

    // To a rename, a name to rename to: `mv readme README` changes the case, as on the Mac.
    if stored != name.to_bytes() {
      e.attr.flags |= abi::ATTR_ALIAS;
    }

    if made {
      self.told(e.nodeid);
    }

    // A change counted between the stat and the node found no node to tell of it: the guest
    // takes the attributes as old at once. One counted after reaches the inode.
    if self.mac_changes.load(Ordering::SeqCst) != changes {
      (e.attr_valid, e.attr_valid_nsec) = (0, 0);
    }

    reply(&e)
  }

  /// `mac::stat_at`, with the name as the folder lists it where the volume gives another case:
  /// exFAT and FAT give the first lookup's since the mount (M2: `DOCS` for `Docs`), and the
  /// guest's may be the one stored. One the guest's lookup spelled first stays its own.
  fn stat_at(&self, dir: RawFd, name: &CStr) -> io::Result<mac::Entry> {
    let (stored, st) = mac::stat_at(dir, name)?;
    if same_name(&stored, name.to_bytes())
      || self.nodes.lock().unwrap().vols.get(&st.dev) != Some(&true)
    {
      return Ok((stored, st));
    }

    Ok((mac::listed(dir, name.to_bytes()).unwrap_or(stored), st))
  }

  /// Whether the guest's `name` in a folder at `parent` stands for the `stored` one the volume
  /// found by it: byte for byte, or where the rules give both one place, so either has its class
  /// (another case on a case-insensitive volume, another normalization on HFS+, exFAT and FAT).
  fn spelled(&self, parent: Place, stored: &[u8], name: &[u8]) -> bool {
    stored == name || self.rules.child(parent, stored) == self.rules.child(parent, name)
  }

  /// The entry for `st`, named `name` in the directory node `parent`, `p`.
  fn entry(
    &self,
    st: &Stat,
    parent: u64,
    p: &Node,
    name: &[u8],
    place: Place,
  ) -> Result<abi::EntryOut, i32> {
    // A path found before a rename the guest made meanwhile is found again.
    let nodeid = loop {
      match self.add(st, place, self.path_for(st, parent, p, name)?) {
        Err(EAGAIN) => continue,
        x => break x?,
      }
    };

    let mut attr = attr(st);
    if st.is_dir() && st.dev != p.dev {
      attr.flags |= abi::ATTR_SUBMOUNT;
    }

    Ok(abi::EntryOut {
      nodeid,
      generation: 0,
      entry_valid: self.ttl().as_secs(),
      attr_valid: self.ttl().as_secs(),
      entry_valid_nsec: self.ttl().subsec_nanos(),
      attr_valid_nsec: self.ttl().subsec_nanos(),
      attr,
    })
  }

  /// The path a node for `st`, named `name` in the directory node `parent`, keeps, with
  /// `Nodes::moved` from before it was found: on a volume that finds no path by inode; None on
  /// the others.
  fn path_for(&self, st: &Stat, parent: u64, p: &Node, name: &[u8]) -> Result<Kept, i32> {
    if st.dev == p.dev && !p.by_path {
      return Ok(None);
    }

    let moved = self.nodes.lock().unwrap().moved;
    let path: Arc<[u8]> = [self.path(parent)?.as_bytes(), b"/", name].concat().into();
    let by_path = st.dev == p.dev || self.probe(st, &path);
    Ok(by_path.then_some((path, moved)))
  }

  /// Whether the volume of `h` is a disk of the Mac's: one over the network (SMB, NFS) renames a
  /// file removed while open to a hidden name beside it, which keeps its folder from going.
  fn local(&self, h: &Handle) -> bool {
    if let Some(&x) = self.locals.lock().unwrap().get(&h.dev) {
      return x;
    }

    let x = mac::local(h.fd.as_raw_fd());
    self.locals.lock().unwrap().insert(h.dev, x);
    x
  }

  /// Whether the volume of `st`, found at `path`, finds no path by inode: asked at each lookup of
  /// a volume's root, as another may have been mounted with its number since. What tells nothing
  /// keeps the last answer.
  fn probe(&self, st: &Stat, path: &[u8]) -> bool {
    let x = finds_no_path(st, path);
    let mut n = self.nodes.lock().unwrap();
    match x {
      Some(x) => {
        n.vols.insert(st.dev, x);
        x
      }
      None => n.vols.get(&st.dev).copied().unwrap_or(false),
    }
  }

  fn attr_out(&self, id: u64, st: &Stat) -> Res {
    if let Some(x) = self.nodes.lock().unwrap().ids.get_mut(&id) {
      x.seen = Some((st.mtime, st.size));
    }

    reply(&abi::AttrOut {
      attr_valid: self.ttl().as_secs(),
      attr_valid_nsec: self.ttl().subsec_nanos(),
      dummy: 0,
      attr: attr(st),
    })
  }

  /// The node of a file the guest knows, `st` at `path`.
  fn known(&self, path: &[u8], st: &Stat) -> Option<u64> {
    let found = self.nodes.lock().unwrap().find(path, st);
    checked(found, st)
  }

  /// The node's file may have a capability now: set by the guest, or changed on the Mac.
  fn dressed(&self, id: u64) {
    if let Some(x) = self.nodes.lock().unwrap().ids.get_mut(&id) {
      x.bare = None;
    }
  }

  /// The guest made the node's file: it knows the name was made.
  fn told(&self, id: u64) {
    if let Some(x) = self.nodes.lock().unwrap().ids.get_mut(&id) {
      x.told = true;
    }
  }

  /// Whether the guest is yet to hear that the name of `st`, at `path`, was made, which it then
  /// has. Told again while it has no node, as before.
  fn untold(&self, path: &[u8], st: &Stat) -> bool {
    let known = self.known(path, st);
    let mut n = self.nodes.lock().unwrap();
    let key = (st.dev, st.ino);
    if let Some(id) = known {
      return n.ids.get_mut(&id).is_none_or(|x| !std::mem::replace(&mut x.told, true));
    }

    if n.told.len() >= TOLD {
      n.told.clear();
    }

    n.told.insert(key);
    true
  }

  // MARK: Rules

  /// The guest knows the file, and as read-only: by another name, as a hard link.
  fn known_read_only(&self, st: &Stat) -> bool {
    let found = self.nodes.lock().unwrap().numbered_as(st);
    let Some(id) = checked(found, st) else { return false };
    let node = self.node(id);
    node.is_ok_and(|x| x.place.class != Class::Rw)
  }

  /// The node, if the guest may change it where it is now: EROFS where it is read-only.
  fn writable(&self, id: u64) -> Result<Node, i32> {
    self.place(id)?;
    read_write(self.node(id)?)
  }

  /// Whether the guest may change a file by its open file `h`: EROFS where read-only.
  fn open_for_writing(&self, h: &Handle) -> Result<(), i32> {
    match self.opened_class(h)? {
      Class::Rw => Ok(()),
      _ => Err(EROFS),
    }
  }

  /// Whether the guest may still read a file by its open file `h`: ESTALE once moved on the Mac
  /// to a hidden name, where what is written since is no longer the guest's.
  fn open_for_reading(&self, h: &Handle) -> Result<(), i32> {
    match self.opened_class(h)? {
      Class::Hidden => Err(ESTALE),
      _ => Ok(()),
    }
  }

  /// The class of the guest's open file `h`: its node's, or on a volume found by path where its
  /// descriptor is now (`F_GETPATH`), found again as `opened_node` is. Removed or out of the share
  /// it stays as it was; found nowhere, read-only at least: no failure gives the guest more.
  fn opened_class(&self, h: &Handle) -> Result<Class, i32> {
    let n = self.node(h.node)?;
    if !n.by_path || n.kind == S_IFDIR {
      return Ok(self.opened_node(h.node)?.place.class);
    }

    let moves = self.moves.load(Ordering::SeqCst);
    let mut x = h.place.lock().unwrap();
    if x.1 == moves && self.watched.load(Ordering::Relaxed) {
      return Ok(x.0);
    }

    let fd = h.fd.as_raw_fd();
    x.0 = match (mac::fstat(fd), mac::fd_path(fd)) {
      // Removed, as on APFS by inode: no name of it left to protect.
      (Ok(st), _) if st.nlink == 0 => x.0,
      (Ok(st), Ok(path)) => match self.rel(path.as_bytes()) {
        None => x.0,
        Some(rel) if st.nlink == 1 => self.rules.path(rel).class,
        // One of a hard link's names: the strictest found, and the guest's own name's.
        // `F_GETPATH` gives any of them, and under load one it no longer has (APFS, about 1 in
        // 20 with 8 processes busy); with the guest's name no longer this file's, the guest's
        // may be anywhere now.
        Some(rel) => {
          let this = |p: &CStr| mac::lstat(p).is_ok_and(|x| (x.dev, x.ino) == (st.dev, st.ino));
          let own = self.nodes.lock().unwrap().paths.get(&h.node).cloned();
          let own = own.and_then(|x| CString::new(x.to_vec()).ok()).filter(|x| this(x));
          let own = own.as_ref().and_then(|x| self.rel(x.as_bytes()));
          let got = if this(&path) { self.rules.path(rel).class } else { Class::Rw };
          own.map_or(Class::Ro, |x| self.rules.path(x).class).max(got).max(x.0)
        }
      },
      _ => x.0.max(Class::Ro),
    };

    x.1 = moves;
    Ok(x.0)
  }

  /// The node of a file the guest opened, by its class as last found: found again only after a
  /// move on the Mac, or always with no FSEvents to tell of moves.
  fn opened_node(&self, id: u64) -> Result<Node, i32> {
    let n = self.node(id)?;
    if n.placed == self.moves.load(Ordering::SeqCst) && self.watched.load(Ordering::Relaxed) {
      return Ok(n);
    }

    self.place(id)?;
    self.node(id)
  }

  /// The node takes the class of where it is now. With no path left, a file open still counts
  /// as it was, as for a descriptor; a directory has only the one, and is gone with it.
  fn place(&self, id: u64) -> Result<(), i32> {
    let moves = self.moves.load(Ordering::SeqCst);
    let kind = self.node(id)?.kind;
    // A directory takes its class in `located`. On a volume found by path the guest's open files
    // take theirs by themselves (`opened_class`): the node's path may hold another file.
    match self.located(id) {
      Err(ESTALE) if kind != S_IFDIR => {}
      Err(e) => return Err(e),
      Ok((path, moves)) => {
        if kind != S_IFDIR
          && let Ok(st) = mac::lstat(&path)
          && self.same(id, st).is_ok()
        {
          self.place_file(id, &path, &st, moves)?;
        }
      }
    }

    // As it was where no path gives it a class: removed, or a hard link's.
    if let Some(x) = self.nodes.lock().unwrap().ids.get_mut(&id)
      && x.placed < moves
    {
      x.placed = moves;
    }

    Ok(())
  }

  /// Whether the guest may make `name` in the directory node `parent`, or put a file in its
  /// place (`replace`): EROFS in or for what is read-only, EACCES for a hidden name, EBUSY for
  /// a name a rule holds.
  fn may_make(&self, parent: u64, name: &CStr, replace: bool) -> Result<Place, i32> {
    let p = self.writable(parent)?.place;
    let place = self.rules.child(p, name.to_bytes());
    match place.class {
      Class::Hidden => Err(EACCES),
      Class::Ro | Class::Traverse => Err(EROFS),
      Class::Rw if replace && place.fixed() => Err(EBUSY),
      Class::Rw => Ok(place),
    }
  }

  /// Whether the guest may remove or move `name` from the directory node `parent`, open as
  /// `dir`, and the name to do it by: ENOENT for a name it can't see, EROFS for what is
  /// read-only, EBUSY for a name a rule holds.
  fn may_remove(&self, parent: u64, dir: &OwnedFd, name: &CStr) -> Result<CString, i32> {
    let p = self.writable(parent)?.place;
    let place = self.rules.child(p, name.to_bytes());
    match place.class {
      Class::Hidden => return Err(ENOENT),
      Class::Ro | Class::Traverse => return Err(EROFS),
      Class::Rw if place.fixed() => return Err(EBUSY),
      Class::Rw => {}
    }

    self.stored(p, dir, name).ok_or(ENOENT)
  }

  /// The name the volume keeps for the guest's `name` in `dir`, a folder at `parent`: `name`
  /// where there's no file; None for one the rules tell apart, as a lookup finds none. Another
  /// spelling is the volume's own (`spelled`), which exFAT removes by alone.
  fn stored(&self, parent: Place, dir: &OwnedFd, name: &CStr) -> Option<CString> {
    match self.stat_at(dir.as_raw_fd(), name) {
      Ok((x, _)) if x == name.to_bytes() => Some(name.to_owned()),
      Ok((x, _)) if self.spelled(parent, &x, name.to_bytes()) => CString::new(x).ok(),
      Ok(_) => None,
      Err(_) => Some(name.to_owned()),
    }
  }

  // MARK: Files

  /// The guest's file opened as `fd` for `node`, at `place`; past `max_handles` ENFILE, as from
  /// a system with no more.
  fn add_handle(&self, node: u64, fd: OwnedFd) -> Result<u64, i32> {
    // Found by its descriptor at its first use: the node's class may be another file's.
    let class = self.node(node).map_or(Class::Hidden, |x| x.place.class);
    let st = mac::fstat(fd.as_raw_fd()).map_err(err)?;
    let mut handles = self.handles.lock().unwrap();
    if handles.len() >= self.max_handles {
      return Err(ENFILE);
    }

    let fh = self.next_fh.fetch_add(1, Ordering::Relaxed);
    let place = Mutex::new((class, u64::MAX));
    handles.insert(fh, Arc::new(Handle { fd, dev: st.dev, node, place }));
    drop(handles);

    // A save over the file on the Mac gave the node the new one meanwhile (`replaced`): the guest
    // looks it up again.
    if self.node(node).is_ok_and(|x| !x.by_path && (x.dev, x.ino) != (st.dev, st.ino)) {
      self.handles.lock().unwrap().remove(&fh);
      return Err(ESTALE);
    }

    Ok(fh)
  }

  fn handle_fd(&self, fh: u64) -> Result<Arc<Handle>, i32> {
    self.handles.lock().unwrap().get(&fh).cloned().ok_or(EINVAL)
  }

  /// The file the guest opened last for the node, if any: one open for writing, with `write`.
  /// On a volume found by path the node's open files may be several.
  fn handle_of(&self, id: u64, write: bool) -> Option<Arc<Handle>> {
    // SAFETY: fcntl on an open file.
    let writes = |x: &Handle| unsafe { libc::fcntl(x.fd.as_raw_fd(), libc::F_GETFL) } & 3 != 0;
    let handles = self.handles.lock().unwrap();
    let open = handles.iter().filter(|(_, x)| x.node == id && (!write || writes(x)));
    open.max_by_key(|(fh, _)| **fh).map(|(_, x)| x.clone())
  }

  /// The open flags for the guest's file: FOPEN_KEEP_CACHE when it is as the guest last saw it,
  /// else FOPEN_INVAL_ATTR, for a change the guest has no notification of yet.
  fn opened(&self, id: u64, fd: RawFd, linux_flags: u32) -> Result<u32, i32> {
    if linux_flags & mac::O_DIRECT != 0 {
      // SAFETY: fcntl on an open file.
      unsafe { libc::fcntl(fd, libc::F_NOCACHE, 1) };
    }

    let st = mac::fstat(fd).map_err(err)?;
    let now = Some((st.mtime, st.size));
    let n = self.nodes.lock().unwrap();
    let Some(node) = n.ids.get(&id) else { return Ok(0) };
    Ok(if node.seen == now { abi::FOPEN_KEEP_CACHE } else { abi::FOPEN_INVAL_ATTR })
  }

  fn open(&self, id: u64, flags: u32, open_flags: u32) -> Res {
    // Only CREATE makes a file: here one would be made where the node's file was, if gone.
    // EROFS for writing where it is read-only, as `open_node` finds it now.
    let fd = self.open_node(id, mac::open_flags(flags) & !(libc::O_CREAT | libc::O_EXCL))?;
    // A read-only file keeps its set-id bits, whatever the guest asks: as it is now, moved.
    let rw = self.node(id)?.place.class == Class::Rw;
    if open_flags & abi::OPEN_KILL_SUIDGID != 0 && rw {
      kill_suidgid(fd.as_raw_fd());
    }

    let open_flags = self.opened(id, fd.as_raw_fd(), flags)?;
    let fh = self.add_handle(id, fd)?;
    reply(&abi::OpenOut { fh, open_flags, ..Default::default() })
  }

  fn create(&self, r: &Req) -> Res {
    let x: abi::CreateIn = arg(r.args, 0)?;
    let (name, _) = name(r.args, size_of::<abi::CreateIn>())?;
    let place = self.may_make(r.h.nodeid, name, false)?;
    let dir = self.dir(r.h.nodeid)?;
    let parent = self.node(r.h.nodeid)?.place;
    let (mut made, stored) = match self.stat_at(dir.as_raw_fd(), name) {
      // Another spelling, as another case, is the file it finds, opened as on Docker Desktop;
      // one the rules tell apart would be opened, and maybe truncated, at the guest's class.
      Ok((stored, _)) if !self.spelled(parent, &stored, name.to_bytes()) => return Err(EEXIST),
      // A file the guest knows as read-only by another of its names.
      Ok((_, st)) if self.known_read_only(&st) => return Err(EROFS),
      Ok((stored, _)) => (false, stored),
      Err(_) => (true, name.to_bytes().to_vec()),
    };

    let (changes, moves) =
      (self.mac_changes.load(Ordering::SeqCst), self.moves.load(Ordering::SeqCst));
    let flags = mac::open_flags(x.flags) | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // A FIFO already there opens at once, as in `open_node`; ESTALE has the guest look it up.
    let fl = flags | libc::O_NONBLOCK;
    let mode = x.mode & 0o7777;
    // Made only where none was: one the Mac made since the stat is opened as it is, and may
    // have a capability.
    let excl = if made { libc::O_EXCL } else { 0 };
    // SAFETY: a NUL-terminated name in an open directory.
    let mut fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), fl | excl, mode) };
    if fd < 0 && excl != 0 && flags & libc::O_EXCL == 0 && os() == EEXIST {
      made = false;
      // SAFETY: as above.
      fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), fl, mode) };
    }

    if fd < 0 {
      return Err(os());
    }

    // SAFETY: a descriptor openat just returned.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    // The mode as the guest asks, its umask applied: the Mac's umask would take more.
    if made {
      // SAFETY: fchmod on an open file.
      unsafe { libc::fchmod(fd.as_raw_fd(), mode as u16) };
    }

    let st = mac::fstat(fd.as_raw_fd()).map_err(err)?;
    let fd = plain(fd, &st, flags)?;
    let p = self.node(r.h.nodeid)?;
    let mut entry = self.entry(&st, r.h.nodeid, &p, &stored, place)?;
    self.told(entry.nodeid);

    // As in `entry_at`.
    if !reached(name.to_bytes(), &stored) {
      (entry.entry_valid, entry.entry_valid_nsec) = (0, 0);
    }

    if self.mac_changes.load(Ordering::SeqCst) != changes {
      (entry.attr_valid, entry.attr_valid_nsec) = (0, 0);
    }

    let open_flags = self.opened(entry.nodeid, fd.as_raw_fd(), x.flags)?;
    let id = entry.nodeid;
    let mut nodes = self.nodes.lock().unwrap();
    // Read under the lock `dressed` takes: a change on the Mac since may have given it one.
    let still = self.mac_changes.load(Ordering::SeqCst) == changes;
    if made
      && still
      && let Some(n) = nodes.ids.get_mut(&id)
    {
      n.bare = Some(moves);
    }

    drop(nodes);

    let fh = self.add_handle(id, fd).inspect_err(|_| self.forget(id, 1))?;
    let open = abi::OpenOut { fh, open_flags, ..Default::default() };
    let mut out = abi::bytes(&entry).to_vec();
    out.extend_from_slice(abi::bytes(&open));
    Ok(Out::Bytes(out))
  }

  fn read(&self, r: &Req) -> Res {
    let x: abi::ReadIn = arg(r.args, 0)?;
    let h = self.handle_fd(x.fh)?;
    self.open_for_reading(&h)?;
    let at = size_of::<abi::OutHeader>();
    let len = (x.size.min(MAX_IO) as usize).min(r.chain.write_len().saturating_sub(at));
    let mut done = 0;
    while done < len {
      let iov = r.chain.iovecs(r.mem, true, at + done, len - done).map_err(err)?;
      // SAFETY: the iovecs point into guest memory, checked by `iovecs`.
      let n = unsafe {
        libc::preadv(
          h.fd.as_raw_fd(),
          iov.as_ptr(),
          iov.len() as i32,
          (x.offset + done as u64) as i64,
        )
      };
      match n {
        0 => break,
        n if n > 0 => done += n as usize,
        _ if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => {}
        _ => return Err(os()),
      }
    }

    Ok(Out::Written(done))
  }

  fn write(&self, r: &Req) -> Res {
    let x: abi::WriteIn = arg(r.args, 0)?;
    let h = self.handle_fd(x.fh)?;
    self.open_for_writing(&h)?;

    if x.write_flags & abi::WRITE_KILL_SUIDGID != 0 {
      kill_suidgid(h.fd.as_raw_fd());
    }

    let at = size_of::<abi::InHeader>() + size_of::<abi::WriteIn>();
    let len = (x.size.min(MAX_IO) as usize).min(r.chain.read_len().saturating_sub(at));
    let mut done = 0;
    while done < len {
      let iov = r.chain.iovecs(r.mem, false, at + done, len - done).map_err(err)?;
      // SAFETY: as in `read`.
      let n = unsafe {
        libc::pwritev(
          h.fd.as_raw_fd(),
          iov.as_ptr(),
          iov.len() as i32,
          (x.offset + done as u64) as i64,
        )
      };
      match n {
        n if n > 0 => done += n as usize,
        _ if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => {}
        _ if done > 0 => break,
        _ => return Err(os()),
      }
    }

    reply(&abi::WriteOut { size: done as u32, padding: 0 })
  }

  /// copy_file_range: from one open file to another on the Mac, the data never in the guest.
  /// macOS clones only whole files into new ones, so this copies.
  fn copy(&self, x: &abi::CopyFileRangeIn) -> Result<u64, i32> {
    let (from, to) = (self.handle_fd(x.fh_in)?, self.handle_fd(x.fh_out)?);
    self.open_for_reading(&from)?;
    self.open_for_writing(&to)?;

    // To the source's end as it is now, which a copy into the same file would chase.
    let size = mac::fstat(from.fd.as_raw_fd()).map_err(err)?.size;
    let len = x.len.min(size.saturating_sub(x.off_in)).min(MAX_COPY);
    let mut buf = vec![0u8; len.min(MAX_IO as u64) as usize];
    let mut done = 0;
    while done < len {
      let want = (len - done).min(buf.len() as u64) as usize;
      let at = (x.off_in + done) as i64;
      // SAFETY: pread writes at most `want` bytes into the buffer.
      let n = unsafe { libc::pread(from.fd.as_raw_fd(), buf.as_mut_ptr().cast(), want, at) };
      let n = match n {
        0 => return Ok(done),
        n if n > 0 => n as usize,
        _ if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => continue,
        _ if done > 0 => return Ok(done),
        _ => return Err(os()),
      };

      let mut put = 0;
      while put < n {
        let at = (x.off_out + done + put as u64) as i64;
        let rest = &buf[put..n];
        // SAFETY: pwrite reads `rest`, which is in the buffer.
        let w = unsafe { libc::pwrite(to.fd.as_raw_fd(), rest.as_ptr().cast(), rest.len(), at) };
        match w {
          w if w > 0 => put += w as usize,
          _ if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => {}
          _ if done + (put as u64) > 0 => return Ok(done + put as u64),
          _ => return Err(os()),
        }
      }

      done += n as u64;
    }

    Ok(done)
  }

  fn setattr(&self, r: &Req) -> Res {
    let x: abi::SetattrIn = arg(r.args, 0)?;
    let id = r.h.nodeid;
    let node = self.node(id)?;
    let v = x.valid;

    // By a descriptor, as a name may lead to another file by the time it is used: the guest's
    // open file, one opened to truncate, which needs write permission anyway, or one opened for
    // this alone. By the name only where none opens.
    let (handle, file, any);
    let fd = if v & abi::FATTR_FH != 0 {
      handle = self.handle_fd(x.fh)?;
      // Its own class, not the node's the request names.
      self.open_for_writing(&handle)?;

      handle.fd.as_raw_fd()
    } else if v & abi::FATTR_SIZE != 0 && node.kind == S_IFREG {
      // No I/O through it: it may stay non-blocking. With no name left, by the guest's file open
      // for writing, as truncate on /proc/self/fd.
      match self.open_node(id, libc::O_WRONLY | libc::O_NONBLOCK) {
        Err(ESTALE) => {
          handle = self.handle_of(id, true).ok_or(ESTALE)?;
          self.open_for_writing(&handle)?;
          handle.fd.as_raw_fd()
        }
        x => {
          file = x?;
          file.as_raw_fd()
        }
      }
    } else if let Some(x) = self.file_fd(id, node.kind, true)? {
      any = x;
      any.as_raw_fd()
    } else {
      return self.setattr_at(id, node.kind, &x);
    };

    // SAFETY: fchmod on an open descriptor.
    if v & abi::FATTR_MODE != 0 && unsafe { libc::fchmod(fd, (x.mode & 0o7777) as u16) } != 0 {
      return Err(os());
    }

    // SAFETY: ftruncate on an open descriptor.
    if v & abi::FATTR_SIZE != 0 && unsafe { libc::ftruncate(fd, x.size as i64) } != 0 {
      return Err(os());
    }

    if v & abi::FATTR_KILL_SUIDGID != 0 {
      kill_suidgid(fd);
    }

    // SAFETY: futimens reads two timespecs, on an open descriptor.
    if v & (abi::FATTR_ATIME | abi::FATTR_MTIME) != 0
      && unsafe { libc::futimens(fd, times(&x).as_ptr()) } != 0
    {
      return Err(os());
    }

    // FATTR_UID and FATTR_GID: the Mac user can't give a file away; chown succeeds and changes
    // nothing, as with Virtualization.framework.
    self.attr_out(id, &mac::fstat(fd).map_err(err)?)
  }

  /// The node's file opened with what access the user has, for its attributes alone; none for a
  /// file the user may neither read nor write, a symlink, a FIFO, whose open waits for the other
  /// end, or a socket.
  fn open_any(&self, id: u64, kind: u32) -> Result<Option<OwnedFd>, i32> {
    let tries: &[i32] = match kind {
      S_IFREG => &[libc::O_RDONLY | libc::O_NONBLOCK, libc::O_WRONLY | libc::O_NONBLOCK],
      S_IFDIR => &[libc::O_RDONLY | libc::O_DIRECTORY, libc::O_SEARCH | libc::O_DIRECTORY],
      _ => &[],
    };

    for &flags in tries {
      match self.open_node(id, flags) {
        Err(EACCES | EROFS) => {}
        x => return x.map(Some),
      }
    }

    Ok(None)
  }

  /// SETATTR by the node's name in its directory. A symlink's mode has no meaning, a file not
  /// regular has no size here, and the owner is fixed.
  fn setattr_at(&self, id: u64, kind: u32, x: &abi::SetattrIn) -> Res {
    let v = x.valid;
    let (dir, name) = self.parent_of(id)?;
    let (at, file) = (dir.as_raw_fd(), name.as_ptr());
    let mut mode = (v & abi::FATTR_MODE != 0).then_some(x.mode & 0o7777);
    // With a chown, which changes nothing else.
    if v & abi::FATTR_KILL_SUIDGID != 0 && kind == S_IFREG {
      let now = match mode {
        Some(x) => x,
        None => self.stat(id)?.mode,
      };

      mode = Some(killed(now));
    }

    // SAFETY: a NUL-terminated name in an open directory.
    if let Some(mode) = mode
      && kind != S_IFLNK
      && unsafe { libc::fchmodat(at, file, mode as u16, libc::AT_SYMLINK_NOFOLLOW) } != 0
    {
      return Err(os());
    }

    let ts = times(x);
    // SAFETY: two timespecs and a NUL-terminated name in an open directory.
    if v & (abi::FATTR_ATIME | abi::FATTR_MTIME) != 0
      && unsafe { libc::utimensat(at, file, ts.as_ptr(), libc::AT_SYMLINK_NOFOLLOW) } != 0
    {
      return Err(os());
    }

    self.attr_out(id, &self.stat(id)?)
  }

  fn rename(&self, from: u64, to: u64, flags: u32, args: &[u8], at: usize) -> Res {
    let (old, at) = name(args, at)?;
    let (new, _) = name(args, at)?;
    let asked = (old, new);
    // Linux's RENAME_NOREPLACE and RENAME_EXCHANGE; RENAME_WHITEOUT is overlayfs' own.
    if flags & !3 != 0 {
      return Err(EINVAL);
    }

    let bits = [(1, libc::RENAME_EXCL), (2, libc::RENAME_SWAP)];
    let f = bits.into_iter().filter(|&(l, _)| flags & l != 0).fold(0, |f, (_, m)| f | m);
    let (a, b) = (self.dir(from)?, self.dir(to)?);
    // As Linux's file systems without it: FAT takes the flag, and renames one over the other.
    if flags & 2 != 0 && !mac::swaps(a.as_raw_fd()).map_err(err)? {
      return Err(EINVAL);
    }

    let old = self.may_remove(from, &a, old)?;
    self.may_make(to, new, true)?;
    // An exchange moves the new name's file too.
    if flags & 2 != 0 {
      self.may_remove(to, &b, new)?;
      self.may_make(from, &old, true)?;
    }

    // The new name in another spelling: the volume's name, which a rename onto keeps (APFS: `x`
    // onto `readme` beside `Readme` is `Readme`), unless it is the file renamed, a change of
    // case (with RENAME_EXCL too on APFS); EEXIST where the rules tell the two apart.
    let place = self.node(to)?.place;
    let renamed = |st: &Stat| {
      mac::stat_at(a.as_raw_fd(), &old).is_ok_and(|(_, x)| (x.dev, x.ino) == (st.dev, st.ino))
    };
    let new = match self.stat_at(b.as_raw_fd(), new) {
      Ok((x, _)) if same_name(&x, new.to_bytes()) && self.spelled(place, &x, new.to_bytes()) => {
        CString::new(x).map_err(|_| EINVAL)?
      }
      Ok((_, st)) if renamed(&st) => new.to_owned(),
      Ok((x, _)) if self.spelled(place, &x, new.to_bytes()) => {
        CString::new(x).map_err(|_| EINVAL)?
      }
      Ok(_) => return Err(EEXIST),
      Err(_) => new.to_owned(),
    };

    // SAFETY: NUL-terminated names in open directories.
    if unsafe { libc::renameatx_np(a.as_raw_fd(), old.as_ptr(), b.as_raw_fd(), new.as_ptr(), f) }
      != 0
    {
      return Err(os());
    }

    self.renamed((from, &old), (to, &new), flags & 2 != 0);
    // The guest's kernel holds the volume's names by another case as other files', and the file
    // renamed by its own spelling, which must be asked again each time.
    let mut notes = unaliased(from, &old, asked.0);
    notes.extend(unaliased(to, &new, asked.1));
    if new.as_c_str() != asked.1 {
      notes.push(inval_entry(to, asked.1.to_bytes(), abi::INVAL_QUIET));
    }

    self.tell(notes);
    Ok(Out::Bytes(Vec::new()))
  }

  /// The guest removed `name` from the directory node `dir`: on a volume found by path, its node
  /// is gone.
  fn removed(&self, dir: u64, name: &CStr) {
    // Paths found before another rename moved them are found again, as in `add`.
    loop {
      let moved = self.nodes.lock().unwrap().moved;
      let Some(x) = self.child_of(dir, name) else { return };
      if self.nodes.lock().unwrap().move_paths_at(moved, &[(&x, None)]) {
        return;
      }
    }
  }

  /// The guest renamed `old` in the directory node `from` to `new` in `to`, or exchanged the two:
  /// on a volume found by path, the nodes there move with their names, and one renamed over is
  /// gone.
  fn renamed(&self, (from, old): (u64, &CStr), (to, new): (u64, &CStr), exchange: bool) {
    loop {
      let moved = self.nodes.lock().unwrap().moved;
      let (Some(a), Some(b)) = (self.child_of(from, old), self.child_of(to, new)) else { return };
      let back = exchange.then_some(&a[..]);
      if self.nodes.lock().unwrap().move_paths_at(moved, &[(&b, back), (&a, Some(&b))]) {
        return;
      }
    }
  }

  /// The path of `name` in the directory node `dir`, on a volume found by path.
  fn child_of(&self, dir: u64, name: &CStr) -> Option<Vec<u8>> {
    if !self.node(dir).is_ok_and(|x| x.by_path) {
      return None;
    }

    Some([self.path(dir).ok()?.as_bytes(), b"/", name.to_bytes()].concat())
  }

  /// The directory node's listing to read on at `offset`, the index of the next entry with `.`
  /// and `..` first: the one whose last reply it is in, else one opened now, at the start.
  fn listing(&self, id: u64, offset: u64) -> Result<Arc<Dirlist>, i32> {
    let from = (offset as usize).saturating_sub(2);
    let lists = self.lists.lock().unwrap();
    // The guest reads on from the last entry its reader took, at most a reply before where the
    // reply ended: the listing that ended nearest after. One locked is another reader's, as the
    // kernel sends a reader's READDIRs in turn.
    let ahead = |x: &Dirlist| {
      let l = x.list.try_lock().ok()?;
      let ok = x.node == id && !l.lost && l.base <= from && offset <= l.next;
      ok.then(|| l.next - offset)
    };
    let found = lists.iter().filter_map(|x| Some((ahead(x)?, x))).min_by_key(|x| x.0);
    if offset != 0
      && let Some((_, x)) = found
    {
      let x = x.clone();
      drop(lists);
      // Moved out of the share on the Mac while listed, it is no longer the guest's to list.
      self.path(id)?;
      return Ok(x);
    }

    drop(lists);
    let fd = self.open_node(id, libc::O_RDONLY | libc::O_DIRECTORY)?;
    let x = Arc::new(Dirlist { node: id, fd, list: Mutex::default() });
    let mut lists = self.lists.lock().unwrap();
    if lists.len() >= LISTS {
      lists.remove(0);
    }

    lists.push(x.clone());
    Ok(x)
  }

  fn readdir(&self, r: &Req, plus: bool) -> Res {
    let x: abi::ReadIn = arg(r.args, 0)?;
    let id = r.h.nodeid;
    let listed = self.listing(id, x.offset)?;
    let p = self.node(id)?;
    let fd = listed.fd.as_raw_fd();
    let changes = self.changes.load(Ordering::SeqCst);
    let keep = |name: &[u8]| self.rules.child(p.place, name).class != Class::Hidden;
    let mut list = listed.list.lock().unwrap();
    // A listing keeps only what the guest is about to read: from before that, as when another
    // reader took it meanwhile, it is listed again.
    let from = (x.offset as usize).saturating_sub(2);
    if from < list.base || list.lost {
      mac::rewind(fd).map_err(err)?;
      *list = Listing::default();
    }

    let l = &mut *list;
    // What the guest read is dropped, what it skips listed and dropped.
    loop {
      let skip = (from - l.base).min(l.entries.len());
      l.entries.drain(..skip);
      l.base += skip;
      if l.base == from || l.done {
        break;
      }

      l.more(fd, changes, keep)?;
    }

    let me = mac::fstat(fd).map_err(err)?;
    let size = (x.size.min(MAX_IO) as usize)
      .min(r.chain.write_len().saturating_sub(size_of::<abi::OutHeader>()));
    let mut out = Vec::with_capacity(size);
    let mut i = x.offset as usize;
    loop {
      if i >= 2 && i - 2 - l.base >= l.entries.len() {
        if l.done {
          break;
        }

        l.more(fd, changes, keep)?;
        continue;
      }

      let (name, st, fresh): (&[u8], &Stat, _) = match i {
        0 => (b".", &me, false),
        1 => (b"..", &me, false),
        _ => {
          let ((name, st), seen) = &l.entries[i - 2 - l.base];
          (name, st, *seen == changes)
        }
      };

      // What was listed before the Mac moved the directory is hidden as where it is now.
      if i >= 2 && !keep(name) {
        i += 1;
        continue;
      }

      let need = if plus { abi::direntplus_size(name.len()) } else { abi::dirent_size(name.len()) };
      if out.len() + need > size {
        break;
      }

      if plus {
        // No entry for `.` and `..`, which the kernel counts no lookup for, a file past the
        // nodes' limit, or one listed before a change since, whose old attributes the guest
        // would keep; one counted once the node is made reaches its inode.
        let mut e = abi::EntryOut::default();
        if fresh {
          e = self.entry(st, id, &p, name, self.rules.child(p.place, name)).unwrap_or_default();
          if e.nodeid != 0 && self.changes.load(Ordering::SeqCst) != changes {
            self.forget(e.nodeid, 1);
            e = abi::EntryOut::default();
          }
        }

        out.extend_from_slice(abi::bytes(&e));
      }

      let d = abi::Dirent {
        ino: st.ino,
        off: i as u64 + 1,
        namelen: name.len() as u32,
        typ: st.kind() >> 12,
      };
      out.extend_from_slice(abi::bytes(&d));
      out.extend_from_slice(name);
      out.resize(out.len().next_multiple_of(8), 0);
      i += 1;
    }

    l.next = i as u64;
    // Read to its end: the guest asks no more of it.
    if out.is_empty() {
      drop(list);
      self.lists.lock().unwrap().retain(|x| !Arc::ptr_eq(x, &listed));
    }

    Ok(Out::Bytes(out))
  }

  // MARK: Extended attributes

  /// One attribute's value (`name`), or the list of names; with `size` 0, only how long it is.
  fn xattr_get(&self, id: u64, name: Option<&CStr>, size: u32) -> Res {
    // A list goes into a full buffer: it has the com.apple.* names, which the guest's size
    // doesn't count.
    let full = size == 0 || name.is_none();
    let mut buf = vec![0u8; if full { MAX_XATTR } else { (size as usize).min(MAX_XATTR) }];
    let (ptr, len): (*mut libc::c_void, _) = (buf.as_mut_ptr().cast(), buf.len());
    let done = |n: isize| match n {
      n if n >= 0 => Ok(n as usize),
      _ if full && os() == ERANGE => Err(E2BIG), // longer than Linux allows
      _ => Err(os()),
    };
    let n = self.on_file(
      id,
      false,
      // SAFETY: the calls write at most the buffer's size; the strings are NUL-terminated.
      |fd| unsafe {
        done(match name {
          Some(x) => libc::fgetxattr(fd, x.as_ptr(), ptr, len, 0, 0),
          None => libc::flistxattr(fd, ptr.cast(), len, 0),
        })
      },
      // SAFETY: as for a descriptor.
      |file| unsafe {
        done(match name {
          Some(x) => libc::getxattr(file.as_ptr(), x.as_ptr(), ptr, len, 0, libc::XATTR_NOFOLLOW),
          None => libc::listxattr(file.as_ptr(), ptr.cast(), len, libc::XATTR_NOFOLLOW),
        })
      },
    )?;

    buf.truncate(n);
    if name.is_none() {
      let names = buf.split(|&x| x == 0).filter(|x| !x.is_empty() && !hidden(x));
      buf = names.flat_map(|x| x.iter().copied().chain([0])).collect();
    }

    if size == 0 {
      return reply(&abi::GetxattrOut { size: buf.len() as u32, padding: 0 });
    }

    if buf.len() > size as usize {
      return Err(ERANGE);
    }

    Ok(Out::Bytes(buf))
  }

  fn setxattr(&self, r: &Req) -> Res {
    // Without FUSE_SETXATTR_EXT the kernel sends the short form: size and flags.
    let x: abi::SetxattrIn = arg(&pad(r.args, size_of::<abi::SetxattrIn>()), 0)?;
    let (name, at) = cstr(r.args, abi::COMPAT_SETXATTR_IN_SIZE)?;
    let value = r.args.get(at..at + x.size as usize).ok_or(EINVAL)?;
    if hidden(name.to_bytes()) {
      return Err(EPERM);
    }

    self.writable(r.h.nodeid)?;
    self.dressed(r.h.nodeid);
    // Linux's XATTR_CREATE and XATTR_REPLACE are 1 and 2.
    let bits = [(1, libc::XATTR_CREATE), (2, libc::XATTR_REPLACE)];
    let opts = bits.into_iter().filter(|&(l, _)| x.flags & l != 0).fold(0, |f, (_, m)| f | m);
    let (v, len) = (value.as_ptr().cast(), value.len());
    let done = |r: i32| if r == 0 { Ok(Out::Bytes(Vec::new())) } else { Err(os()) };
    self.on_file(
      r.h.nodeid,
      true,
      // SAFETY: NUL-terminated strings and a value of its length.
      |fd| done(unsafe { libc::fsetxattr(fd, name.as_ptr(), v, len, 0, opts) }),
      // SAFETY: as for a descriptor.
      |file| {
        let opts = opts | libc::XATTR_NOFOLLOW;
        done(unsafe { libc::setxattr(file.as_ptr(), name.as_ptr(), v, len, 0, opts) })
      },
    )
  }
}

// MARK: Helpers

/// Closes a file the guest wrote on a thread of its own, its RELEASE answered at once: the guest's
/// close() waits, and macOS takes 12 µs to close a file just written, 1 µs to hand it over (M2).
/// One only read closes in place: handed over, its open and close took 3 µs more.
fn close_later(h: Arc<Handle>) {
  static CLOSER: OnceLock<Option<SyncSender<Arc<Handle>>>> = OnceLock::new();
  let tx = CLOSER.get_or_init(|| {
    let (tx, rx) = mpsc::sync_channel::<Arc<Handle>>(CLOSING);
    let t =
      thread::Builder::new().name("fs-close".into()).spawn(move || rx.into_iter().for_each(drop));
    t.ok().map(|_| tx)
  });

  // Full, or no thread: closed here.
  if let Some(tx) = tx {
    let _ = tx.try_send(h);
  }
}

/// A notification: a reply with no request (`unique` 0), its code in place of the error.
fn note(code: i32, parts: &[&[u8]]) -> Vec<u8> {
  let len = size_of::<abi::OutHeader>() + parts.iter().map(|x| x.len()).sum::<usize>();
  let h = abi::OutHeader { len: len as u32, error: code, unique: 0 };
  let mut v = abi::bytes(&h).to_vec();
  for x in parts {
    v.extend_from_slice(x);
  }

  v
}

/// Every name the guest cached is looked up again: for when changes went unseen.
pub fn inc_epoch() -> Vec<u8> {
  note(abi::NOTIFY_INC_EPOCH, &[])
}

/// The guest drops a node's attributes, and its pages or listing from `off` on: none with -1.
fn inval_inode(ino: u64, off: i64) -> Vec<u8> {
  let x = abi::NotifyInvalInodeOut { ino, off, len: 0 };
  note(abi::NOTIFY_INVAL_INODE, &[abi::bytes(&x)])
}

/// The guest drops `name` in the folder node `parent`, and inotify hears it was made: with
/// `flags`, INVAL_DIR for a folder's, INVAL_MODIFIED for a changed file's, INVAL_QUIET for nothing.
fn inval_entry(parent: u64, name: &[u8], flags: u32) -> Vec<u8> {
  let x = abi::NotifyInvalEntryOut { parent, namelen: name.len() as u32, flags };
  note(abi::NOTIFY_INVAL_ENTRY, &[abi::bytes(&x), name, &[0]])
}

/// The notes for the volume's name `stored` of a file the guest removed or renamed in the folder
/// node `parent` by another, `asked`, as another case: the entries by that name, which the
/// guest's kernel holds as another file's, go with nothing told.
fn unaliased(parent: u64, stored: &CStr, asked: &CStr) -> Vec<Vec<u8>> {
  let (stored, asked) = (stored.to_bytes(), asked.to_bytes());
  if stored == asked {
    return Vec::new();
  }

  let names = spellings(stored).into_iter().filter(|x| x != asked);
  names.map(|x| inval_entry(parent, &x, abi::INVAL_QUIET)).collect()
}

/// The guest drops `name` in the folder node `parent`, and inotify hears it was removed: with
/// `flags`, INVAL_DIR for a folder's.
fn deleted(parent: u64, name: &[u8], flags: u32) -> Vec<u8> {
  let x = abi::NotifyDeleteOut { parent, child: 0, namelen: name.len() as u32, padding: flags };
  note(abi::NOTIFY_DELETE, &[abi::bytes(&x), name, &[0]])
}

/// Whether two paths are one name on every volume: alike but for the normalization.
fn same_name(a: &[u8], b: &[u8]) -> bool {
  a == b || mac::decomposed(a) == mac::decomposed(b)
}

/// Whether the Mac's change of a name reaches the guest's spelling `name` (`spellings`): in
/// either normalization.
fn noted(name: &[u8]) -> bool {
  name.is_ascii() || mac::composed(name) == name || mac::decomposed(name) == name
}

/// Whether the Mac's notes of the volume's name `stored` reach the guest's `name` for it, which
/// a lookup may trust as long as a name: not in another case, nor mixed, as APFS keeps a name
/// only if made so; as stored, they go by it on exFAT and FAT.
fn reached(name: &[u8], stored: &[u8]) -> bool {
  name == stored || noted(name) && same_name(name, stored)
}

/// `name` and its other normalizations, by each of which the guest finds the file.
fn spellings(name: &[u8]) -> Vec<Vec<u8>> {
  let mut out = vec![name.to_vec()];
  if !name.is_ascii() {
    for x in [mac::composed(name), mac::decomposed(name)] {
      if !out.contains(&x) {
        out.push(x);
      }
    }
  }

  out
}

/// Whether the volume of `st`, found at `path`, finds no path by inode: `fsgetpath` can't there
/// (ENOTSUP on exFAT and FAT). None for what tells nothing: a file renamed or removed meanwhile,
/// or an error that may pass.
fn finds_no_path(st: &Stat, path: &[u8]) -> Option<bool> {
  match mac::path(st.dev, st.ino) {
    Ok(x) if x.as_bytes() == path => Some(false),
    Err(e) if matches!(e.raw_os_error(), Some(libc::ENOTSUP | libc::EOPNOTSUPP)) => Some(true),
    _ => None,
  }
}

/// The node of `found` if it is the file of `st`: on a volume found by path, while the node's
/// path holds that file, looked at outside the nodes' lock, as a slow volume would hold up every
/// request.
fn checked(found: Found, st: &Stat) -> Option<u64> {
  let (id, path) = found?;
  let same = |x: Stat| (x.dev, x.ino) == (st.dev, st.ino);
  path.is_none_or(|x| lstat(&x).is_some_and(same)).then_some(id)
}

/// A path's directory and name: `/a/b` is `/a` and `b`, `/a` is `/` and `a`.
fn split(path: &[u8]) -> Option<(&[u8], &[u8])> {
  let cut = path.iter().rposition(|&x| x == b'/')?;
  Some((&path[..cut.max(1)], &path[cut + 1..]))
}

fn lstat(path: &[u8]) -> Option<Stat> {
  mac::lstat(&CString::new(path).ok()?).ok()
}

/// Whether a request changes what a listing tells of files: their names or attributes.
fn changes(h: &abi::InHeader, args: &[u8]) -> bool {
  match h.opcode {
    abi::SETATTR
    | abi::SYMLINK
    | abi::MKNOD
    | abi::MKDIR
    | abi::UNLINK
    | abi::RMDIR
    | abi::RENAME
    | abi::RENAME2
    | abi::LINK
    | abi::WRITE
    | abi::CREATE
    | abi::COPY_FILE_RANGE
    | abi::COPY_FILE_RANGE_64 => true,
    // Linux's O_TRUNC, or the set-id bits killed.
    abi::OPEN => arg::<abi::OpenIn>(args, 0)
      .is_ok_and(|x| x.flags & 0o1000 != 0 || x.open_flags & abi::OPEN_KILL_SUIDGID != 0),
    _ => false,
  }
}

fn arg<T: Pod>(args: &[u8], at: usize) -> Result<T, i32> {
  args.get(at..).and_then(abi::read).ok_or(EINVAL)
}

/// `args` zero-padded to `len`, for a struct the kernel sends in a shorter form.
fn pad(args: &[u8], len: usize) -> Vec<u8> {
  let mut v = args.to_vec();
  if v.len() < len {
    v.resize(len, 0);
  }

  v
}

/// A NUL-terminated string at `at`, and where what follows it starts.
fn cstr(args: &[u8], at: usize) -> Result<(&CStr, usize), i32> {
  let rest = args.get(at..).ok_or(EINVAL)?;
  let s = CStr::from_bytes_until_nul(rest).map_err(|_| EINVAL)?;
  Ok((s, at + s.to_bytes().len() + 1))
}

/// A name in a directory: one component, never `.` or `..`.
fn name(args: &[u8], at: usize) -> Result<(&CStr, usize), i32> {
  let (s, next) = cstr(args, at)?;
  let b = s.to_bytes();
  if b.is_empty() || b == b"." || b == b".." || b.contains(&b'/') {
    return Err(EINVAL);
  }

  Ok((s, next))
}

/// An extended attribute macOS keeps to itself: the guest neither sees nor changes it.
fn hidden(name: &[u8]) -> bool {
  name.starts_with(b"com.apple.")
}

/// The node, if its class lets the guest change it: EROFS where read-only, traverse-only or
/// hidden.
fn read_write(n: Node) -> Result<Node, i32> {
  match n.place.class {
    Class::Rw => Ok(n),
    _ => Err(EROFS),
  }
}

/// ESTALE for a node's path that leads nowhere: its file is gone, removed or moved away, or a
/// symlink stands where a folder on the way was.
fn gone(e: i32) -> i32 {
  match e {
    ENOENT | ENOTDIR | ELOOP => ESTALE,
    x => x,
  }
}

fn open(path: &CStr, flags: i32) -> Result<OwnedFd, i32> {
  // No symlink anywhere on the way: one planted in a directory between `fsgetpath` and here
  // would lead out of the share.
  let flags = flags | libc::O_NOFOLLOW_ANY | libc::O_CLOEXEC;
  // SAFETY: a NUL-terminated path.
  let fd = unsafe { libc::open(path.as_ptr(), flags) };
  if fd < 0 {
    return Err(match os() {
      ELOOP => ESTALE, // a symlink where the file was
      x => x,
    });
  }

  // SAFETY: a descriptor open just returned.
  Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// `fd`, opened as `st`, if it is a regular file or a directory; blocking again unless `flags`
/// asked otherwise, when opened with O_NONBLOCK added. Anything else the guest knows as another
/// file: ESTALE has it look the name up again.
fn plain(fd: OwnedFd, st: &Stat, flags: i32) -> Result<OwnedFd, i32> {
  if st.kind() != S_IFREG && st.kind() != S_IFDIR {
    return Err(ESTALE);
  }

  let off: libc::c_int = 0;
  // SAFETY: FIONBIO reads one int, on an open file.
  if flags & (libc::O_NONBLOCK | libc::O_DIRECTORY) == 0
    && unsafe { libc::ioctl(fd.as_raw_fd(), libc::FIONBIO, &off) } != 0
  {
    return Err(os());
  }

  Ok(fd)
}

/// Makes `name` in `dir` as MKNOD asks. The Mac user may make no devices; a regular file, a
/// FIFO and a socket's file it may.
fn mknod(dir: RawFd, name: &CStr, mode: u32) -> Result<(), i32> {
  let perm = (mode & 0o7777) as u16;
  let r = match mode & S_IFMT {
    S_IFREG => {
      let flags = libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY | libc::O_CLOEXEC;
      // SAFETY: a NUL-terminated name in an open directory.
      let fd = unsafe { libc::openat(dir, name.as_ptr(), flags, perm as u32) };
      if fd >= 0 {
        // SAFETY: the descriptor openat just returned, closed once.
        unsafe { libc::close(fd) };
      }

      fd.min(0)
    }
    // SAFETY: as for S_IFREG.
    0o010000 => unsafe { libc::mkfifoat(dir, name.as_ptr(), perm) },
    0o140000 => return bind_at(dir, name, perm),
    _ => return Err(EPERM),
  };

  if r != 0 {
    return Err(os());
  }

  // SAFETY: as for S_IFREG. The mode as the guest asks, as in CREATE.
  unsafe { libc::fchmodat(dir, name.as_ptr(), perm, libc::AT_SYMLINK_NOFOLLOW) };
  Ok(())
}

unsafe extern "C" {
  /// libsystem_pthread, not in the SDK's headers: the calling thread's own working directory,
  /// the process's again for -1. macOS has no bindat().
  fn pthread_fchdir_np(fd: libc::c_int) -> libc::c_int;
  /// unistd.h: writes what the volume of `fd` holds in memory, as Linux's syncfs.
  fn fsync_volume_np(fd: libc::c_int, flags: libc::c_int) -> libc::c_int;
}

/// unistd.h: fsync_volume_np waits for the writes it starts.
const SYNC_VOLUME_WAIT: libc::c_int = 0x02;

/// A Unix socket's file, as bind() makes it: the guest's socket lives in the guest kernel, the
/// file only marks the name. Bound by the name alone from this thread's working directory, so a
/// long path doesn't matter and no symlink on the way is followed.
fn bind_at(dir: RawFd, name: &CStr, perm: u16) -> Result<(), i32> {
  let b = name.to_bytes();
  // SAFETY: sockaddr_un is integers and bytes, all zero a valid value.
  let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
  if b.len() >= addr.sun_path.len() {
    return Err(ENAMETOOLONG);
  }

  addr.sun_family = libc::AF_UNIX as u8;
  for (d, s) in addr.sun_path.iter_mut().zip(b) {
    *d = *s as libc::c_char;
  }

  // SAFETY: a fresh socket, bound once to a NUL-terminated name in this thread's working
  // directory, which goes back to the process's before returning; then closed.
  unsafe {
    let s = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0);
    if s < 0 {
      return Err(os());
    }

    if pthread_fchdir_np(dir) != 0 {
      let e = os();
      libc::close(s);
      return Err(e);
    }

    let len = size_of::<libc::sockaddr_un>() as libc::socklen_t;
    let r = libc::bind(s, (&addr as *const libc::sockaddr_un).cast(), len);
    let e = os();
    pthread_fchdir_np(-1);
    libc::close(s);
    if r != 0 {
      return Err(e);
    }

    libc::fchmodat(dir, name.as_ptr(), perm, libc::AT_SYMLINK_NOFOLLOW);
  }

  Ok(())
}

/// Clears setuid, and setgid on a group-executable file, as Linux does on a write by another.
fn kill_suidgid(fd: RawFd) {
  let Ok(st) = mac::fstat(fd) else { return };
  let mode = killed(st.mode);
  if mode != st.mode & 0o7777 {
    // SAFETY: fchmod on an open file.
    unsafe { libc::fchmod(fd, mode as u16) };
  }
}

/// `mode`'s permissions with setuid cleared, and setgid if group-executable.
fn killed(mode: u32) -> u32 {
  let mut mode = mode & 0o7777 & !0o4000;
  if mode & 0o010 != 0 {
    mode &= !0o2000;
  }

  mode
}

/// The times SETATTR sets: UTIME_OMIT for those it leaves, UTIME_NOW for "now".
fn times(x: &abi::SetattrIn) -> [libc::timespec; 2] {
  let one = |set: u32, now: u32, sec: u64, nsec: u32| match () {
    _ if x.valid & set == 0 => libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_OMIT },
    _ if x.valid & now != 0 => libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_NOW },
    _ => libc::timespec { tv_sec: sec as i64, tv_nsec: nsec as i64 },
  };
  [
    one(abi::FATTR_ATIME, abi::FATTR_ATIME_NOW, x.atime, x.atimensec),
    one(abi::FATTR_MTIME, abi::FATTR_MTIME_NOW, x.mtime, x.mtimensec),
  ]
}

/// A file's attributes as the guest sees them: owned by root, whom the Mac user stands for.
fn attr(st: &Stat) -> abi::Attr {
  abi::Attr {
    ino: st.ino,
    size: st.size,
    blocks: st.blocks,
    atime: st.atime.0 as u64,
    mtime: st.mtime.0 as u64,
    ctime: st.ctime.0 as u64,
    atimensec: st.atime.1,
    mtimensec: st.mtime.1,
    ctimensec: st.ctime.1,
    mode: st.mode,
    nlink: st.nlink,
    uid: 0,
    gid: 0,
    rdev: st.rdev,
    blksize: st.blksize,
    flags: 0,
  }
}

#[cfg(test)]
mod tests {
  use std::os::unix::ffi::OsStrExt;
  use std::path::PathBuf;

  use super::*;

  const BASE: u64 = 0x4000_0000;
  const OUT: u64 = BASE + (1 << 20);

  /// A server on a temporary folder, and guest memory to pass it requests through.
  struct T {
    mem: Mem,
    s: Server,
    dir: PathBuf,
    unique: u64,
  }

  impl T {
    fn new(name: &str) -> T {
      T::with(name, &[], Rules::new(false))
    }

    /// A server on a folder with `files` in it (a name ending in `/` a folder), and `rules`.
    fn with(name: &str, files: &[&str], rules: Rules) -> T {
      T::on(&std::env::temp_dir(), name, files, rules)
    }

    /// As `with`, in `base`, maybe on another volume.
    fn on(base: &Path, name: &str, files: &[&str], rules: Rules) -> T {
      let dir = base.join(format!("lodka-fs-{name}-{}", std::process::id()));
      let _ = std::fs::remove_dir_all(&dir);
      std::fs::create_dir_all(&dir).unwrap();
      for x in files {
        let path = dir.join(x);
        let folder = if x.ends_with('/') { path.as_path() } else { path.parent().unwrap() };
        std::fs::create_dir_all(folder).unwrap();
        if !x.ends_with('/') {
          std::fs::write(&path, b"secret").unwrap();
        }
      }

      let s = Server::new(&dir, rules).unwrap();
      T { mem: Mem::new(BASE, 4 << 20).unwrap(), s, dir, unique: 0 }
    }

    /// Opens a node with Linux's `flags`: its handle, or the error.
    fn open(&mut self, node: u64, flags: u32) -> Result<u64, i32> {
      let (e, b) =
        self.call(abi::OPEN, node, abi::bytes(&abi::OpenIn { flags, open_flags: 0 }), 64);
      match e {
        0 => Ok(abi::read::<abi::OpenOut>(&b).unwrap().fh),
        e => Err(-e),
      }
    }

    /// The names a directory lists.
    fn list(&mut self, node: u64) -> Vec<String> {
      let (_, b) = self.call(abi::OPENDIR, node, abi::bytes(&abi::OpenIn::default()), 64);
      let fh = abi::read::<abi::OpenOut>(&b).unwrap().fh;
      let rd = abi::ReadIn { fh, offset: 0, size: 4096, ..Default::default() };
      let (_, b) = self.call(abi::READDIR, node, abi::bytes(&rd), 4096);
      let mut at = 0;
      let mut names = Vec::new();
      while at < b.len() {
        let d: abi::Dirent = abi::read(&b[at..]).unwrap();
        let from = at + size_of::<abi::Dirent>();
        names.push(String::from_utf8(b[from..from + d.namelen as usize].to_vec()).unwrap());
        at += abi::dirent_size(d.namelen as usize);
      }

      names.retain(|x| x != "." && x != "..");
      names.sort();
      names
    }

    /// Makes `name` in `parent` as each request that makes a name: the errors they give.
    fn make(&mut self, parent: u64, name: &str) -> [i32; 4] {
      let c = abi::CreateIn { flags: 0o102, mode: 0o100644, ..Default::default() }; // O_CREAT|O_RDWR
      let m = abi::MkdirIn { mode: 0o755, umask: 0 };
      let n = abi::MknodIn { mode: 0o100644, ..Default::default() };
      [
        self.call(abi::CREATE, parent, &cat(&[abi::bytes(&c), &z(name)]), 256).0,
        self.call(abi::MKDIR, parent, &cat(&[abi::bytes(&m), &z(name)]), 256).0,
        self.call(abi::MKNOD, parent, &cat(&[abi::bytes(&n), &z(name)]), 256).0,
        self.call(abi::SYMLINK, parent, &cat(&[&z(name), &z("x")]), 256).0,
      ]
    }

    fn rename(&mut self, from: u64, old: &str, to: u64, new: &str) -> i32 {
      let rn = abi::RenameIn { newdir: to };
      self.call(abi::RENAME, from, &cat(&[abi::bytes(&rn), &z(old), &z(new)]), 0).0
    }

    /// The path under the shared folder as FSEvents gives it.
    fn mac_path(&self, rel: &str) -> Vec<u8> {
      self.dir.canonicalize().unwrap().join(rel).as_os_str().as_bytes().to_vec()
    }

    /// Sends a request; returns the reply's error and body.
    fn call(&mut self, opcode: u32, nodeid: u64, args: &[u8], out: usize) -> (i32, Vec<u8>) {
      self.unique += 1;
      let len = size_of::<abi::InHeader>() + args.len();
      let h = abi::InHeader {
        len: len as u32,
        opcode,
        unique: self.unique,
        nodeid,
        ..Default::default()
      };
      self.mem.write(BASE, abi::bytes(&h)).unwrap();
      self.mem.write(BASE + size_of::<abi::InHeader>() as u64, args).unwrap();
      let chain =
        Chain { head: 0, read: vec![(BASE, len as u32)], write: vec![(OUT, 16 + out as u32)] };
      let n = self.s.serve(&self.mem, &chain) as usize;
      if n == 0 {
        return (0, Vec::new());
      }

      let mut rep = vec![0u8; n];
      self.mem.read(OUT, &mut rep).unwrap();
      let oh: abi::OutHeader = abi::read(&rep).unwrap();
      assert_eq!((oh.unique, oh.len as usize), (self.unique, n));
      (oh.error, rep[16..].to_vec())
    }

    fn lookup(&mut self, parent: u64, name: &str) -> Result<abi::EntryOut, i32> {
      let (e, b) = self.call(abi::LOOKUP, parent, &z(name), 256);
      match e {
        0 => Ok(abi::read(&b).unwrap()),
        e => Err(-e),
      }
    }
  }

  impl Drop for T {
    fn drop(&mut self) {
      let _ = std::fs::remove_dir_all(&self.dir);
    }
  }

  /// A name as the kernel sends it, NUL-terminated.
  fn z(s: &str) -> Vec<u8> {
    let mut v = s.as_bytes().to_vec();
    v.push(0);
    v
  }

  fn cat(parts: &[&[u8]]) -> Vec<u8> {
    parts.concat()
  }

  #[test]
  fn lookup_finds_names_as_the_volume_does() {
    let mut t = T::new("lookup");
    std::fs::write(t.dir.join("README.md"), b"hi").unwrap();
    let e = t.lookup(abi::ROOT_ID, "README.md").unwrap();
    assert_eq!((e.attr.size, e.attr.mode & S_IFMT), (2, S_IFREG));
    assert_eq!(t.lookup(abi::ROOT_ID, "nope").unwrap_err(), ENOENT);
    assert_eq!(t.lookup(abi::ROOT_ID, "..").unwrap_err(), EINVAL);

    // The longest names APFS takes, 255 characters of 3 bytes each.
    let long = "語".repeat(255);
    std::fs::write(t.dir.join(&long), b"").unwrap();
    assert!(t.lookup(abi::ROOT_ID, &long).is_ok());

    // The same file gets the same node, in another case too where the volume finds it so, asked
    // again each time; forgotten as often as looked up, it goes.
    let again = t.lookup(abi::ROOT_ID, "README.md").unwrap();
    assert_eq!(again.nodeid, e.nodeid);
    let lower = t.lookup(abi::ROOT_ID, "readme.md");
    if t.dir.join("readme.md").exists() {
      let lower = lower.unwrap();
      assert_eq!((lower.nodeid, lower.entry_valid, lower.entry_valid_nsec), (e.nodeid, 0, 0));
    } else {
      assert_eq!(lower.unwrap_err(), ENOENT);
    }

    let n = if t.dir.join("readme.md").exists() { 3 } else { 2 };
    t.call(abi::FORGET, e.nodeid, abi::bytes(&abi::ForgetIn { nlookup: n }), 0);
    assert!(t.s.node(e.nodeid).is_err());
  }

  #[test]
  fn create_write_read_rename() {
    let mut t = T::new("rw");
    let c = abi::CreateIn { flags: 2, mode: 0o100644, ..Default::default() }; // O_RDWR
    let (e, b) = t.call(abi::CREATE, abi::ROOT_ID, &cat(&[abi::bytes(&c), &z("a.txt")]), 256);
    assert_eq!(e, 0);
    let entry: abi::EntryOut = abi::read(&b).unwrap();
    let open: abi::OpenOut = abi::read(&b[size_of::<abi::EntryOut>()..]).unwrap();

    let w = abi::WriteIn { fh: open.fh, offset: 0, size: 5, ..Default::default() };
    let (e, b) = t.call(abi::WRITE, entry.nodeid, &cat(&[abi::bytes(&w), b"hello"]), 16);
    assert_eq!((e, abi::read::<abi::WriteOut>(&b).unwrap().size), (0, 5));

    let rd = abi::ReadIn { fh: open.fh, offset: 1, size: 100, ..Default::default() };
    let (e, b) = t.call(abi::READ, entry.nodeid, abi::bytes(&rd), 100);
    assert_eq!((e, b.as_slice()), (0, &b"ello"[..]));

    // A change of case.
    let rn = abi::RenameIn { newdir: abi::ROOT_ID };
    let (e, _) =
      t.call(abi::RENAME, abi::ROOT_ID, &cat(&[abi::bytes(&rn), &z("a.txt"), &z("A.txt")]), 0);
    assert_eq!(e, 0);
    assert_eq!(t.lookup(abi::ROOT_ID, "A.txt").unwrap().nodeid, entry.nodeid);
    assert_eq!(std::fs::read(t.dir.join("A.txt")).unwrap(), b"hello");
    assert_eq!(t.list(abi::ROOT_ID), ["A.txt"]);

    let ga = abi::GetattrIn::default();
    let (e, b) = t.call(abi::GETATTR, entry.nodeid, abi::bytes(&ga), 256);
    assert_eq!((e, abi::read::<abi::AttrOut>(&b).unwrap().attr.size), (0, 5));
    t.call(
      abi::RELEASE,
      entry.nodeid,
      abi::bytes(&abi::ReleaseIn { fh: open.fh, ..Default::default() }),
      0,
    );
  }

  /// A name in another case is the file the volume finds by it, as on Docker Desktop (compat.py's
  /// F12): `echo > readme` beside `Readme`, a clone with `Makefile` and `makefile`, a rename onto
  /// it. Never past the rules: hidden names stay so, and `ж` is not a read-only rule's `Ж`.
  #[test]
  fn names_in_another_case_are_the_files_they_find() {
    let mut rules = Rules::new(false);
    rules.home(Path::new(""));
    rules.add(Path::new("\u{416}"), true);
    let files = ["Readme", "Library/k", ".ssh/k", "\u{416}/f"];
    let mut t = T::with("case", &files, rules);
    if !t.dir.join("README").exists() {
      return; // a case-sensitive volume
    }

    let readme = t.lookup(abi::ROOT_ID, "Readme").unwrap().nodeid;
    let e = t.lookup(abi::ROOT_ID, "readme").unwrap();
    assert_eq!((e.nodeid, e.entry_valid), (readme, 0));
    let c = abi::CreateIn { flags: 0o1101, mode: 0o100644, ..Default::default() }; // O_TRUNC
    let (e, b) = t.call(abi::CREATE, abi::ROOT_ID, &cat(&[abi::bytes(&c), &z("readme")]), 256);
    assert_eq!(e, 0);
    let e: abi::EntryOut = abi::read(&b).unwrap();
    assert_eq!((e.nodeid, e.entry_valid), (readme, 0));
    assert_eq!(std::fs::read(t.dir.join("Readme")).unwrap(), b"");
    assert_eq!(t.list(abi::ROOT_ID), ["Readme", "\u{416}"]);

    // git's checkout: lstat finds makefile, unlink removes it, O_EXCL makes it anew.
    assert_eq!(t.call(abi::UNLINK, abi::ROOT_ID, &z("readme"), 0).0, 0);
    let c = abi::CreateIn { flags: 0o301, mode: 0o100644, ..Default::default() }; // O_EXCL
    let (e, _) = t.call(abi::CREATE, abi::ROOT_ID, &cat(&[abi::bytes(&c), &z("readme")]), 256);
    assert_eq!(e, 0);
    assert_eq!(t.list(abi::ROOT_ID), ["readme", "\u{416}"]);
    let (e, _) = t.call(abi::CREATE, abi::ROOT_ID, &cat(&[abi::bytes(&c), &z("README")]), 256);
    assert_eq!(e, -EEXIST);

    // Renamed onto by the volume's name, as APFS keeps it.
    std::fs::write(t.dir.join("x"), b"x").unwrap();
    assert_eq!(t.rename(abi::ROOT_ID, "x", abi::ROOT_ID, "README"), 0);
    assert_eq!(t.list(abi::ROOT_ID), ["readme", "\u{416}"]);
    assert_eq!(std::fs::read(t.dir.join("readme")).unwrap(), b"x");

    // Another case of it is a name to rename to (ATTR_ALIAS, guest/patches): a change of case,
    // as on the Mac, with RENAME_NOREPLACE too, as coreutils' mv tries first.
    let alias = |t: &mut T, x| t.lookup(abi::ROOT_ID, x).unwrap().attr.flags & abi::ATTR_ALIAS;
    assert_eq!((alias(&mut t, "README"), alias(&mut t, "readme")), (abi::ATTR_ALIAS, 0));
    let rn = abi::Rename2In { newdir: abi::ROOT_ID, flags: 1, padding: 0 };
    let args = cat(&[abi::bytes(&rn), &z("readme"), &z("README")]);
    assert_eq!(t.call(abi::RENAME2, abi::ROOT_ID, &args, 0).0, 0);
    assert_eq!(t.list(abi::ROOT_ID), ["README", "\u{416}"]);
    assert_eq!(t.rename(abi::ROOT_ID, "README", abi::ROOT_ID, "readme"), 0);

    for x in ["library", "LIBRARY", ".SSH", "\u{436}"] {
      assert_eq!(t.lookup(abi::ROOT_ID, x).unwrap_err(), ENOENT, "{x}");
    }

    let ro = t.lookup(abi::ROOT_ID, "\u{416}").unwrap().nodeid;
    assert_eq!(t.lookup(ro, "F").unwrap().nodeid, t.lookup(ro, "f").unwrap().nodeid);
    assert_eq!(t.make(abi::ROOT_ID, "\u{436}"), [-EROFS; 4]);
    assert_eq!(t.make(ro, "F"), [-EROFS; 4]);
    assert_eq!(t.call(abi::UNLINK, abi::ROOT_ID, &z("LIBRARY"), 0).0, -ENOENT);
    assert_eq!(t.call(abi::RMDIR, abi::ROOT_ID, &z("\u{436}"), 0).0, -EROFS);
    assert_eq!(t.call(abi::UNLINK, ro, &z("F"), 0).0, -EROFS);
    assert_eq!(t.rename(abi::ROOT_ID, "readme", abi::ROOT_ID, "\u{436}"), -EROFS);
    assert_eq!(t.rename(abi::ROOT_ID, "readme", abi::ROOT_ID, "library"), -EACCES);
    assert_eq!(std::fs::read(t.dir.join("\u{416}/f")).unwrap(), b"secret");
  }

  #[test]
  fn readdirplus_lists_with_attributes() {
    let mut t = T::new("readdir");
    std::fs::create_dir(t.dir.join("sub")).unwrap();
    std::fs::write(t.dir.join("f"), b"12345").unwrap();
    std::os::unix::fs::symlink("f", t.dir.join("l")).unwrap();
    let (e, b) = t.call(abi::OPENDIR, abi::ROOT_ID, abi::bytes(&abi::OpenIn::default()), 64);
    assert_eq!(e, 0);
    let fh = abi::read::<abi::OpenOut>(&b).unwrap().fh;

    let rd = abi::ReadIn { fh, offset: 0, size: 4096, ..Default::default() };
    let (e, b) = t.call(abi::READDIRPLUS, abi::ROOT_ID, abi::bytes(&rd), 4096);
    assert_eq!(e, 0);
    let mut at = 0;
    let mut got = Vec::new();
    while at < b.len() {
      let entry: abi::EntryOut = abi::read(&b[at..]).unwrap();
      let d: abi::Dirent = abi::read(&b[at + size_of::<abi::EntryOut>()..]).unwrap();
      let from = at + size_of::<abi::EntryOut>() + size_of::<abi::Dirent>();
      let name = String::from_utf8(b[from..from + d.namelen as usize].to_vec()).unwrap();
      got.push((name, entry.attr.size, entry.nodeid != 0));
      at += abi::direntplus_size(d.namelen as usize);
    }

    got.sort();
    let names: Vec<_> = got.iter().map(|x| x.0.as_str()).collect();
    assert_eq!(names, [".", "..", "f", "l", "sub"]);
    assert_eq!(got[2], ("f".into(), 5, true));
    assert!(!got[0].2, "no lookup for `.`");

    // Read on from the last offset: nothing left.
    let rd = abi::ReadIn { fh, offset: 5, size: 4096, ..Default::default() };
    let (e, b) = t.call(abi::READDIR, abi::ROOT_ID, abi::bytes(&rd), 4096);
    assert_eq!((e, b.len()), (0, 0));
  }

  /// The INIT a kernel that offers `flags` sends.
  fn init(t: &mut T, flags: u64) -> i32 {
    let x = abi::InitIn {
      major: abi::KERNEL_VERSION,
      minor: abi::KERNEL_MINOR_VERSION,
      flags: flags as u32,
      flags2: (flags >> 32) as u32,
      ..Default::default()
    };
    t.call(abi::INIT, 0, abi::bytes(&x), 256).0
  }

  /// The names a READDIR at `offset` gives, each with its offset.
  fn read_dir(t: &mut T, node: u64, offset: u64, size: u32) -> Vec<(u64, String)> {
    let rd = abi::ReadIn { offset, size, ..Default::default() };
    let (e, b) = t.call(abi::READDIR, node, abi::bytes(&rd), size as usize);
    assert_eq!(e, 0);
    let (mut at, mut names) = (0, Vec::new());
    while at < b.len() {
      let d: abi::Dirent = abi::read(&b[at..]).unwrap();
      let from = at + size_of::<abi::Dirent>();
      names.push((d.off, String::from_utf8(b[from..from + d.namelen as usize].to_vec()).unwrap()));
      at += abi::dirent_size(d.namelen as usize);
    }

    names
  }

  /// While FSEvents is watched, a kernel that can open directories with no request is told so:
  /// it lists by the node alone, and syncs a directory by it.
  #[test]
  fn folders_open_with_no_opendir() {
    use std::os::unix::fs::PermissionsExt;

    let mut t = T::with("no-opendir", &["d/f", "u/"], Rules::new(false));
    let d = t.lookup(abi::ROOT_ID, "d").unwrap().nodeid;
    let u = t.lookup(abi::ROOT_ID, "u").unwrap().nodeid;
    let mode = |m| std::fs::Permissions::from_mode(m);
    std::fs::set_permissions(t.dir.join("u"), mode(0o300)).unwrap();
    assert_eq!(init(&mut t, abi::NO_OPENDIR_SUPPORT), 0);

    // Not watched: opened as a check, as by a kernel that can't.
    assert_eq!(open_fh(&mut t, abi::OPENDIR, d, 0), Ok(0));
    assert_eq!(open_fh(&mut t, abi::OPENDIR, u, 0), Err(EACCES));
    t.s.watched();
    assert_eq!(open_fh(&mut t, abi::OPENDIR, d, 0), Err(ENOSYS));
    assert_eq!(open_fh(&mut t, abi::OPENDIR, u, 0), Err(ENOSYS));

    let names: Vec<_> = read_dir(&mut t, d, 0, 4096).into_iter().map(|x| x.1).collect();
    assert_eq!(names, [".", "..", "f"]);
    assert_eq!(read_dir(&mut t, d, 3, 4096), []);
    // One the user may not read is refused at its listing.
    let rd = abi::ReadIn { size: 4096, ..Default::default() };
    assert_eq!(t.call(abi::READDIR, u, abi::bytes(&rd), 4096).0, -EACCES);
    std::fs::set_permissions(t.dir.join("u"), mode(0o755)).unwrap();
    let fs = abi::FsyncIn::default();
    assert_eq!(t.call(abi::FSYNCDIR, d, abi::bytes(&fs), 0).0, 0);

    // A kernel that can't is never told ENOSYS.
    assert_eq!(init(&mut t, 0), 0);
    assert_eq!(open_fh(&mut t, abi::OPENDIR, d, 0), Ok(0));
  }

  /// Two readers of one folder in turn, each in small pieces and on from an entry before its
  /// last reply's end, as when the reader's buffer filled: each lists every name once, from a
  /// listing of its own.
  #[test]
  fn readers_of_one_folder_list_in_turn() {
    let mut t = T::new("two-readers");
    for i in 0..300 {
      std::fs::write(t.dir.join(format!("f{i:03}")), b"").unwrap();
    }

    let (mut a, mut b) = (Vec::new(), Vec::new());
    let (mut at_a, mut at_b) = (0, 0);
    loop {
      let x = read_dir(&mut t, abi::ROOT_ID, at_a, 512);
      // The reader took all but the last two.
      let took = x.len().saturating_sub(2).max(x.len().min(1));
      a.extend(x[..took].iter().cloned());
      at_a = a.last().map_or(at_a, |x| x.0);
      let y = read_dir(&mut t, abi::ROOT_ID, at_b, 1024);
      b.extend(y.iter().cloned());
      at_b = b.last().map_or(at_b, |x| x.0);
      if x.is_empty() && y.is_empty() {
        break;
      }

      assert!(t.s.lists.lock().unwrap().len() <= 2, "a listing opened again");
    }

    for x in [a, b] {
      let mut names: Vec<_> = x.into_iter().map(|x| x.1).collect();
      assert_eq!(names.len(), 302);
      names.sort();
      names.dedup();
      assert_eq!(names.len(), 302);
    }

    assert!(t.s.lists.lock().unwrap().is_empty());
  }

  /// A folder the guest knows drops its listing, which the guest keeps across opens, when it
  /// moves or its mode changes on the Mac, also to a hidden name; not for other changes.
  #[test]
  fn moved_folders_drop_their_listing() {
    let mut rules = Rules::new(false);
    rules.home(Path::new(""));
    let mut t = T::with("relist", &["d/", "e/", "u/"], rules);
    let d = t.lookup(abi::ROOT_ID, "d").unwrap().nodeid;
    let e = t.lookup(abi::ROOT_ID, "e").unwrap().nodeid;
    let inodes = |n: &[Vec<u8>]| {
      let x = n
        .iter()
        .filter(|x| abi::read::<abi::OutHeader>(x).unwrap().error == abi::NOTIFY_INVAL_INODE);
      let x = x.map(|x| abi::read::<abi::NotifyInvalInodeOut>(&x[16..]).unwrap());
      x.map(|x| (x.ino, x.off)).collect::<Vec<_>>()
    };

    assert_eq!(inodes(&t.s.changed_at(&t.mac_path("d"), 0x400 | 0x20000)), [(d, 0)]);
    assert_eq!(inodes(&t.s.changed_at(&t.mac_path("d"), 0x8000 | 0x20000)), [(d, -1)]);
    std::fs::rename(t.dir.join("d"), t.dir.join("d2")).unwrap();
    assert_eq!(inodes(&t.s.changed_at(&t.mac_path("d2"), 0x800 | 0x20000)), [(d, 0)]);
    std::fs::rename(t.dir.join("e"), t.dir.join(".e")).unwrap();
    assert_eq!(inodes(&t.s.changed_at(&t.mac_path(".e"), 0x800 | 0x20000)), [(e, 0)]);
    // Nothing of one it doesn't know.
    std::fs::rename(t.dir.join("u"), t.dir.join(".u")).unwrap();
    assert!(t.s.changed_at(&t.mac_path(".u"), 0x800 | 0x20000).is_empty());
  }

  #[test]
  fn mkdir_symlink_unlink_setattr() {
    let mut t = T::new("ops");
    let m = abi::MkdirIn { mode: 0o755, umask: 0 };
    let (e, b) = t.call(abi::MKDIR, abi::ROOT_ID, &cat(&[abi::bytes(&m), &z("d")]), 256);
    assert_eq!(e, 0);
    let d: abi::EntryOut = abi::read(&b).unwrap();
    assert_eq!(d.attr.mode & S_IFMT, S_IFDIR);

    let (e, b) = t.call(abi::SYMLINK, d.nodeid, &cat(&[&z("link"), &z("../x")]), 256);
    assert_eq!(e, 0);
    let l: abi::EntryOut = abi::read(&b).unwrap();
    let (e, b) = t.call(abi::READLINK, l.nodeid, &[], 256);
    assert_eq!((e, b.as_slice()), (0, &b"../x"[..]));

    std::fs::write(t.dir.join("d/f"), b"0123456789").unwrap();
    let f = t.lookup(d.nodeid, "f").unwrap();
    let sa = abi::SetattrIn {
      valid: abi::FATTR_SIZE | abi::FATTR_MODE,
      size: 3,
      mode: 0o600,
      ..Default::default()
    };
    let (e, b) = t.call(abi::SETATTR, f.nodeid, abi::bytes(&sa), 256);
    assert_eq!(e, 0);
    let a: abi::AttrOut = abi::read(&b).unwrap();
    assert_eq!((a.attr.size, a.attr.mode & 0o7777), (3, 0o600));

    let (e, _) = t.call(abi::UNLINK, d.nodeid, &z("f"), 0);
    assert_eq!(e, 0);
    // The file is gone, so its node is stale.
    let (e, _) = t.call(abi::GETATTR, f.nodeid, abi::bytes(&abi::GetattrIn::default()), 256);
    assert_eq!(e, -ESTALE);
    let (e, _) = t.call(abi::RMDIR, abi::ROOT_ID, &z("d"), 0);
    assert_eq!(e, -39, "ENOTEMPTY in Linux's numbers");
  }

  #[test]
  fn xattrs_hide_apple_names() {
    let mut t = T::new("xattr");
    std::fs::write(t.dir.join("f"), b"").unwrap();
    let f = t.lookup(abi::ROOT_ID, "f").unwrap();
    let sx = abi::SetxattrIn { size: 3, flags: 0, ..Default::default() };
    let args = cat(&[&abi::bytes(&sx)[..abi::COMPAT_SETXATTR_IN_SIZE], &z("user.a"), b"abc"]);
    assert_eq!(t.call(abi::SETXATTR, f.nodeid, &args, 0).0, 0);
    let p = CString::new(t.dir.join("f").as_os_str().as_bytes()).unwrap();
    // SAFETY: NUL-terminated strings and a 1-byte value.
    unsafe {
      libc::setxattr(p.as_ptr(), c"com.apple.test".as_ptr(), b"x".as_ptr().cast(), 1, 0, 0)
    };

    // The size the guest is told, then a list of that size.
    let gx = abi::GetxattrIn { size: 0, padding: 0 };
    let (e, b) = t.call(abi::LISTXATTR, f.nodeid, abi::bytes(&gx), 100);
    assert_eq!((e, abi::read::<abi::GetxattrOut>(&b).unwrap().size), (0, 7));
    let gx = abi::GetxattrIn { size: 7, padding: 0 };
    let (e, b) = t.call(abi::LISTXATTR, f.nodeid, abi::bytes(&gx), 100);
    assert_eq!((e, b.as_slice()), (0, &b"user.a\0"[..]));
    let gx = abi::GetxattrIn { size: 100, padding: 0 };
    let (e, b) = t.call(abi::GETXATTR, f.nodeid, &cat(&[abi::bytes(&gx), &z("user.a")]), 100);
    assert_eq!((e, b.as_slice()), (0, &b"abc"[..]));
    let (e, _) =
      t.call(abi::GETXATTR, f.nodeid, &cat(&[abi::bytes(&gx), &z("com.apple.test")]), 100);
    assert_eq!(e, -ENODATA);
  }

  #[test]
  fn mac_changes_become_notifications() {
    let mut t = T::new("changed");
    std::fs::write(t.dir.join("f"), b"1").unwrap();
    let f = t.lookup(abi::ROOT_ID, "f").unwrap();
    let root = t.dir.canonicalize().unwrap();
    let path = |name: &str| root.join(name).as_os_str().as_bytes().to_vec();
    let code =
      |x: &[u8]| abi::read::<abi::OutHeader>(x).map(|h| (h.error, h.len as usize, h.unique));

    // Contents changed: the file's node, its pages too.
    let n = t.s.changed_at(&path("f"), 0x1000);
    assert_eq!(n.len(), 1);
    assert_eq!(code(&n[0]), Some((abi::NOTIFY_INVAL_INODE, 16 + 24, 0)));
    let x: abi::NotifyInvalInodeOut = abi::read(&n[0][16..]).unwrap();
    assert_eq!((x.ino, x.off), (f.nodeid, 0));

    // A name made in a directory the guest knows; one in a directory it doesn't, nothing.
    std::fs::write(t.dir.join("g"), b"").unwrap();
    let n = t.s.changed_at(&path("g"), 0x100);
    assert_eq!(code(&n[0]).unwrap().0, abi::NOTIFY_INVAL_ENTRY);
    let x: abi::NotifyInvalEntryOut = abi::read(&n[0][16..]).unwrap();
    assert_eq!((x.parent, x.namelen, &n[0][32..]), (abi::ROOT_ID, 1, &b"g\0"[..]));

    // Its contents changed, not looked up yet: only inotify hears; made and written, both.
    let n = t.s.changed_at(&path("g"), 0x1000);
    let x: abi::NotifyInvalEntryOut = abi::read(&n[0][16..]).unwrap();
    assert_eq!((n.len(), x.flags), (1, abi::INVAL_MODIFIED));
    assert_eq!(t.s.changed_at(&path("g"), 0x1100).len(), 2);
    t.lookup(abi::ROOT_ID, "g").unwrap();
    let n = t.s.changed_at(&path("g"), 0x1100);
    assert_eq!((n.len(), code(&n[0]).unwrap().0), (1, abi::NOTIFY_INVAL_INODE));
    assert_eq!(t.s.changed_at(&path("g"), 0x800).len(), 2);
    std::fs::create_dir(t.dir.join("d")).unwrap();
    std::fs::write(t.dir.join("d/h"), b"").unwrap();
    assert!(t.s.changed_at(&path("d/h"), 0x100).is_empty());

    // A name removed; events lost.
    std::fs::remove_file(t.dir.join("f")).unwrap();
    let n = t.s.changed_at(&path("f"), 0x200);
    assert_eq!(code(&n[0]).unwrap().0, abi::NOTIFY_DELETE);
    assert_eq!(code(&t.s.changed_at(&path("f"), 0x1)[0]).unwrap(), (abi::NOTIFY_INC_EPOCH, 16, 0));
  }

  /// A name, there or missing, is cached only in a spelling the Mac's notes of it reach, either
  /// normalization: one mixed (`é` and `o` with U+0308) would stay as it was once the Mac made or
  /// removed it.
  #[test]
  fn names_are_cached_as_the_mac_notes_them() {
    let mut t = T::new("noted-spelling");
    t.s.watched();
    for x in ["a", "\u{e9}-\u{f6}", "e\u{301}-o\u{308}"] {
      let e = t.lookup(abi::ROOT_ID, x).map(|x| (x.nodeid, x.entry_valid > 0));
      assert_eq!(e, Ok((0, true)), "{x}");
    }

    assert_eq!(t.lookup(abi::ROOT_ID, "\u{e9}-o\u{308}").map(|x| x.nodeid), Err(ENOENT));
    std::fs::write(t.dir.join("\u{e9}-\u{f6}"), b"").unwrap();
    assert!(t.lookup(abi::ROOT_ID, "\u{e9}-\u{f6}").unwrap().entry_valid > 0);
    assert_eq!(t.lookup(abi::ROOT_ID, "\u{e9}-o\u{308}").unwrap().entry_valid, 0);
  }

  /// The guest finds a name in either normalization: the Mac's change of it reaches both, as
  /// the guest may have looked it up, or found it missing, by either.
  #[test]
  fn mac_changes_reach_names_in_any_normalization() {
    let t = T::new("changed-spelling");
    let path = t.mac_path("e\u{301}");
    let names = |n: &[Vec<u8>], code: i32, at: usize| -> Vec<String> {
      let n = n.iter().filter(|x| abi::read::<abi::OutHeader>(x).unwrap().error == code);
      n.map(|x| String::from_utf8(x[at..x.len() - 1].to_vec()).unwrap()).collect()
    };

    std::fs::write(t.dir.join("e\u{301}"), b"").unwrap();
    let n = t.s.changed_at(&path, 0x100);
    assert_eq!(names(&n, abi::NOTIFY_INVAL_ENTRY, 32), ["e\u{301}", "\u{e9}"]);
    std::fs::remove_file(t.dir.join("e\u{301}")).unwrap();
    let n = t.s.changed_at(&path, 0x200);
    assert_eq!(names(&n, abi::NOTIFY_DELETE, 40), ["e\u{301}", "\u{e9}"]);
  }

  #[test]
  fn opens_tell_what_changed_on_the_mac() {
    let mut t = T::new("opens");
    std::fs::write(t.dir.join("f"), b"1").unwrap();
    let f = t.lookup(abi::ROOT_ID, "f").unwrap().nodeid;
    let open = |t: &mut T| {
      let (_, b) = t.call(abi::OPEN, f, abi::bytes(&abi::OpenIn { flags: 0, open_flags: 0 }), 64);
      abi::read::<abi::OpenOut>(&b).unwrap().open_flags
    };

    // As looked up, the guest's caches are good; changed since, its attributes are stale until
    // it gets them again.
    assert_eq!(open(&mut t), abi::FOPEN_KEEP_CACHE);
    std::fs::write(t.dir.join("f"), b"22").unwrap();
    assert_eq!(open(&mut t), abi::FOPEN_INVAL_ATTR);
    t.call(abi::GETATTR, f, abi::bytes(&abi::GetattrIn::default()), 128);
    assert_eq!(open(&mut t), abi::FOPEN_KEEP_CACHE);
  }

  #[test]
  fn home_hides_library_and_dot_names() {
    let mut rules = Rules::new(false);
    rules.home(Path::new(""));
    let files = [".ssh/id_ed25519", ".zshrc", "Library/Keychains/k", "Code/a"];
    let mut t = T::with("home", &files, rules);
    for x in [".ssh", ".zshrc", ".ZSHRC", "Library", "library"] {
      assert_eq!(t.lookup(abi::ROOT_ID, x).unwrap_err(), ENOENT, "{x}");
    }

    assert_eq!(t.list(abi::ROOT_ID), ["Code"]);
    assert_eq!(t.make(abi::ROOT_ID, ".newdot"), [-EACCES; 4]);
    assert_eq!(t.make(abi::ROOT_ID, "LIBRARY"), [-EACCES; 4]);
    assert!(!t.dir.join(".newdot").exists());

    // Neither removed nor moved where the guest could read it, by any spelling.
    let code = t.lookup(abi::ROOT_ID, "Code").unwrap().nodeid;
    for x in [".zshrc", ".ZSHRC"] {
      assert_eq!(t.call(abi::UNLINK, abi::ROOT_ID, &z(x), 0).0, -ENOENT);
      assert_eq!(t.rename(abi::ROOT_ID, x, code, "z"), -ENOENT);
    }

    assert_eq!(t.call(abi::RMDIR, abi::ROOT_ID, &z("Library"), 0).0, -ENOENT);
    assert_eq!(t.rename(code, "a", abi::ROOT_ID, ".a"), -EACCES);
    assert_eq!(std::fs::read(t.dir.join(".zshrc")).unwrap(), b"secret");

    // A folder that is seen works as before.
    assert_eq!(t.make(code, "new")[0], 0);
    assert_eq!(t.rename(code, "a", abi::ROOT_ID, "b"), 0);
    assert_eq!(t.list(code), ["new"]);

    // The Mac's changes to what is hidden are not the guest's to hear of.
    assert!(t.s.changed_at(&t.mac_path(".zshrc"), 0x1000).is_empty());
    assert!(t.s.changed_at(&t.mac_path(".ssh/id_ed25519"), 0x100).is_empty());
    assert!(t.s.changed_at(&t.mac_path("Library/Keychains"), 0x100).is_empty());
    assert!(!t.s.changed_at(&t.mac_path("b"), 0x100).is_empty());
  }

  #[test]
  fn ioctls_answered_on_their_file_only() {
    use std::os::unix::fs::MetadataExt;

    fn ioctl(t: &mut T, node: u64, cmd: u32, out_size: u32) -> (i32, Vec<u8>) {
      let fh = t.open(node, 0).unwrap();
      let x = abi::IoctlIn { fh, cmd, out_size, ..Default::default() };
      t.call(abi::IOCTL, node, abi::bytes(&x), 256)
    }

    let mut t = T::with("ioctl", &["rosetta", "other"], Rules::new(true));
    let meta = std::fs::metadata(t.dir.join("rosetta")).unwrap();
    let file = (meta.dev() as i32, meta.ino());
    t.s.ioctls = Some(Ioctls { file, answers: vec![(0x8045_6125, vec![7; 69]), (0x6124, vec![])] });
    let rosetta = t.lookup(abi::ROOT_ID, "rosetta").unwrap().nodeid;
    let other = t.lookup(abi::ROOT_ID, "other").unwrap().nodeid;

    let (e, b) = ioctl(&mut t, rosetta, 0x8045_6125, 69);
    assert_eq!((e, &b[..16], &b[16..]), (0, &[0; 16][..], &[7; 69][..]));
    assert_eq!(ioctl(&mut t, rosetta, 0x6124, 0), (0, vec![0; 16]));
    // The reply can't be longer than the guest's buffer.
    assert_eq!(ioctl(&mut t, rosetta, 0x8045_6125, 68).0, -ENOTTY);
    assert_eq!(ioctl(&mut t, rosetta, 0x8008_6601, 8).0, -ENOTTY);
    assert_eq!(ioctl(&mut t, other, 0x8045_6125, 69).0, -ENOTTY);
  }

  #[test]
  fn read_only_rules_answer_erofs() {
    let mut rules = Rules::new(false);
    rules.home(Path::new(""));
    rules.add(Path::new(".config/gh"), true);
    rules.add(Path::new("Code/ro"), true);
    let files = [".config/gh/hosts.yml", ".config/git/config", ".ssh/id", "Code/ro/f", "Code/w"];
    let mut t = T::with("ro", &files, rules);

    // The way to a rule's folder: walked through, only it listed, nothing changed in it.
    assert_eq!(t.list(abi::ROOT_ID), [".config", "Code"]);
    let config = t.lookup(abi::ROOT_ID, ".config").unwrap().nodeid;
    assert_eq!(t.list(config), ["gh"]);
    assert_eq!(t.lookup(config, "git").unwrap_err(), ENOENT);
    assert_eq!(t.make(config, "new"), [-EROFS; 4]);
    assert_eq!(t.make(abi::ROOT_ID, ".config"), [-EROFS; 4]);
    assert_eq!(t.rename(abi::ROOT_ID, ".config", abi::ROOT_ID, "c"), -EROFS);

    // A read-only folder: read, never changed.
    let gh = t.lookup(config, "gh").unwrap().nodeid;
    let f = t.lookup(gh, "hosts.yml").unwrap().nodeid;
    let fh = t.open(f, 0).unwrap();
    let rd = abi::ReadIn { fh, offset: 0, size: 100, ..Default::default() };
    assert_eq!(t.call(abi::READ, f, abi::bytes(&rd), 100), (0, b"secret".to_vec()));
    for flags in [1, 2, 0o1000] {
      assert_eq!(t.open(f, flags).unwrap_err(), EROFS, "{flags:o}");
    }

    let w = abi::WriteIn { fh, offset: 0, size: 1, ..Default::default() };
    assert_eq!(t.call(abi::WRITE, f, &cat(&[abi::bytes(&w), b"x"]), 16).0, -EROFS);
    assert_eq!(t.make(gh, "new"), [-EROFS; 4]);
    assert_eq!(t.call(abi::UNLINK, gh, &z("hosts.yml"), 0).0, -EROFS);
    assert_eq!(t.rename(gh, "hosts.yml", abi::ROOT_ID, "h"), -EROFS);

    let link = abi::LinkIn { oldnodeid: f };
    assert_eq!(t.call(abi::LINK, abi::ROOT_ID, &cat(&[abi::bytes(&link), &z("h")]), 256).0, -EROFS);
    let sa = abi::SetattrIn { valid: abi::FATTR_MODE, mode: 0o777, ..Default::default() };
    assert_eq!(t.call(abi::SETATTR, f, abi::bytes(&sa), 256).0, -EROFS);

    let sx = abi::SetxattrIn { size: 1, flags: 0, ..Default::default() };
    let args = cat(&[&abi::bytes(&sx)[..abi::COMPAT_SETXATTR_IN_SIZE], &z("user.a"), b"x"]);
    assert_eq!(t.call(abi::SETXATTR, f, &args, 0).0, -EROFS);
    assert_eq!(t.call(abi::REMOVEXATTR, f, &z("user.a"), 0).0, -EROFS);
    let access = abi::AccessIn { mask: 2, padding: 0 };
    assert_eq!(t.call(abi::ACCESS, f, abi::bytes(&access), 0).0, -EROFS);

    // Its handle changes nothing through another node's request either.
    let code = t.lookup(abi::ROOT_ID, "Code").unwrap().nodeid;
    let w = t.lookup(code, "w").unwrap().nodeid;
    let out = t.open(w, 2).unwrap();
    let sa = abi::SetattrIn {
      valid: abi::FATTR_MODE | abi::FATTR_FH,
      fh,
      mode: 0o777,
      ..Default::default()
    };
    assert_eq!(t.call(abi::SETATTR, w, abi::bytes(&sa), 256).0, -EROFS);
    let x =
      abi::CopyFileRangeIn { fh_in: out, nodeid_out: f, fh_out: fh, len: 1, ..Default::default() };
    assert_eq!(t.call(abi::COPY_FILE_RANGE_64, w, abi::bytes(&x), 64).0, -EROFS);
    assert_eq!(std::fs::read(t.dir.join(".config/gh/hosts.yml")).unwrap(), b"secret");

    // A folder on the way to a rule stays where the rule finds it.
    assert_eq!(t.rename(abi::ROOT_ID, "Code", abi::ROOT_ID, "Code2"), -EBUSY);
    assert_eq!(t.rename(code, "w", abi::ROOT_ID, "Code"), -EBUSY);
    assert_eq!(t.call(abi::RMDIR, code, &z("ro"), 0).0, -EROFS);
    assert_eq!(t.make(code, "w2")[0], 0);
  }

  #[test]
  fn hard_links_keep_the_stricter_class() {
    let mut rules = Rules::new(false);
    rules.add(Path::new("ro"), true);
    let mut t = T::with("links", &["ro/f", "rw/"], rules);
    std::fs::hard_link(t.dir.join("ro/f"), t.dir.join("rw/f")).unwrap();
    let rw = t.lookup(abi::ROOT_ID, "rw").unwrap().nodeid;
    let f = t.lookup(rw, "f").unwrap().nodeid;
    let fh = t.open(f, 2).unwrap();

    // Found read-only by its other name, it stays so by both, and for what is open already.
    let ro = t.lookup(abi::ROOT_ID, "ro").unwrap().nodeid;
    assert_eq!(t.lookup(ro, "f").unwrap().nodeid, f);
    assert_eq!(t.open(f, 2).unwrap_err(), EROFS);
    assert_eq!(t.lookup(rw, "f").unwrap().nodeid, f);
    assert_eq!(t.open(f, 2).unwrap_err(), EROFS);
    let w = abi::WriteIn { fh, size: 1, ..Default::default() };
    assert_eq!(t.call(abi::WRITE, f, &cat(&[abi::bytes(&w), b"X"]), 16).0, -EROFS);
    let sa = abi::SetattrIn { valid: abi::FATTR_FH | abi::FATTR_SIZE, fh, ..Default::default() };
    assert_eq!(t.call(abi::SETATTR, rw, abi::bytes(&sa), 256).0, -EROFS);

    // Nor opened by a create in the folder where it is read-write.
    let c = abi::CreateIn { flags: 0o1102, mode: 0o100644, ..Default::default() }; // O_TRUNC
    assert_eq!(t.call(abi::CREATE, rw, &cat(&[abi::bytes(&c), &z("f")]), 256).0, -EROFS);
    assert_eq!(std::fs::read(t.dir.join("ro/f")).unwrap(), b"secret");
  }

  #[test]
  fn copy_file_range_copies_on_the_mac() {
    let mut t = T::new("copy");
    std::fs::write(t.dir.join("a"), b"0123456789").unwrap();
    std::fs::write(t.dir.join("b"), b"").unwrap();
    let mut fh = Vec::new();
    for name in ["a", "b"] {
      let e = t.lookup(abi::ROOT_ID, name).unwrap();
      let (_, b) =
        t.call(abi::OPEN, e.nodeid, abi::bytes(&abi::OpenIn { flags: 2, open_flags: 0 }), 64);
      fh.push((e.nodeid, abi::read::<abi::OpenOut>(&b).unwrap().fh));
    }

    let x = abi::CopyFileRangeIn {
      fh_in: fh[0].1,
      off_in: 2,
      nodeid_out: fh[1].0,
      fh_out: fh[1].1,
      off_out: 1,
      len: 100,
      flags: 0,
    };
    let (e, b) = t.call(abi::COPY_FILE_RANGE_64, fh[0].0, abi::bytes(&x), 64);
    assert_eq!((e, abi::read::<abi::CopyFileRangeOut>(&b).unwrap().bytes_copied), (0, 8));
    assert_eq!(std::fs::read(t.dir.join("b")).unwrap(), b"\x0023456789");
  }

  fn cpath(p: &Path) -> CString {
    CString::new(p.as_os_str().as_bytes()).unwrap()
  }

  fn xattr(p: &Path, name: &CStr) -> Option<Vec<u8>> {
    let mut b = vec![0u8; 64];
    let opts = libc::XATTR_NOFOLLOW;
    // SAFETY: getxattr writes at most the buffer's size; NUL-terminated strings.
    let n = unsafe {
      libc::getxattr(cpath(p).as_ptr(), name.as_ptr(), b.as_mut_ptr().cast(), b.len(), 0, opts)
    };
    b.truncate(usize::try_from(n).ok()?);
    Some(b)
  }

  fn set_xattr(p: &Path, name: &CStr, value: &[u8]) {
    let (v, len) = (value.as_ptr().cast(), value.len());
    // SAFETY: NUL-terminated strings and a value of its length.
    let r = unsafe { libc::setxattr(cpath(p).as_ptr(), name.as_ptr(), v, len, 0, 0) };
    assert_eq!(r, 0);
  }

  fn open_fh(t: &mut T, op: u32, node: u64, flags: u32) -> Result<u64, i32> {
    let (e, b) = t.call(op, node, abi::bytes(&abi::OpenIn { flags, open_flags: 0 }), 64);
    match e {
      0 => Ok(abi::read::<abi::OpenOut>(&b).unwrap().fh),
      e => Err(-e),
    }
  }

  /// A Mac folder beside the share.
  fn outside(t: &T) -> PathBuf {
    let d = t.dir.with_extension("out");
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
  }

  /// A directory and a symlink out of the share trade names over and over, as the guest's
  /// RENAME_EXCHANGE would: the extended attributes and access of a file in it are never
  /// those of the file outside.
  #[test]
  fn xattrs_and_access_stay_in_the_share() {
    use std::os::unix::fs::PermissionsExt;

    let mut t = T::new("xrace");
    let out = outside(&t);
    for d in [out.clone(), t.dir.join("d")] {
      std::fs::create_dir_all(&d).unwrap();
      std::fs::write(d.join("x"), b"").unwrap();
      set_xattr(&d.join("x"), c"user.k", b"k");
    }

    // Unreadable in the share: a read that works was answered outside.
    let mode = std::fs::Permissions::from_mode(0o200);
    std::fs::set_permissions(t.dir.join("d/x"), mode).unwrap();
    std::os::unix::fs::symlink(&out, t.dir.join("s")).unwrap();
    let d = t.lookup(abi::ROOT_ID, "d").unwrap().nodeid;
    let x = t.lookup(d, "x").unwrap().nodeid;

    let get = cat(&[abi::bytes(&abi::GetxattrIn { size: 64, padding: 0 }), &z("user.k")]);
    let sx = abi::SetxattrIn { size: 1, ..Default::default() };
    let set = cat(&[&abi::bytes(&sx)[..abi::COMPAT_SETXATTR_IN_SIZE], &z("user.set"), b"1"]);
    let readable = abi::AccessIn { mask: 4, padding: 0 }; // R_OK

    let (a, b) = (cpath(&t.dir.join("d")), cpath(&t.dir.join("s")));
    let stop = AtomicBool::new(false);
    let mut left = Vec::new();
    std::thread::scope(|s| {
      s.spawn(|| {
        while !stop.load(Ordering::Relaxed) {
          // SAFETY: NUL-terminated paths.
          unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_SWAP) };
        }
      });

      for _ in 0..2000 {
        if t.call(abi::GETXATTR, x, &get, 64) == (0, b"k".to_vec()) {
          left.push("GETXATTR");
        }

        t.call(abi::SETXATTR, x, &set, 0);
        if xattr(&out.join("x"), c"user.set").is_some() {
          left.push("SETXATTR");
        }

        t.call(abi::REMOVEXATTR, x, &z("user.k"), 0);
        if xattr(&out.join("x"), c"user.k").is_none() {
          left.push("REMOVEXATTR");
        }

        if t.call(abi::ACCESS, x, abi::bytes(&readable), 0).0 == 0 {
          left.push("ACCESS");
        }

        if !left.is_empty() {
          break;
        }
      }

      stop.store(true, Ordering::Relaxed);
    });

    let _ = std::fs::remove_dir_all(&out);
    assert!(left.is_empty(), "{left:?} reached the file outside the share");
  }

  /// Extended attributes by name in the directory: a symlink's own, each with the permissions
  /// it has by its path, a FIFO's without opening it.
  #[test]
  fn xattrs_keep_their_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let mut t = T::new("xperm");
    std::fs::write(t.dir.join("f"), b"").unwrap();
    std::os::unix::fs::symlink("f", t.dir.join("l")).unwrap();
    std::fs::create_dir(t.dir.join("x")).unwrap();
    std::fs::write(t.dir.join("x/f"), b"").unwrap();
    set_xattr(&t.dir.join("x/f"), c"user.k", b"x");
    std::fs::write(t.dir.join("u"), b"").unwrap();
    set_xattr(&t.dir.join("u"), c"user.k", b"u");
    let mk = abi::MknodIn { mode: 0o010644, ..Default::default() };
    assert_eq!(t.call(abi::MKNOD, abi::ROOT_ID, &cat(&[abi::bytes(&mk), &z("p")]), 256).0, 0);

    let [l, u, p, dir] = ["l", "u", "p", "x"].map(|x| t.lookup(abi::ROOT_ID, x).unwrap().nodeid);
    let x = t.lookup(dir, "f").unwrap().nodeid;
    let mode = |p: &Path, m| std::fs::set_permissions(p, std::fs::Permissions::from_mode(m));
    mode(&t.dir.join("u"), 0o000).unwrap();
    mode(&t.dir.join("x"), 0o111).unwrap();

    let sx = abi::SetxattrIn { size: 1, ..Default::default() };
    let set = cat(&[&abi::bytes(&sx)[..abi::COMPAT_SETXATTR_IN_SIZE], &z("user.k"), b"l"]);
    assert_eq!(t.call(abi::SETXATTR, l, &set, 0).0, 0);
    assert_eq!(xattr(&t.dir.join("l"), c"user.k"), Some(b"l".to_vec()), "the link's own");
    assert_eq!(xattr(&t.dir.join("f"), c"user.k"), None);

    let get = cat(&[abi::bytes(&abi::GetxattrIn { size: 64, padding: 0 }), &z("user.k")]);
    assert_eq!(t.call(abi::GETXATTR, l, &get, 64), (0, b"l".to_vec()));
    assert_eq!(t.call(abi::GETXATTR, x, &get, 64), (0, b"x".to_vec()), "a search-only dir");
    assert_eq!(t.call(abi::GETXATTR, u, &get, 64).0, -13, "EACCES, as by the path");
    let list = abi::GetxattrIn { size: 64, padding: 0 };
    assert_eq!(t.call(abi::LISTXATTR, p, abi::bytes(&list), 64), (0, Vec::new()));
    mode(&t.dir.join("x"), 0o755).unwrap();
  }

  /// A FIFO the guest made: OPEN, chmod and CREATE of its name answer at once, never waiting
  /// on the Mac for its other end.
  #[test]
  fn fifos_never_wait() {
    use std::os::unix::fs::OpenOptionsExt;

    let mut t = T::new("fifo");
    let mk = abi::MknodIn { mode: 0o010644, ..Default::default() };
    let (e, b) = t.call(abi::MKNOD, abi::ROOT_ID, &cat(&[abi::bytes(&mk), &z("p")]), 256);
    assert_eq!(e, 0);
    let p = abi::read::<abi::EntryOut>(&b).unwrap().nodeid;

    let fifo = t.dir.join("p");
    let (done, waited) = (AtomicBool::new(false), AtomicBool::new(false));
    let mut got = Vec::new();
    std::thread::scope(|s| {
      // A request still waiting after a second is let go: the Mac opens both ends.
      s.spawn(|| {
        let start = std::time::Instant::now();
        while !done.load(Ordering::Relaxed) {
          if start.elapsed() > Duration::from_secs(1) {
            waited.store(true, Ordering::Relaxed);
            let mut o = std::fs::OpenOptions::new();
            drop(o.read(true).write(true).custom_flags(libc::O_NONBLOCK).open(&fifo));
          }

          std::thread::sleep(Duration::from_millis(10));
        }
      });

      got.push(open_fh(&mut t, abi::OPEN, p, 0).map(|_| 0));
      let sa = abi::SetattrIn { valid: abi::FATTR_MODE, mode: 0o600, ..Default::default() };
      let (e, b) = t.call(abi::SETATTR, p, abi::bytes(&sa), 128);
      got.push(Ok(abi::read::<abi::AttrOut>(&b).map_or(e, |x| x.attr.mode as i32 & 0o7777)));
      let c = abi::CreateIn { flags: 0, mode: 0o100644, ..Default::default() };
      let (e, _) = t.call(abi::CREATE, abi::ROOT_ID, &cat(&[abi::bytes(&c), &z("p")]), 256);
      got.push(Err(-e));
      done.store(true, Ordering::Relaxed);
    });

    assert!(!waited.load(Ordering::Relaxed), "a request waited for the FIFO's other end");
    // ESTALE: the guest looks it up again and opens the FIFO in its own kernel.
    assert_eq!(got, [Err(ESTALE), Ok(0o600), Err(ESTALE)]);
  }

  #[test]
  fn handles_and_listings_are_bounded() {
    // A home, whose dot names are dropped from each piece listed.
    let mut rules = Rules::new(false);
    rules.home(Path::new(""));
    let mut t = T::with("bounds", &[], rules);
    t.s.max_handles = 2;
    for i in 0..1000 {
      std::fs::write(t.dir.join(format!("f{i:04}")), b"").unwrap();
      std::fs::write(t.dir.join(format!(".h{i:04}")), b"").unwrap();
    }

    let f = t.lookup(abi::ROOT_ID, "f0000").unwrap().nodeid;
    let a = open_fh(&mut t, abi::OPEN, f, 0).unwrap();
    open_fh(&mut t, abi::OPEN, f, 0).unwrap();
    assert_eq!(open_fh(&mut t, abi::OPEN, f, 0), Err(ENFILE));
    t.call(abi::RELEASE, f, abi::bytes(&abi::ReleaseIn { fh: a, ..Default::default() }), 0);
    assert!(open_fh(&mut t, abi::OPEN, f, 0).is_ok());
    // A directory is opened as a check, and holds no handle.
    assert_eq!(open_fh(&mut t, abi::OPENDIR, abi::ROOT_ID, 0), Ok(0));

    // Read in small pieces, as the guest does, from where the last one ended.
    let read = |t: &mut T, offset| {
      let rd = abi::ReadIn { offset, size: 512, ..Default::default() };
      let (e, b) = t.call(abi::READDIR, abi::ROOT_ID, abi::bytes(&rd), 512);
      assert_eq!(e, 0);
      let (mut at, mut names) = (0, Vec::new());
      while at < b.len() {
        let d: abi::Dirent = abi::read(&b[at..]).unwrap();
        let from = at + size_of::<abi::Dirent>();
        names
          .push((d.off, String::from_utf8(b[from..from + d.namelen as usize].to_vec()).unwrap()));
        at += abi::dirent_size(d.namelen as usize);
      }

      let lists = t.s.lists.lock().unwrap();
      let kept = lists.iter().map(|x| x.list.lock().unwrap().entries.len()).max();
      assert!(kept.unwrap_or(0) < 500, "a listing keeps {kept:?} entries");
      names
    };

    let mut all = Vec::new();
    loop {
      let names = read(&mut t, all.last().map_or(0, |x: &(u64, String)| x.0));
      if names.is_empty() {
        break;
      }

      all.extend(names);
    }

    let mut names: Vec<_> = all.iter().map(|x| x.1.clone()).collect();
    names.sort();
    names.dedup();
    assert_eq!((all.len(), names.len()), (1002, 1002));
    assert!(!names.iter().any(|x| x.starts_with(".h")));
    // Read to its end, a listing goes. Back to an earlier offset: listed again, the same entries.
    assert!(t.s.lists.lock().unwrap().is_empty());
    assert_eq!(read(&mut t, 700)[0], all[700]);
    // Listings the guest leaves unread go past LISTS, the oldest first.
    for _ in 0..LISTS + 4 {
      read(&mut t, 0);
    }

    assert_eq!(t.s.lists.lock().unwrap().len(), LISTS);
  }

  #[test]
  fn nodes_are_bounded() {
    let mut t = T::new("nodes");
    t.s.max_nodes = 3; // the root and two
    for name in ["a", "b", "c"] {
      std::fs::write(t.dir.join(name), b"").unwrap();
    }

    let a = t.lookup(abi::ROOT_ID, "a").unwrap().nodeid;
    t.lookup(abi::ROOT_ID, "b").unwrap();
    assert_eq!(t.lookup(abi::ROOT_ID, "c").unwrap_err(), ENOMEM);
    assert_eq!(t.lookup(abi::ROOT_ID, "a").unwrap().nodeid, a, "a known file still");
    t.call(abi::FORGET, a, abi::bytes(&abi::ForgetIn { nlookup: 2 }), 0);
    assert!(t.lookup(abi::ROOT_ID, "c").is_ok());
  }

  /// A copy of a file into itself past its end: to where the source ended, not chasing it.
  #[test]
  fn copy_file_range_stops_at_the_source_end() {
    let mut t = T::new("copy-self");
    std::fs::write(t.dir.join("a"), vec![7u8; 1 << 20]).unwrap();
    let a = t.lookup(abi::ROOT_ID, "a").unwrap().nodeid;
    let fh = open_fh(&mut t, abi::OPEN, a, 2).unwrap();
    let x = abi::CopyFileRangeIn {
      fh_in: fh,
      off_in: 0,
      nodeid_out: a,
      fh_out: fh,
      off_out: 1 << 20,
      len: 8 << 20,
      flags: 0,
    };
    let (e, b) = t.call(abi::COPY_FILE_RANGE_64, a, abi::bytes(&x), 64);
    assert_eq!((e, abi::read::<abi::CopyFileRangeOut>(&b).unwrap().bytes_copied), (0, 1 << 20));
    assert_eq!(std::fs::metadata(t.dir.join("a")).unwrap().len(), 2 << 20);
  }

  /// OPEN with O_CREAT and O_EXCL, which only CREATE takes: an open of the file there.
  #[test]
  fn open_makes_no_file() {
    let mut t = T::new("open-excl");
    std::fs::write(t.dir.join("f"), b"").unwrap();
    let f = t.lookup(abi::ROOT_ID, "f").unwrap().nodeid;
    assert!(open_fh(&mut t, abi::OPEN, f, 0o300).is_ok());
  }

  /// A chain with no room for the reply's header: the used length is what was written.
  #[test]
  fn replies_fit_the_chain() {
    let t = T::new("short");
    let h =
      abi::InHeader { len: 40, opcode: abi::STATFS, unique: 1, nodeid: 1, ..Default::default() };
    t.mem.write(BASE, abi::bytes(&h)).unwrap();
    for (room, want) in [(0, 0), (8, 8), (16 + 80, 16 + 80)] {
      let write = if room == 0 { vec![] } else { vec![(OUT, room)] };
      let chain = Chain { head: 0, read: vec![(BASE, 40)], write };
      assert_eq!(t.s.serve(&t.mem, &chain), want);
    }
  }

  /// A folder the user moves out of the share on the Mac: the guest's nodes in it are gone.
  #[test]
  fn nodes_moved_out_of_the_share_are_gone() {
    let mut t = T::new("moved");
    let out = outside(&t);
    std::fs::create_dir(t.dir.join("d")).unwrap();
    std::fs::write(t.dir.join("d/f"), b"").unwrap();
    let d = t.lookup(abi::ROOT_ID, "d").unwrap().nodeid;
    let f = t.lookup(d, "f").unwrap().nodeid;
    std::fs::rename(t.dir.join("d"), out.join("d")).unwrap();
    assert_eq!(open_fh(&mut t, abi::OPEN, f, 0), Err(ESTALE));

    // A lookup in it would still find it by the descriptor kept, until FSEvents tells.
    let path = t.dir.canonicalize().unwrap().join("d");
    t.s.changed_at(path.as_os_str().as_bytes(), 0x800 | 0x20000); // renamed, a directory
    let m = abi::MkdirIn { mode: 0o755, umask: 0 };
    assert_eq!(t.call(abi::MKDIR, d, &cat(&[abi::bytes(&m), &z("e")]), 256).0, -ESTALE);
    assert!(!out.join("d/e").exists());
    let _ = std::fs::remove_dir_all(&out);
  }

  /// An O_TRUNC open while the node's name is swapped with another file's: only the node's file
  /// is truncated.
  #[test]
  fn opens_truncate_only_their_file() {
    use std::os::unix::fs::MetadataExt;

    let mut t = T::new("trunc");
    std::fs::write(t.dir.join("a"), b"a").unwrap();
    std::fs::write(t.dir.join("b"), b"bbb").unwrap();
    let a = t.lookup(abi::ROOT_ID, "a").unwrap().nodeid;
    let b = std::fs::metadata(t.dir.join("b")).unwrap().ino();

    let stop = Arc::new(AtomicBool::new(false));
    let swap = {
      let (stop, dir) = (stop.clone(), t.dir.clone());
      std::thread::spawn(move || {
        let (x, y) = (CString::new("a").unwrap(), CString::new("b").unwrap());
        let d = std::fs::File::open(&dir).unwrap();
        while !stop.load(Ordering::Relaxed) {
          // SAFETY: NUL-terminated names in an open directory.
          unsafe { libc::renameatx_np(d.as_raw_fd(), x.as_ptr(), d.as_raw_fd(), y.as_ptr(), 2) };
        }
      })
    };

    for _ in 0..2000 {
      if let Ok(fh) = open_fh(&mut t, abi::OPEN, a, 0o1001) {
        let rl = abi::ReleaseIn { fh, ..Default::default() };
        t.call(abi::RELEASE, a, abi::bytes(&rl), 0);
      }
    }

    stop.store(true, Ordering::Relaxed);
    swap.join().unwrap();
    let b = ["a", "b"]
      .map(|x| t.dir.join(x))
      .into_iter()
      .find(|x| std::fs::metadata(x).unwrap().ino() == b);
    assert_eq!(std::fs::read(b.unwrap()).unwrap(), b"bbb");
  }

  /// A file removed while open, as a temporary file: its attributes still come from it.
  #[test]
  fn open_files_outlive_their_names() {
    let mut t = T::new("unlinked");
    std::fs::write(t.dir.join("f"), b"12345").unwrap();
    let f = t.lookup(abi::ROOT_ID, "f").unwrap().nodeid;
    let ro = open_fh(&mut t, abi::OPEN, f, 0).unwrap();
    let fh = open_fh(&mut t, abi::OPEN, f, 2).unwrap();
    assert_eq!(t.call(abi::UNLINK, abi::ROOT_ID, &z("f"), 0).0, 0);
    let (e, b) = t.call(abi::GETATTR, f, abi::bytes(&abi::GetattrIn::default()), 256);
    assert_eq!((e, abi::read::<abi::AttrOut>(&b).unwrap().attr.size), (0, 5));

    // fchmod sends no handle either.
    let sa = abi::SetattrIn { valid: abi::FATTR_MODE, mode: 0o640, ..Default::default() };
    let (e, b) = t.call(abi::SETATTR, f, abi::bytes(&sa), 256);
    assert_eq!((e, abi::read::<abi::AttrOut>(&b).unwrap().attr.mode & 0o7777), (0, 0o640));

    // Nor truncate on /proc/self/fd, done by the file open for writing.
    let sa = abi::SetattrIn { valid: abi::FATTR_SIZE, size: 2, ..Default::default() };
    let (e, b) = t.call(abi::SETATTR, f, abi::bytes(&sa), 256);
    assert_eq!((e, abi::read::<abi::AttrOut>(&b).unwrap().attr.size), (0, 2));

    for fh in [ro, fh] {
      let rl = abi::ReleaseIn { fh, ..Default::default() };
      t.call(abi::RELEASE, f, abi::bytes(&rl), 0);
    }

    let (e, _) = t.call(abi::GETATTR, f, abi::bytes(&abi::GetattrIn::default()), 256);
    assert_eq!(e, -ESTALE);
  }

  /// The owner changes a mode whatever it is, as the guest's kernel allows; a directory the user
  /// may only search is looked in.
  #[test]
  fn permissions_are_the_owners() {
    use std::os::unix::fs::PermissionsExt;

    let mut t = T::new("perms");
    std::fs::create_dir(t.dir.join("d")).unwrap();
    std::fs::write(t.dir.join("d/f"), b"hi").unwrap();
    let d = t.lookup(abi::ROOT_ID, "d").unwrap().nodeid;
    let f = t.lookup(d, "f").unwrap().nodeid;
    for (node, mode) in [(f, 0o000), (f, 0o200), (f, 0o600), (d, 0o000), (d, 0o111)] {
      let sa = abi::SetattrIn { valid: abi::FATTR_MODE, mode, ..Default::default() };
      let (e, b) = t.call(abi::SETATTR, node, abi::bytes(&sa), 256);
      assert_eq!((e, abi::read::<abi::AttrOut>(&b).unwrap().attr.mode & 0o7777), (0, mode));
    }

    t.s.dirs.lock().unwrap().retain(|&x, _| x == abi::ROOT_ID);
    let g = t.lookup(d, "f").unwrap().nodeid;
    let fh = open_fh(&mut t, abi::OPEN, g, 0).unwrap();
    let rd = abi::ReadIn { fh, offset: 0, size: 16, ..Default::default() };
    assert_eq!(t.call(abi::READ, g, abi::bytes(&rd), 16), (0, b"hi".to_vec()));
    assert_eq!(open_fh(&mut t, abi::OPENDIR, d, 0), Err(EACCES));
    std::fs::set_permissions(t.dir.join("d"), std::fs::Permissions::from_mode(0o755)).unwrap();
  }

  /// What the guest makes has the mode it asks, its umask applied: not the Mac's umask too.
  #[test]
  fn modes_are_the_guests() {
    use std::os::unix::fs::MetadataExt;

    let mut t = T::new("umask");
    let c = abi::CreateIn { flags: 0o102, mode: 0o100666, ..Default::default() }; // O_CREAT|O_RDWR
    assert_eq!(t.call(abi::CREATE, abi::ROOT_ID, &cat(&[abi::bytes(&c), &z("f")]), 256).0, 0);
    let m = abi::MkdirIn { mode: 0o777, umask: 0 };
    assert_eq!(t.call(abi::MKDIR, abi::ROOT_ID, &cat(&[abi::bytes(&m), &z("d")]), 256).0, 0);
    let n = abi::MknodIn { mode: 0o010666, ..Default::default() };
    assert_eq!(t.call(abi::MKNOD, abi::ROOT_ID, &cat(&[abi::bytes(&n), &z("p")]), 256).0, 0);
    for (x, mode) in [("f", 0o666), ("d", 0o777), ("p", 0o666)] {
      assert_eq!(std::fs::symlink_metadata(t.dir.join(x)).unwrap().mode() & 0o7777, mode, "{x}");
    }

    // A file already there keeps its mode.
    let c = abi::CreateIn { flags: 2, mode: 0o100600, ..Default::default() };
    assert_eq!(t.call(abi::CREATE, abi::ROOT_ID, &cat(&[abi::bytes(&c), &z("f")]), 256).0, 0);
    assert_eq!(std::fs::metadata(t.dir.join("f")).unwrap().mode() & 0o7777, 0o666);
  }

  /// The tests' folder is on the Mac's disk, where a written file is closed off the vCPU.
  #[test]
  fn local_volumes() {
    let t = T::new("local");
    let f = std::fs::File::create(t.dir.join("f")).unwrap();
    assert!(mac::local(f.as_raw_fd()));
    assert!(!mac::local(-1));
  }

  /// A file the guest made has no capability, known with no call to the Mac, until the guest
  /// sets one or the Mac changes the file.
  #[test]
  fn new_files_have_no_capability() {
    let mut t = T::new("caps");
    t.s.watched();
    let gx = abi::GetxattrIn { size: 16, padding: 0 };
    let cap = cat(&[abi::bytes(&gx), &z("security.capability")]);
    let f = create(&mut t, abi::ROOT_ID, "f", b"x");
    assert_eq!(t.call(abi::GETXATTR, f, &cap, 64).0, -ENODATA);

    let sx = abi::SetxattrIn { size: 2, flags: 0, ..Default::default() };
    let set = cat(&[&abi::bytes(&sx)[..abi::COMPAT_SETXATTR_IN_SIZE], &z("security.capability")]);
    assert_eq!(t.call(abi::SETXATTR, f, &cat(&[&set, b"ab"]), 0).0, 0);
    assert_eq!(t.call(abi::GETXATTR, f, &cap, 64), (0, b"ab".to_vec()));

    let g = create(&mut t, abi::ROOT_ID, "g", b"x");
    let p = CString::new(t.dir.join("g").as_os_str().as_bytes()).unwrap();
    // SAFETY: NUL-terminated strings and a 2-byte value.
    unsafe { libc::setxattr(p.as_ptr(), CAPABILITY.as_ptr(), b"cd".as_ptr().cast(), 2, 0, 0) };
    let root = t.dir.canonicalize().unwrap();
    t.s.changed_at(root.join("g").as_os_str().as_bytes(), 0x8000);
    assert_eq!(t.call(abi::GETXATTR, g, &cap, 64), (0, b"cd".to_vec()));

    // One the Mac made, the guest opens as any other.
    std::fs::write(t.dir.join("h"), b"").unwrap();
    // SAFETY: as above.
    let p = CString::new(t.dir.join("h").as_os_str().as_bytes()).unwrap();
    unsafe { libc::setxattr(p.as_ptr(), CAPABILITY.as_ptr(), b"ef".as_ptr().cast(), 2, 0, 0) };
    let h = create(&mut t, abi::ROOT_ID, "h", b"x");
    assert_eq!(t.call(abi::GETXATTR, h, &cap, 64), (0, b"ef".to_vec()));

    // A file moved on the Mac, maybe one out of the share: any may have one, unseen.
    let m = create(&mut t, abi::ROOT_ID, "m", b"x");
    std::fs::write(t.dir.join("n"), b"").unwrap();
    std::fs::rename(t.dir.join("n"), t.dir.join("o")).unwrap();
    t.s.changed_at(root.join("o").as_os_str().as_bytes(), RENAMED);
    let p = CString::new(t.dir.join("m").as_os_str().as_bytes()).unwrap();
    // SAFETY: as above.
    unsafe { libc::setxattr(p.as_ptr(), CAPABILITY.as_ptr(), b"mm".as_ptr().cast(), 2, 0, 0) };
    assert_eq!(t.call(abi::GETXATTR, m, &cap, 64), (0, b"mm".to_vec()));

    // Events lost, any file may have one.
    let k = create(&mut t, abi::ROOT_ID, "k", b"x");
    let p = CString::new(t.dir.join("k").as_os_str().as_bytes()).unwrap();
    // SAFETY: as above.
    unsafe { libc::setxattr(p.as_ptr(), CAPABILITY.as_ptr(), b"gh".as_ptr().cast(), 2, 0, 0) };
    t.s.changed_at(root.as_os_str().as_bytes(), 0x02);
    assert_eq!(t.call(abi::GETXATTR, k, &cap, 64), (0, b"gh".to_vec()));
  }

  /// A hard link made on the Mac is a new name; a directory made or removed is told as one.
  #[test]
  fn notifications_name_links_and_directories() {
    let mut t = T::new("names");
    std::fs::write(t.dir.join("f"), b"").unwrap();
    t.lookup(abi::ROOT_ID, "f").unwrap();
    let root = t.dir.canonicalize().unwrap();
    let path = |name: &str| root.join(name).as_os_str().as_bytes().to_vec();
    let entries = |n: &[Vec<u8>]| {
      let x = n
        .iter()
        .filter(|x| abi::read::<abi::OutHeader>(x).unwrap().error == abi::NOTIFY_INVAL_ENTRY);
      x.map(|x| abi::read::<abi::NotifyInvalEntryOut>(&x[16..]).unwrap().flags).collect::<Vec<_>>()
    };

    std::fs::hard_link(t.dir.join("f"), t.dir.join("g")).unwrap();
    assert_eq!(entries(&t.s.changed_at(&path("g"), 0x100)), [0]);
    std::fs::create_dir(t.dir.join("d")).unwrap();
    assert_eq!(entries(&t.s.changed_at(&path("d"), 0x100 | 0x20000)), [abi::INVAL_DIR]);
    std::fs::remove_dir(t.dir.join("d")).unwrap();
    let n = t.s.changed_at(&path("d"), 0x200 | 0x20000);
    assert_eq!(abi::read::<abi::NotifyDeleteOut>(&n[0][16..]).unwrap().padding, abi::INVAL_DIR);
  }

  /// A folder's search permission counts at each lookup, also after a chmod on the Mac.
  #[test]
  fn folders_ask_search_permission_each_time() {
    use std::os::unix::fs::PermissionsExt;

    let mut t = T::new("search");
    t.s.watched();
    let mode = |t: &T, x: &str, m| {
      std::fs::set_permissions(t.dir.join(x), std::fs::Permissions::from_mode(m)).unwrap()
    };
    for x in ["d", "e"] {
      std::fs::create_dir(t.dir.join(x)).unwrap();
      std::fs::write(t.dir.join(x).join("f"), b"").unwrap();
    }

    let d = t.lookup(abi::ROOT_ID, "d").unwrap().nodeid;
    t.lookup(d, "f").unwrap();
    mode(&t, "d", 0o600);
    assert_eq!(t.call(abi::UNLINK, d, &z("f"), 0).0, -EACCES);

    // Searched but not read: looked in, then not once the search is taken away.
    mode(&t, "e", 0o111);
    let e = t.lookup(abi::ROOT_ID, "e").unwrap().nodeid;
    assert!(t.lookup(e, "f").is_ok());
    mode(&t, "e", 0o600);
    assert_eq!(t.lookup(e, "f").unwrap_err(), EACCES);
    mode(&t, "d", 0o755);
    mode(&t, "e", 0o755);
  }

  /// SETATTR while the node's name is swapped with another file's: only the node's file changes.
  #[test]
  fn setattr_changes_only_its_file() {
    use std::os::unix::fs::MetadataExt;

    let mut t = T::new("setattr-race");
    std::fs::write(t.dir.join("a"), b"").unwrap();
    std::fs::write(t.dir.join("b"), b"").unwrap();
    let a = t.lookup(abi::ROOT_ID, "a").unwrap().nodeid;
    let b = std::fs::metadata(t.dir.join("b")).unwrap().ino();
    let before = std::fs::metadata(t.dir.join("b")).unwrap().mode() & 0o7777;

    let stop = Arc::new(AtomicBool::new(false));
    let swap = {
      let (stop, dir) = (stop.clone(), t.dir.clone());
      std::thread::spawn(move || {
        let (x, y) = (CString::new("a").unwrap(), CString::new("b").unwrap());
        let d = std::fs::File::open(&dir).unwrap();
        while !stop.load(Ordering::Relaxed) {
          // SAFETY: NUL-terminated names in an open directory.
          unsafe { libc::renameatx_np(d.as_raw_fd(), x.as_ptr(), d.as_raw_fd(), y.as_ptr(), 2) };
        }
      })
    };

    for i in 0..2000 {
      let mode = if i % 2 == 0 { 0o600 } else { 0o640 };
      let sa = abi::SetattrIn { valid: abi::FATTR_MODE, mode, ..Default::default() };
      t.call(abi::SETATTR, a, abi::bytes(&sa), 256);
    }

    stop.store(true, Ordering::Relaxed);
    swap.join().unwrap();
    let mode = ["a", "b"].into_iter().map(|x| std::fs::metadata(t.dir.join(x)).unwrap());
    let mode = mode.filter(|x| x.ino() == b).map(|x| x.mode() & 0o7777).next();
    assert_eq!(mode, Some(before));
  }

  /// A file made on the Mac and looked up before FSEvents tells of it is still news for its
  /// directory, once; one the guest made is not.
  #[test]
  fn made_names_are_news_once() {
    let mut t = T::new("news");
    let root = t.dir.canonicalize().unwrap();
    let path = |name: &str| root.join(name).as_os_str().as_bytes().to_vec();
    let entries = |n: &[Vec<u8>]| {
      let code = |x: &Vec<u8>| abi::read::<abi::OutHeader>(x).unwrap().error;
      n.iter().filter(|x| code(x) == abi::NOTIFY_INVAL_ENTRY).count()
    };

    std::fs::write(t.dir.join("h"), b"").unwrap();
    t.lookup(abi::ROOT_ID, "h").unwrap();
    assert_eq!(entries(&t.s.changed_at(&path("h"), 0x100)), 1);
    assert_eq!(entries(&t.s.changed_at(&path("h"), 0x1100)), 0);

    let c = abi::CreateIn { flags: 0o102, mode: 0o100644, ..Default::default() }; // O_CREAT|O_RDWR
    assert_eq!(t.call(abi::CREATE, abi::ROOT_ID, &cat(&[abi::bytes(&c), &z("g")]), 256).0, 0);
    assert_eq!(entries(&t.s.changed_at(&path("g"), 0x100)), 0);
    let m = abi::MkdirIn { mode: 0o755, umask: 0 };
    assert_eq!(t.call(abi::MKDIR, abi::ROOT_ID, &cat(&[abi::bytes(&m), &z("d")]), 256).0, 0);
    assert_eq!(entries(&t.s.changed_at(&path("d"), 0x100 | 0x20000)), 0);
    assert_eq!(t.call(abi::SYNCFS, abi::ROOT_ID, &[0; 8], 0).0, 0);
  }

  /// A directory the guest has open and the Mac moves out of the share is not listed after.
  #[test]
  fn open_folders_moved_out_are_not_listed() {
    let mut t = T::new("moved-open");
    let out = outside(&t);
    std::fs::create_dir(t.dir.join("d")).unwrap();
    let d = t.lookup(abi::ROOT_ID, "d").unwrap().nodeid;
    let fh = open_fh(&mut t, abi::OPENDIR, d, 0).unwrap();
    std::fs::rename(t.dir.join("d"), out.join("d")).unwrap();
    std::fs::write(out.join("d/new"), b"").unwrap();

    let rd = abi::ReadIn { fh, size: 4096, ..Default::default() };
    assert_eq!(t.call(abi::READDIRPLUS, d, abi::bytes(&rd), 4096).0, -ESTALE);
    let _ = std::fs::remove_dir_all(&out);
  }

  /// With no FSEvents to tell of moves, no descriptor is kept for a folder: one moved out of the
  /// share is not worked in.
  #[test]
  fn unwatched_folders_moved_out_are_gone() {
    let mut t = T::new("moved-unwatched");
    let out = outside(&t);
    std::fs::create_dir(t.dir.join("d")).unwrap();
    let d = t.lookup(abi::ROOT_ID, "d").unwrap().nodeid;
    let c = abi::CreateIn { flags: 0o102, mode: 0o100644, ..Default::default() }; // O_CREAT|O_RDWR
    assert_eq!(t.call(abi::CREATE, d, &cat(&[abi::bytes(&c), &z("a")]), 256).0, 0);
    std::fs::rename(t.dir.join("d"), out.join("d")).unwrap();
    assert_eq!(t.call(abi::CREATE, d, &cat(&[abi::bytes(&c), &z("b")]), 256).0, -ESTALE);
    assert!(!out.join("d/b").exists());
    let _ = std::fs::remove_dir_all(&out);
  }

  /// A folder whose mode changes on the Mac is opened again for what is in it, and in folders
  /// under it: a descriptor kept from before would skip the permission it takes away.
  #[test]
  fn folders_under_a_chmod_are_opened_again() {
    use std::os::unix::fs::PermissionsExt;

    let mut t = T::new("chmod-above");
    t.s.watched();
    std::fs::create_dir_all(t.dir.join("p/c")).unwrap();
    let p = t.lookup(abi::ROOT_ID, "p").unwrap().nodeid;
    let c = t.lookup(p, "c").unwrap().nodeid;
    let mk = abi::MkdirIn { mode: 0o755, umask: 0 };
    assert_eq!(t.call(abi::MKDIR, c, &cat(&[abi::bytes(&mk), &z("a")]), 256).0, 0);

    let mode = |m| std::fs::Permissions::from_mode(m);
    std::fs::set_permissions(t.dir.join("p"), mode(0o000)).unwrap();
    let path = t.dir.canonicalize().unwrap().join("p").into_os_string().into_vec();
    t.s.changed_at(&path, 0x400 | 0x20000);
    let e = t.call(abi::MKDIR, c, &cat(&[abi::bytes(&mk), &z("b")]), 256).0;
    std::fs::set_permissions(t.dir.join("p"), mode(0o755)).unwrap();
    assert_eq!(e, -EACCES);

    // By the guest, of which FSEvents tells nothing.
    assert_eq!(t.call(abi::MKDIR, c, &cat(&[abi::bytes(&mk), &z("b")]), 256).0, 0);
    let sa = abi::SetattrIn { valid: abi::FATTR_MODE, mode: 0, ..Default::default() };
    assert_eq!(t.call(abi::SETATTR, p, abi::bytes(&sa), 256).0, 0);
    let e = t.call(abi::MKDIR, c, &cat(&[abi::bytes(&mk), &z("e")]), 256).0;
    std::fs::set_permissions(t.dir.join("p"), mode(0o755)).unwrap();
    assert_eq!(e, -EACCES);
  }

  /// READDIRPLUS gives no attributes listed before a change on the Mac the guest has heard of:
  /// it would keep them.
  #[test]
  fn listings_give_no_attributes_older_than_a_change() {
    let mut t = T::new("listed-before");
    t.s.watched();
    for i in 0..40 {
      std::fs::write(t.dir.join(format!("f{i:02}")), b"1").unwrap();
    }

    let fh = open_fh(&mut t, abi::OPENDIR, abi::ROOT_ID, 0).unwrap();
    let read = |t: &mut T, offset| {
      let rd = abi::ReadIn { fh, offset, size: 1024, ..Default::default() };
      let (e, b) = t.call(abi::READDIRPLUS, abi::ROOT_ID, abi::bytes(&rd), 1024);
      assert_eq!(e, 0);
      let mut at = 0;
      let mut got = Vec::new();
      while at < b.len() {
        let entry: abi::EntryOut = abi::read(&b[at..]).unwrap();
        let d: abi::Dirent = abi::read(&b[at + size_of::<abi::EntryOut>()..]).unwrap();
        got.push((d.off, entry.nodeid, entry.attr.size));
        at += abi::direntplus_size(d.namelen as usize);
      }

      got
    };

    let first = read(&mut t, 0);
    assert!(first.iter().skip(2).all(|x| x.1 != 0 && x.2 == 1));
    for i in 0..40 {
      std::fs::write(t.dir.join(format!("f{i:02}")), b"12").unwrap();
    }

    let path = t.dir.canonicalize().unwrap().join("f00").into_os_string().into_vec();
    t.s.changed_at(&path, 0x1000);
    let next = read(&mut t, first.last().unwrap().0);
    assert!(!next.is_empty() && next.iter().all(|x| x.1 == 0));

    // Nor before a change by the guest, of which FSEvents tells nothing.
    let first = read(&mut t, 0);
    assert!(first.iter().skip(2).all(|x| x.1 != 0 && x.2 == 2));
    let sa = abi::SetattrIn { valid: abi::FATTR_SIZE, size: 3, ..Default::default() };
    assert_eq!(t.call(abi::SETATTR, first[2].1, abi::bytes(&sa), 256).0, 0);
    let next = read(&mut t, first.last().unwrap().0);
    assert!(!next.is_empty() && next.iter().all(|x| x.1 == 0));
  }

  /// A file removed while open keeps its extended attributes for the guest.
  #[test]
  fn open_files_keep_their_xattrs() {
    let mut t = T::new("unlinked-xattr");
    std::fs::write(t.dir.join("f"), b"").unwrap();
    set_xattr(&t.dir.join("f"), c"user.k", b"value");
    let f = t.lookup(abi::ROOT_ID, "f").unwrap().nodeid;
    let fh = open_fh(&mut t, abi::OPEN, f, 2).unwrap();
    assert_eq!(t.call(abi::UNLINK, abi::ROOT_ID, &z("f"), 0).0, 0);

    let gx = abi::GetxattrIn { size: 64, padding: 0 };
    let args = cat(&[abi::bytes(&gx), &z("user.k")]);
    assert_eq!(t.call(abi::GETXATTR, f, &args, 64), (0, b"value".to_vec()));
    let rl = abi::ReleaseIn { fh, ..Default::default() };
    t.call(abi::RELEASE, f, abi::bytes(&rl), 0);
  }

  /// A WRITE longer than the guest's kernel sends writes no more than MAX_IO.
  #[test]
  fn writes_are_bounded() {
    let mut t = T::new("write-size");
    std::fs::write(t.dir.join("f"), b"").unwrap();
    let f = t.lookup(abi::ROOT_ID, "f").unwrap().nodeid;
    let fh = open_fh(&mut t, abi::OPEN, f, 2).unwrap();
    let x = abi::WriteIn { fh, size: MAX_IO + 1, ..Default::default() };
    let args = cat(&[abi::bytes(&x), &vec![b'X'; x.size as usize]]);
    let (e, b) = t.call(abi::WRITE, f, &args, 16);
    assert_eq!((e, abi::read::<abi::WriteOut>(&b).unwrap().size), (0, MAX_IO));
    assert_eq!(std::fs::metadata(t.dir.join("f")).unwrap().len(), MAX_IO as u64);
  }

  #[test]
  fn folders_moved_to_hidden_names_are_gone() {
    let mut rules = Rules::new(false);
    rules.home(Path::new(""));
    let mut t = T::with("hidden-move", &["visible/old"], rules);
    let d = t.lookup(abi::ROOT_ID, "visible").unwrap().nodeid;
    t.lookup(d, "old").unwrap();
    let fh = open_fh(&mut t, abi::OPENDIR, d, 0).unwrap();

    // Moved to a hidden name on the Mac, with a file made there since.
    std::fs::rename(t.dir.join("visible"), t.dir.join(".hidden")).unwrap();
    t.s.changed_at(&t.mac_path("visible"), 0x800 | 0x20000);
    std::fs::write(t.dir.join(".hidden/new"), b"secret").unwrap();
    assert_eq!(t.lookup(d, "new").unwrap_err(), ESTALE);
    assert_eq!(t.make(d, "made"), [-ESTALE; 4]);
    let rd = abi::ReadIn { fh, size: 4096, ..Default::default() };
    assert_eq!(t.call(abi::READDIR, d, abi::bytes(&rd), 4096).0, -ESTALE);

    // Back under a name the guest sees, it is the guest's again.
    std::fs::rename(t.dir.join(".hidden"), t.dir.join("visible")).unwrap();
    assert!(t.lookup(d, "new").is_ok());

    // A file too, with one name.
    let f = t.lookup(d, "new").unwrap().nodeid;
    std::fs::rename(t.dir.join("visible/new"), t.dir.join(".new")).unwrap();
    assert_eq!(t.open(f, 0).unwrap_err(), ESTALE);
  }

  /// What a directory lists is hidden as where it is now: the Mac may move it after a listing
  /// began, into a folder on the way to a rule, which shows only the rule's name.
  #[test]
  fn listings_hide_as_where_they_are_now() {
    let mut rules = Rules::new(false);
    rules.home(Path::new(""));
    rules.add(Path::new("Library/allowed"), false);
    let mut t = T::with("listed-moved", &["d/allowed", "d/secret"], rules);
    let d = t.lookup(abi::ROOT_ID, "d").unwrap().nodeid;
    let fh = open_fh(&mut t, abi::OPENDIR, d, 0).unwrap();

    let read = |t: &mut T, offset, size| {
      let rd = abi::ReadIn { fh, offset, size, ..Default::default() };
      let (e, b) = t.call(abi::READDIR, d, abi::bytes(&rd), size as usize);
      assert_eq!(e, 0);
      let (mut at, mut names) = (0, Vec::new());
      while at < b.len() {
        let x: abi::Dirent = abi::read(&b[at..]).unwrap();
        let from = at + size_of::<abi::Dirent>();
        names.push(String::from_utf8(b[from..from + x.namelen as usize].to_vec()).unwrap());
        at += abi::dirent_size(x.namelen as usize);
      }

      names
    };

    // `.` and `..` read, the rest listed and kept.
    assert_eq!(read(&mut t, 0, 64), [".", ".."]);
    std::fs::rename(t.dir.join("d"), t.dir.join("Library")).unwrap();
    assert_eq!(read(&mut t, 2, 4096), ["allowed"]);
  }

  #[test]
  fn folders_moved_under_read_only_rules_are_read_only() {
    let mut rules = Rules::new(false);
    rules.add(Path::new("ro"), true);
    let mut t = T::with("ro-move", &["ro/", "rw/d/f"], rules);
    t.s.watched();
    let rw = t.lookup(abi::ROOT_ID, "rw").unwrap().nodeid;
    let d = t.lookup(rw, "d").unwrap().nodeid;
    t.lookup(d, "f").unwrap();

    // Moved there on the Mac: nothing is made in it or changed, by any request.
    std::fs::rename(t.dir.join("rw/d"), t.dir.join("ro/d")).unwrap();
    t.s.changed_at(&t.mac_path("rw/d"), 0x800 | 0x20000);
    assert_eq!(t.make(d, "new"), [-EROFS; 4]);
    assert!(!t.dir.join("ro/d/new").exists());
    let sa = abi::SetattrIn { valid: abi::FATTR_MODE, mode: 0o700, ..Default::default() };
    assert_eq!(t.call(abi::SETATTR, d, abi::bytes(&sa), 256).0, -EROFS);

    // A file too, with one name.
    std::fs::write(t.dir.join("rw/g"), b"keep").unwrap();
    let g = t.lookup(rw, "g").unwrap().nodeid;
    std::fs::rename(t.dir.join("rw/g"), t.dir.join("ro/g")).unwrap();
    assert_eq!(t.open(g, 0o1002).unwrap_err(), EROFS); // O_TRUNC|O_RDWR
    assert_eq!(t.call(abi::SETATTR, g, abi::bytes(&sa), 256).0, -EROFS);
    assert_eq!(std::fs::read(t.dir.join("ro/g")).unwrap(), b"keep");
    assert!(t.open(g, 0).is_ok());

    // And back: read-write again.
    std::fs::rename(t.dir.join("ro/g"), t.dir.join("rw/g")).unwrap();
    assert!(t.open(g, 2).is_ok());
  }

  /// A file the guest has open for writing, moved on the Mac where it is read-only, alone or with
  /// its folder: nothing changes it through that file.
  #[test]
  fn open_files_moved_under_read_only_rules_are_read_only() {
    open_files_moved_under_read_only_rules(false);
  }

  #[test]
  fn open_files_moved_under_read_only_rules_by_path_are_read_only() {
    open_files_moved_under_read_only_rules(true);
  }

  /// On a volume found by path (`by_path`) too, where the Mac's move takes the node's path.
  fn open_files_moved_under_read_only_rules(by_path: bool) {
    let mut rules = Rules::new(false);
    rules.add(Path::new("ro"), true);
    let name = format!("ro-move-open-{by_path}");
    let mut t = T::with(&name, &["ro/", "rw/f", "rw/d/g", "rw/src"], rules);
    t.s.watched();
    if by_path {
      t.s.found_by_path();
    }

    let rw = t.lookup(abi::ROOT_ID, "rw").unwrap().nodeid;
    let src = t.lookup(rw, "src").unwrap().nodeid;
    let from = t.open(src, 0).unwrap();
    let f = t.lookup(rw, "f").unwrap().nodeid;
    let d = t.lookup(rw, "d").unwrap().nodeid;
    let g = t.lookup(d, "g").unwrap().nodeid;
    let opened = [(f, t.open(f, 2).unwrap()), (g, t.open(g, 2).unwrap())];

    std::fs::rename(t.dir.join("rw/f"), t.dir.join("ro/f")).unwrap();
    t.s.changed_at(&t.mac_path("rw/f"), 0x800);
    t.s.changed_at(&t.mac_path("ro/f"), 0x800);

    std::fs::rename(t.dir.join("rw/d"), t.dir.join("ro/d")).unwrap();
    t.s.changed_at(&t.mac_path("rw/d"), 0x800 | 0x20000);
    t.s.changed_at(&t.mac_path("ro/d"), 0x800 | 0x20000);

    for (node, fh) in opened {
      let w = abi::WriteIn { fh, size: 1, ..Default::default() };
      assert_eq!(t.call(abi::WRITE, node, &cat(&[abi::bytes(&w), b"x"]), 16).0, -EROFS);

      let cp = abi::CopyFileRangeIn { fh_in: from, fh_out: fh, len: 1, ..Default::default() };
      assert_eq!(t.call(abi::COPY_FILE_RANGE, node, abi::bytes(&cp), 16).0, -EROFS);
      let sa = abi::SetattrIn { valid: abi::FATTR_FH | abi::FATTR_SIZE, fh, ..Default::default() };
      assert_eq!(t.call(abi::SETATTR, node, abi::bytes(&sa), 256).0, -EROFS);
    }

    assert_eq!(std::fs::read(t.dir.join("ro/f")).unwrap(), b"secret");
    assert_eq!(std::fs::read(t.dir.join("ro/d/g")).unwrap(), b"secret");
  }

  /// A class found by a path from before a move stays old once the move is told: the request
  /// that found the old path may end after it.
  #[test]
  fn classes_found_before_a_move_stay_old() {
    let mut rules = Rules::new(false);
    rules.add(Path::new("ro"), true);
    let mut t = T::with("ro-move-race", &["ro/", "rw/f"], rules);
    t.s.watched();
    let rw = t.lookup(abi::ROOT_ID, "rw").unwrap().nodeid;
    let f = t.lookup(rw, "f").unwrap().nodeid;
    let fh = t.open(f, 2).unwrap();
    let before = t.s.moves.load(Ordering::SeqCst);

    std::fs::rename(t.dir.join("rw/f"), t.dir.join("ro/f")).unwrap();
    t.s.changed_at(&t.mac_path("rw/f"), 0x800);
    t.s.changed_at(&t.mac_path("ro/f"), 0x800);

    // Before the class is found again, and after.
    let w = abi::WriteIn { fh, size: 1, ..Default::default() };
    let args = cat(&[abi::bytes(&w), b"x"]);
    for _ in 0..2 {
      assert!(t.s.place_at(f, b"/rw/f", before).is_ok());
      assert_eq!(t.call(abi::WRITE, f, &args, 16).0, -EROFS);
    }

    assert_eq!(std::fs::read(t.dir.join("ro/f")).unwrap(), b"secret");
  }

  /// A file the guest has open, moved on the Mac to a hidden name: what is written there since
  /// is not the guest's to read.
  #[test]
  fn open_files_moved_to_hidden_names_are_not_read() {
    open_files_moved_to_hidden_names(false);
  }

  #[test]
  fn open_files_moved_to_hidden_names_by_path_are_not_read() {
    open_files_moved_to_hidden_names(true);
  }

  /// On a volume found by path (`by_path`) too, where the Mac's move takes the node's path.
  fn open_files_moved_to_hidden_names(by_path: bool) {
    let mut rules = Rules::new(false);
    rules.home(Path::new(""));
    let name = format!("hidden-move-read-{by_path}");
    let mut t = T::with(&name, &["visible/f", "visible/g"], rules);
    t.s.watched();
    if by_path {
      t.s.found_by_path();
    }

    let d = t.lookup(abi::ROOT_ID, "visible").unwrap().nodeid;
    let f = t.lookup(d, "f").unwrap().nodeid;
    let g = t.lookup(d, "g").unwrap().nodeid;
    let (fh, to) = (t.open(f, 0).unwrap(), t.open(g, 2).unwrap());
    let rd = abi::ReadIn { fh, size: 64, ..Default::default() };
    assert_eq!(t.call(abi::READ, f, abi::bytes(&rd), 64), (0, b"secret".to_vec()));

    std::fs::rename(t.dir.join("visible/f"), t.dir.join(".f")).unwrap();
    t.s.changed_at(&t.mac_path("visible/f"), 0x800);
    t.s.changed_at(&t.mac_path(".f"), 0x800);
    std::fs::write(t.dir.join(".f"), b"new secret").unwrap();

    assert_eq!(t.call(abi::READ, f, abi::bytes(&rd), 64).0, -ESTALE);
    let cp = abi::CopyFileRangeIn { fh_in: fh, fh_out: to, len: 64, ..Default::default() };
    assert_eq!(t.call(abi::COPY_FILE_RANGE, g, abi::bytes(&cp), 16).0, -ESTALE);
    assert_eq!(std::fs::read(t.dir.join("visible/g")).unwrap(), b"secret");

    let ga = abi::GetattrIn { getattr_flags: abi::GETATTR_FH, fh, ..Default::default() };
    assert_eq!(t.call(abi::GETATTR, f, abi::bytes(&ga), 256).0, -ESTALE);
    let ga = abi::GetattrIn::default();
    assert_eq!(t.call(abi::GETATTR, f, abi::bytes(&ga), 256).0, -ESTALE);
    let gx = abi::GetxattrIn { size: 64, padding: 0 };
    let args = cat(&[abi::bytes(&gx), &z("user.k")]);
    assert_eq!(t.call(abi::GETXATTR, f, &args, 64).0, -ESTALE);
  }

  /// On a volume found by path, the guest opens a file again before the Mac's move of it is
  /// told, and gets the one made in its place: each file it has open takes the class of where it
  /// is, the moved one read-only, the new one not.
  #[test]
  fn files_open_twice_by_path_take_each_its_place() {
    let mut rules = Rules::new(false);
    rules.add(Path::new("ro"), true);
    let mut t = T::with("by-path-open-twice", &["ro/", "rw/f"], rules);
    t.s.watched();
    t.s.found_by_path();
    let rw = t.lookup(abi::ROOT_ID, "rw").unwrap().nodeid;
    let f = t.lookup(rw, "f").unwrap().nodeid;
    let moved = t.open(f, 2).unwrap();

    std::fs::rename(t.dir.join("rw/f"), t.dir.join("ro/f")).unwrap();
    std::fs::write(t.dir.join("rw/f"), b"new").unwrap();
    let again = t.open(f, 2).unwrap();
    t.s.changed_at(&t.mac_path("rw/f"), 0x800);
    t.s.changed_at(&t.mac_path("ro/f"), 0x800);

    for (fh, want) in [(moved, -EROFS), (again, 0)] {
      let w = abi::WriteIn { fh, size: 1, ..Default::default() };
      assert_eq!(t.call(abi::WRITE, f, &cat(&[abi::bytes(&w), b"x"]), 16).0, want);
    }

    assert_eq!(std::fs::read(t.dir.join("ro/f")).unwrap(), b"secret");
    assert_eq!(std::fs::read(t.dir.join("rw/f")).unwrap(), b"xew");
  }

  /// On a volume found by path, the guest's open of a file ends after a stat found the file made
  /// in its place on the Mac, and its move told: the open file takes the class of where it is.
  #[test]
  fn files_opened_by_path_during_a_stat_take_their_place() {
    let mut rules = Rules::new(false);
    rules.add(Path::new("ro"), true);
    let mut t = T::with("by-path-open-stat", &["ro/", "rw/f"], rules);
    t.s.watched();
    t.s.found_by_path();
    let rw = t.lookup(abi::ROOT_ID, "rw").unwrap().nodeid;
    let f = t.lookup(rw, "f").unwrap().nodeid;
    let fd = t.s.open_node(f, libc::O_RDWR).unwrap();

    std::fs::rename(t.dir.join("rw/f"), t.dir.join("ro/f")).unwrap();
    std::fs::write(t.dir.join("rw/f"), b"new").unwrap();
    t.s.changed_at(&t.mac_path("rw/f"), 0x800);
    t.s.changed_at(&t.mac_path("ro/f"), 0x800);
    assert!(getattr(&mut t, f).is_ok());
    let fh = t.s.add_handle(f, fd).unwrap();

    let w = abi::WriteIn { fh, size: 1, ..Default::default() };
    assert_eq!(t.call(abi::WRITE, f, &cat(&[abi::bytes(&w), b"x"]), 16).0, -EROFS);
    assert_eq!(std::fs::read(t.dir.join("ro/f")).unwrap(), b"secret");
  }

  /// On a volume found by path, a file the guest has open, moved on the Mac where it is
  /// read-only, another made at its path, then moved out of the share: it stays read-only.
  #[test]
  fn files_moved_by_path_out_of_the_share_stay_as_they_were() {
    let mut rules = Rules::new(false);
    rules.add(Path::new("ro"), true);
    let mut t = T::with("by-path-moved-out", &["ro/", "rw/f"], rules);
    t.s.watched();
    t.s.found_by_path();
    let rw = t.lookup(abi::ROOT_ID, "rw").unwrap().nodeid;
    let f = t.lookup(rw, "f").unwrap().nodeid;
    let fh = t.open(f, 2).unwrap();
    let w = abi::WriteIn { fh, size: 1, ..Default::default() };
    let args = cat(&[abi::bytes(&w), b"x"]);

    std::fs::rename(t.dir.join("rw/f"), t.dir.join("ro/f")).unwrap();
    std::fs::write(t.dir.join("rw/f"), b"new").unwrap();
    t.s.changed_at(&t.mac_path("rw/f"), 0x800);
    t.s.changed_at(&t.mac_path("ro/f"), 0x800);
    assert_eq!(t.call(abi::WRITE, f, &args, 16).0, -EROFS);

    let out = t.dir.with_extension("out");
    std::fs::rename(t.dir.join("ro/f"), &out).unwrap();
    t.s.changed_at(&t.mac_path("ro/f"), 0x800);
    assert!(getattr(&mut t, f).is_ok());
    assert_eq!(t.call(abi::WRITE, f, &args, 16).0, -EROFS);
    assert_eq!(std::fs::read(&out).unwrap(), b"secret");
    std::fs::remove_file(&out).unwrap();
  }

  /// On a volume found by path, a file with two names the guest has open, moved on the Mac where
  /// it is read-only: one of its names, the strictest found holds. Its other name removed too,
  /// APFS finds no path for it at once (ENOENT), and a file found nowhere is read-only at least.
  #[test]
  fn files_open_by_path_found_nowhere_are_read_only() {
    for removed in [false, true] {
      let mut rules = Rules::new(false);
      rules.add(Path::new("ro"), true);
      let mut t = T::with(&format!("by-path-nowhere-{removed}"), &["ro/", "rw/f"], rules);
      t.s.found_by_path();
      std::fs::hard_link(t.dir.join("rw/f"), t.dir.join("rw/g")).unwrap();
      let rw = t.lookup(abi::ROOT_ID, "rw").unwrap().nodeid;
      let f = t.lookup(rw, "f").unwrap().nodeid;
      let fh = t.open(f, 2).unwrap();

      std::fs::rename(t.dir.join("rw/f"), t.dir.join("ro/f")).unwrap();
      if removed {
        std::fs::remove_file(t.dir.join("rw/g")).unwrap();
      }

      let w = abi::WriteIn { fh, size: 1, ..Default::default() };
      let args = cat(&[abi::bytes(&w), b"x"]);
      assert_eq!(t.call(abi::WRITE, f, &args, 16).0, -EROFS, "{removed}");
      assert_eq!(std::fs::read(t.dir.join("ro/f")).unwrap(), b"secret");
    }
  }

  /// A hard link's other name where the guest may write, which `F_GETPATH` gives once the Mac
  /// looked it up, leaves the file the guest's to write.
  #[test]
  fn files_open_by_path_keep_their_other_names_class() {
    let mut t = T::with("by-path-other-name", &["rw/f"], Rules::new(false));
    t.s.found_by_path();
    std::fs::hard_link(t.dir.join("rw/f"), t.dir.join("rw/g")).unwrap();
    let rw = t.lookup(abi::ROOT_ID, "rw").unwrap().nodeid;
    let f = t.lookup(rw, "f").unwrap().nodeid;
    let fh = t.open(f, 2).unwrap();
    for _ in 0..20 {
      std::fs::metadata(t.dir.join("rw/g")).unwrap();
      let w = abi::WriteIn { fh, size: 1, ..Default::default() };
      let args = cat(&[abi::bytes(&w), b"x"]);
      assert_eq!(t.call(abi::WRITE, f, &args, 16).0, 0);
    }
  }

  /// A share given by another path to it than the Mac gives its files (`/System/Volumes/Data`
  /// before `/private/var`): a file the guest has open, moved where it is read-only, is so.
  #[test]
  fn shares_are_spelled_as_the_mac_spells_their_files() {
    let data = Path::new("/System/Volumes/Data");
    let tmp = std::env::temp_dir().canonicalize().unwrap();
    let base = data.join(tmp.strip_prefix("/").unwrap());
    if !base.is_dir() {
      return; // not on the system's volume
    }

    let mut rules = Rules::new(false);
    rules.add(Path::new("ro"), true);
    let mut t = T::on(&base, "spelled-root", &["ro/", "rw/f"], rules);
    assert!(t.s.root().to_bytes().starts_with(tmp.as_os_str().as_bytes()));
    t.s.watched();
    t.s.found_by_path();
    let rw = t.lookup(abi::ROOT_ID, "rw").unwrap().nodeid;
    let f = t.lookup(rw, "f").unwrap().nodeid;
    let fh = t.open(f, 2).unwrap();

    std::fs::rename(t.dir.join("rw/f"), t.dir.join("ro/f")).unwrap();
    let root = t.s.root().to_bytes().to_vec();
    t.s.changed_at(&[&root[..], b"/rw/f"].concat(), 0x800);
    t.s.changed_at(&[&root[..], b"/ro/f"].concat(), 0x800);
    let w = abi::WriteIn { fh, size: 1, ..Default::default() };
    assert_eq!(t.call(abi::WRITE, f, &cat(&[abi::bytes(&w), b"x"]), 16).0, -EROFS);
    assert_eq!(std::fs::read(t.dir.join("ro/f")).unwrap(), b"secret");
  }

  /// On a volume found by path, the Mac moves a file the guest has open where it is read-only, or
  /// to a hidden name, and makes another at its path: a stat or an open by the node, which finds
  /// that one, leaves the moved file as strict.
  #[test]
  fn files_moved_by_path_stay_strict_after_a_stat_or_an_open() {
    for (to, how) in [("ro/f", "getattr"), ("ro/f", "open"), (".f", "getattr"), (".f", "open")] {
      let mut rules = Rules::new(false);
      rules.home(Path::new(""));
      rules.add(Path::new("ro"), true);
      let name = format!("by-path-strict-{}-{how}", to.len());
      let mut t = T::with(&name, &["ro/", "rw/f"], rules);
      t.s.watched();
      t.s.found_by_path();
      let rw = t.lookup(abi::ROOT_ID, "rw").unwrap().nodeid;
      let f = t.lookup(rw, "f").unwrap().nodeid;
      let fh = t.open(f, 2).unwrap();

      std::fs::rename(t.dir.join("rw/f"), t.dir.join(to)).unwrap();
      std::fs::write(t.dir.join("rw/f"), b"new").unwrap();
      t.s.changed_at(&t.mac_path("rw/f"), 0x800);
      t.s.changed_at(&t.mac_path(to), 0x800);
      match how {
        "getattr" => drop(getattr(&mut t, f)),
        _ => drop(t.open(f, 0)),
      }

      let w = abi::WriteIn { fh, size: 1, ..Default::default() };
      let wrote = t.call(abi::WRITE, f, &cat(&[abi::bytes(&w), b"x"]), 16).0;
      let rd = abi::ReadIn { fh, size: 64, ..Default::default() };
      let read = t.call(abi::READ, f, abi::bytes(&rd), 64).0;
      match to {
        "ro/f" => assert_eq!(wrote, -EROFS, "{to} {how}"),
        _ => assert_eq!(read, -ESTALE, "{to} {how}"),
      }

      assert_eq!(std::fs::read(t.dir.join(to)).unwrap(), b"secret", "{to} {how}");
    }
  }

  /// On a volume found by path, a file the Mac saved over is the one at the path: a change by
  /// the name reaches it, not the old one the guest still has open.
  #[test]
  fn files_saved_over_by_path_change_at_the_path() {
    use std::os::unix::fs::PermissionsExt;

    let mut t = T::with("by-path-saved-over", &["f"], Rules::new(false));
    t.s.watched();
    t.s.found_by_path();
    let f = t.lookup(abi::ROOT_ID, "f").unwrap().nodeid;
    let fh = t.open(f, 0).unwrap();

    std::fs::write(t.dir.join("f.tmp"), b"new").unwrap();
    std::fs::rename(t.dir.join("f.tmp"), t.dir.join("f")).unwrap();
    t.s.changed_at(&t.mac_path("f.tmp"), 0x800);
    t.s.changed_at(&t.mac_path("f"), 0x800);

    let sa = abi::SetattrIn { valid: abi::FATTR_MODE, mode: 0o600, ..Default::default() };
    assert_eq!(t.call(abi::SETATTR, f, abi::bytes(&sa), 256).0, 0);
    let mode = std::fs::metadata(t.dir.join("f")).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let rd = abi::ReadIn { fh, size: 64, ..Default::default() };
    assert_eq!(t.call(abi::READ, f, abi::bytes(&rd), 64), (0, b"secret".to_vec()));
  }

  /// A folder the guest has open, moved on the Mac to a hidden name: nothing changes it.
  #[test]
  fn open_folders_moved_to_hidden_names_change_nothing() {
    use std::os::unix::fs::PermissionsExt;

    let mut rules = Rules::new(false);
    rules.home(Path::new(""));
    let mut t = T::with("hidden-move-open", &["visible/"], rules);
    t.s.watched();
    let d = t.lookup(abi::ROOT_ID, "visible").unwrap().nodeid;
    let fh = open_fh(&mut t, abi::OPENDIR, d, 0).unwrap();

    std::fs::rename(t.dir.join("visible"), t.dir.join(".hidden")).unwrap();
    t.s.changed_at(&t.mac_path("visible"), 0x800 | 0x20000);
    t.s.changed_at(&t.mac_path(".hidden"), 0x800 | 0x20000);
    let sa = abi::SetattrIn { valid: abi::FATTR_MODE, mode: 0o700, ..Default::default() };
    assert_eq!(t.call(abi::SETATTR, d, abi::bytes(&sa), 256).0, -ESTALE);
    let sa = abi::SetattrIn { valid: abi::FATTR_FH | abi::FATTR_MODE, fh, mode: 0o700, ..sa };
    assert_eq!(t.call(abi::SETATTR, d, abi::bytes(&sa), 256).0, -ESTALE);
    let mode = std::fs::metadata(t.dir.join(".hidden")).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o755);
  }

  /// A symlink moved on the Mac to a hidden name is gone, as a file is.
  #[test]
  fn symlinks_moved_to_hidden_names_are_gone() {
    let mut rules = Rules::new(false);
    rules.home(Path::new(""));
    let mut t = T::with("hidden-move-link", &["visible/"], rules);
    std::os::unix::fs::symlink("target", t.dir.join("visible/l")).unwrap();
    let d = t.lookup(abi::ROOT_ID, "visible").unwrap().nodeid;
    let l = t.lookup(d, "l").unwrap().nodeid;

    std::fs::rename(t.dir.join("visible/l"), t.dir.join(".l")).unwrap();
    let ga = abi::GetattrIn::default();
    assert_eq!(t.call(abi::GETATTR, l, abi::bytes(&ga), 256).0, -ESTALE);
    assert_eq!(t.call(abi::READLINK, l, &[], 4096).0, -ESTALE);
    let gx = abi::GetxattrIn { size: 64, padding: 0 };
    let args = cat(&[abi::bytes(&gx), &z("user.k")]);
    assert_eq!(t.call(abi::GETXATTR, l, &args, 64).0, -ESTALE);
  }

  #[test]
  fn read_only_opens_keep_set_id_bits() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let mut t = T::with("ro-suid", &["f"], Rules::new(true));
    let path = t.dir.join("f");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o6755)).unwrap();
    let f = t.lookup(abi::ROOT_ID, "f").unwrap().nodeid;
    let op = abi::OpenIn { flags: 0, open_flags: abi::OPEN_KILL_SUIDGID };
    assert_eq!(t.call(abi::OPEN, f, abi::bytes(&op), 64).0, 0);
    assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o7777, 0o6755);
  }

  impl Server {
    /// Keeps the nodes' paths as on a volume that finds none by inode, as exFAT: here, on APFS.
    fn found_by_path(&self) {
      let mut n = self.nodes.lock().unwrap();
      let root = n.ids.get_mut(&abi::ROOT_ID).unwrap();
      root.by_path = true;
      let dev = root.dev;
      n.vols.insert(dev, true);
      n.set_path(abi::ROOT_ID, Some(Arc::from(self.root.as_bytes())));
    }
  }

  fn getattr(t: &mut T, node: u64) -> Result<abi::Attr, i32> {
    match t.call(abi::GETATTR, node, abi::bytes(&abi::GetattrIn::default()), 256) {
      (0, b) => Ok(abi::read::<abi::AttrOut>(&b).unwrap().attr),
      (e, _) => Err(-e),
    }
  }

  /// The node's file as the guest reads it: opened, read, closed.
  fn read(t: &mut T, node: u64) -> Result<Vec<u8>, i32> {
    let fh = open_fh(t, abi::OPEN, node, 0)?;
    let rd = abi::ReadIn { fh, offset: 0, size: 4096, ..Default::default() };
    let (e, b) = t.call(abi::READ, node, abi::bytes(&rd), 4096);
    t.call(abi::RELEASE, node, abi::bytes(&abi::ReleaseIn { fh, ..Default::default() }), 0);
    if e != 0 {
      return Err(-e);
    }

    Ok(b)
  }

  /// Makes `name` in `parent` holding `data`, as the guest's `echo > name`: its node.
  fn create(t: &mut T, parent: u64, name: &str, data: &[u8]) -> u64 {
    let c = abi::CreateIn { flags: 0o1102, mode: 0o100644, ..Default::default() }; // O_TRUNC
    let (e, b) = t.call(abi::CREATE, parent, &cat(&[abi::bytes(&c), &z(name)]), 256);
    assert_eq!(e, 0, "create {name}");
    let entry: abi::EntryOut = abi::read(&b).unwrap();
    let fh = abi::read::<abi::OpenOut>(&b[size_of::<abi::EntryOut>()..]).unwrap().fh;
    let w = abi::WriteIn { fh, size: data.len() as u32, ..Default::default() };
    let (e, _) = t.call(abi::WRITE, entry.nodeid, &cat(&[abi::bytes(&w), data]), 16);
    assert_eq!(e, 0, "write {name}");
    t.call(abi::RELEASE, entry.nodeid, abi::bytes(&abi::ReleaseIn { fh, ..Default::default() }), 0);
    entry.nodeid
  }

  /// The nodes whose attributes and pages a change drops.
  fn dropped(notes: &[Vec<u8>]) -> Vec<u64> {
    let x = notes
      .iter()
      .filter(|x| abi::read::<abi::OutHeader>(x).unwrap().error == abi::NOTIFY_INVAL_INODE);
    x.map(|x| abi::read::<abi::NotifyInvalInodeOut>(&x[16..]).unwrap().ino).collect()
  }

  /// The notes as text: `inode N`, `entry P name`, `delete P name`, `move P name P name N`, with
  /// ` dir`, ` modified` or ` quiet` for their flags.
  fn notes(notes: &[Vec<u8>]) -> Vec<String> {
    notes.iter().map(|x| note_text(x)).collect()
  }

  fn note_text(x: &[u8]) -> String {
    let b = &x[16..];
    let text = |at: usize, len: u32| String::from_utf8_lossy(&b[at..][..len as usize]).to_string();
    match abi::read::<abi::OutHeader>(x).unwrap().error {
      abi::NOTIFY_INVAL_INODE => {
        format!("inode {}", abi::read::<abi::NotifyInvalInodeOut>(b).unwrap().ino)
      }
      abi::NOTIFY_INVAL_ENTRY => {
        let o: abi::NotifyInvalEntryOut = abi::read(b).unwrap();
        format!("entry {} {}{}", o.parent, text(16, o.namelen), flagged(o.flags))
      }
      abi::NOTIFY_DELETE => {
        let o: abi::NotifyDeleteOut = abi::read(b).unwrap();
        format!("delete {} {}{}", o.parent, text(24, o.namelen), flagged(o.padding))
      }
      abi::NOTIFY_MOVE => move_text(b),
      x => format!("code {x}"),
    }
  }

  fn move_text(b: &[u8]) -> String {
    let o: abi::NotifyMoveOut = abi::read(b).unwrap();
    let (old, new) = (o.old_namelen as usize, o.new_namelen as usize);
    assert_eq!(b.len(), 42 + old + new);

    let (old, new) = (&b[40..][..old], &b[41 + old..][..new]);
    let (old, new) = (String::from_utf8_lossy(old), String::from_utf8_lossy(new));
    let (p, q, c) = (o.old_parent, o.new_parent, o.child);
    format!("move {p} {old} {q} {new} {c}{}", flagged(o.flags))
  }

  fn flagged(f: u32) -> String {
    let all = [(abi::INVAL_DIR, " dir"), (abi::INVAL_MODIFIED, " modified")];
    let all = all.into_iter().chain([(abi::INVAL_QUIET, " quiet")]);
    all.filter(|x| f & x.0 != 0).map(|x| x.1).collect()
  }

  /// The file's number on the Mac.
  fn ino(t: &T, name: &str) -> u64 {
    use std::os::unix::fs::MetadataExt;

    std::fs::symlink_metadata(t.dir.join(name)).unwrap().ino()
  }

  /// FSEvents' event at `name`, with the file's number.
  fn event(t: &T, name: &str, flags: u32, file: u64) -> Event {
    Event { path: t.mac_path(name), flags, file: Some(file) }
  }

  /// A rename on the Mac, FSEvents' two events of one file, is one move, for inotify's
  /// IN_MOVED_FROM and IN_MOVED_TO (compat.py's F5): a save, a folder's, in another case or
  /// normalization. One to or from a hidden name is told alone, never by that name; so are a
  /// hard link's two names.
  #[test]
  fn mac_renames_are_moves() {
    let mut rules = Rules::new(false);
    rules.home(Path::new(""));
    let mut t = T::with("moves", &["a", "b.tmp", "f/"], rules);
    let root = abi::ROOT_ID;

    // An editor's save: b.tmp onto a, FSEvents' event of the file replaced last.
    let (a, tmp) = (ino(&t, "a"), ino(&t, "b.tmp"));
    std::fs::rename(t.dir.join("b.tmp"), t.dir.join("a")).unwrap();
    let saved =
      [event(&t, "b.tmp", 0x1900, tmp), event(&t, "a", 0x800, tmp), event(&t, "a", 0x1900, a)];
    assert_eq!(notes(&t.s.changed(&saved)), [format!("move {root} b.tmp {root} a 0")]);

    // A file the guest knows, and a folder.
    let node = t.lookup(root, "a").unwrap().nodeid;
    std::fs::rename(t.dir.join("a"), t.dir.join("c")).unwrap();
    let n = t.s.changed(&[event(&t, "a", 0x800, tmp), event(&t, "c", 0x800, tmp)]);
    assert_eq!(notes(&n), [format!("inode {node}"), format!("move {root} a {root} c {node}")]);
    let f = ino(&t, "f");
    std::fs::rename(t.dir.join("f"), t.dir.join("g")).unwrap();
    let n = t.s.changed(&[event(&t, "f", 0x20900, f), event(&t, "g", 0x20800, f)]);
    assert_eq!(notes(&n), [format!("move {root} f {root} g 0 dir")]);

    // In another case, and to a name in either normalization.
    std::fs::rename(t.dir.join("c"), t.dir.join("C")).unwrap();
    let n = notes(&t.s.changed(&[event(&t, "c", 0x800, tmp), event(&t, "C", 0x800, tmp)]));
    assert_eq!(n.last().unwrap(), &format!("move {root} c {root} C {node}"));
    assert!(n[..n.len() - 1].iter().all(|x| x == &format!("inode {node}")), "{n:?}");
    std::fs::rename(t.dir.join("C"), t.dir.join("\u{e9}")).unwrap();
    let n = notes(&t.s.changed(&[event(&t, "C", 0x800, tmp), event(&t, "\u{e9}", 0x800, tmp)]));
    assert!(n.contains(&format!("entry {root} e\u{301} quiet")), "{n:?}");
    assert_eq!(n.last().unwrap(), &format!("move {root} C {root} \u{e9} {node}"));

    // To a hidden name and back: never by it.
    std::fs::rename(t.dir.join("\u{e9}"), t.dir.join(".x")).unwrap();
    let n = t.s.changed(&[event(&t, "\u{e9}", 0x800, tmp), event(&t, ".x", 0x800, tmp)]);
    assert_eq!(notes(&n), [format!("delete {root} \u{e9}"), format!("delete {root} e\u{301}")]);
    std::fs::rename(t.dir.join(".x"), t.dir.join("d")).unwrap();
    let n = t.s.changed(&[event(&t, ".x", 0x800, tmp), event(&t, "d", 0x800, tmp)]);
    assert_eq!(notes(&n), [format!("inode {node}"), format!("entry {root} d")]);

    // Two files' events, and a rename whose other half is in another batch: each alone.
    std::fs::write(t.dir.join("e"), b"").unwrap();
    let e = ino(&t, "e");
    let n = t.s.changed(&[event(&t, "d", 0x800, tmp), event(&t, "e", 0x800, e)]);
    assert_eq!(
      notes(&n),
      [format!("inode {node}"), format!("entry {root} d"), format!("entry {root} e")]
    );

    // A hard link made after a save, FSEvents' Renamed flag on both names: each alone.
    std::fs::hard_link(t.dir.join("e"), t.dir.join("h")).unwrap();
    let n = t.s.changed(&[event(&t, "e", 0x900, e), event(&t, "h", 0x900, e)]);
    assert_eq!(notes(&n), [format!("entry {root} e"), format!("entry {root} h")]);
  }

  /// A missing name the guest trusts as long as a name goes when the Mac makes a file by another
  /// case of it, as the volume finds the file by it (compat.py's F12); not when the guest does, as
  /// Linux's cache keeps it (MySQL's check of its data folder, compat.py's F8).
  #[test]
  fn misses_go_when_another_case_is_made() {
    let mut t = T::new("misses");
    t.s.watched();
    let told = Arc::new(Mutex::new(Vec::new()));
    let x = told.clone();
    t.s.telling(Box::new(move |n| x.lock().unwrap().extend(n)));
    let root = abi::ROOT_ID;
    for x in ["readme", "notes", "dir", "new"] {
      assert!(t.lookup(root, x).unwrap().entry_valid > 0);
    }

    // Another case of a missing name is missing for this time only.
    assert_eq!(t.lookup(root, "README").unwrap_err(), ENOENT);
    std::fs::write(t.dir.join("Readme"), b"").unwrap();
    let n = t.s.changed_at(&t.mac_path("Readme"), 0x100);
    let quiet = |x: &str| format!("entry {root} {x} quiet");
    assert_eq!(notes(&n), [quiet("readme"), format!("entry {root} Readme")]);
    assert!(
      notes(&t.s.changed_at(&t.mac_path("Readme"), 0x100)).iter().all(|x| x != &quiet("readme"))
    );

    let c = abi::CreateIn { flags: 0o102, mode: 0o100644, ..Default::default() };
    assert_eq!(t.call(abi::CREATE, root, &cat(&[abi::bytes(&c), &z("Notes")]), 256).0, 0);
    let m = abi::MkdirIn { mode: 0o755, umask: 0 };
    assert_eq!(t.call(abi::MKDIR, root, &cat(&[abi::bytes(&m), &z("DIR")]), 256).0, 0);
    assert_eq!(t.rename(root, "Notes", root, "NEW"), 0);
    assert_eq!(notes(&told.lock().unwrap()), Vec::<String>::new());
    // The Mac's change to one drops them.
    assert!(notes(&t.s.changed_at(&t.mac_path("DIR"), 0x1000)).contains(&quiet("dir")));

    // Not cached where a change seen meanwhile may have made the file before it was kept.
    let changes = t.s.mac_changes.load(Ordering::SeqCst);
    t.s.changed_at(&t.mac_path("Readme"), 0x1000);
    assert!(!t.s.missing(root, b"todo", changes));
    assert!(t.s.missing(root, b"todo", t.s.mac_changes.load(Ordering::SeqCst)));
  }

  /// A file removed or renamed by another case of its name: the guest's kernel holds the
  /// volume's name as another file's, which goes too (compat.py's F12).
  #[test]
  fn names_gone_by_another_case_go_by_the_volumes_too() {
    let mut t = T::with("unaliased", &["Readme", "Notes", "x"], Rules::new(false));
    let told = Arc::new(Mutex::new(Vec::new()));
    let x = told.clone();
    t.s.telling(Box::new(move |n| x.lock().unwrap().extend(n)));
    let root = abi::ROOT_ID;
    assert_eq!(t.call(abi::UNLINK, root, &z("readme"), 0).0, 0);
    assert_eq!(t.rename(root, "notes", root, "other"), 0);
    assert_eq!(t.rename(root, "x", root, "OTHER"), 0);

    let quiet = |x: &str| format!("entry {root} {x} quiet");
    let gone = [quiet("Readme"), quiet("Notes"), quiet("other"), quiet("OTHER")];
    assert_eq!(notes(&told.lock().unwrap()), gone);
    assert_eq!(t.list(root), ["other"]);
  }

  /// A file the Mac saves over stays its node, which a single-file bind mount holds for good
  /// (compat.py's F7), as does one removed and made anew, told after both; not one moved away,
  /// nor a folder, nor where the new file has a node.
  #[test]
  fn files_saved_over_on_the_mac_stay_their_nodes() {
    let mut t = T::with("saved-over", &["conf", "d/"], Rules::new(false));
    let root = abi::ROOT_ID;
    let conf = t.lookup(root, "conf").unwrap().nodeid;
    assert_eq!(read(&mut t, conf).unwrap(), b"secret");

    let old = ino(&t, "conf");
    std::fs::write(t.dir.join("conf.tmp"), b"v2").unwrap();
    let new = ino(&t, "conf.tmp");
    std::fs::rename(t.dir.join("conf.tmp"), t.dir.join("conf")).unwrap();
    assert_eq!(getattr(&mut t, conf).unwrap_err(), ESTALE);
    let saved = [
      event(&t, "conf.tmp", 0x1900, new),
      event(&t, "conf", 0x800, new),
      event(&t, "conf", 0x1900, old),
    ];
    let n = t.s.changed(&saved);
    assert_eq!(notes(&n), [format!("move {root} conf.tmp {root} conf 0"), format!("inode {conf}")]);
    assert_eq!(read(&mut t, conf).unwrap(), b"v2");
    assert_eq!(getattr(&mut t, conf).unwrap().ino, new);
    assert_eq!(t.lookup(root, "conf").unwrap().nodeid, conf);

    // Removed, then made anew.
    std::fs::remove_file(t.dir.join("conf")).unwrap();
    std::fs::write(t.dir.join("conf"), b"v3").unwrap();
    let made = ino(&t, "conf");
    let n = t.s.changed(&[event(&t, "conf", 0x1200, new), event(&t, "conf", 0x1100, made)]);
    let (inode, delete) = (format!("inode {conf}"), format!("delete {root} conf"));
    assert_eq!(notes(&n), [inode.clone(), delete, inode, format!("entry {root} conf")]);
    assert_eq!(read(&mut t, conf).unwrap(), b"v3");

    // Moved away, as vim keeps a backup, and another file made by the name.
    std::fs::rename(t.dir.join("conf"), t.dir.join("conf~")).unwrap();
    std::fs::write(t.dir.join("conf"), b"v4").unwrap();
    let n = t.s.changed(&[event(&t, "conf", 0x800, made), event(&t, "conf~", 0x800, made)]);
    assert_eq!(notes(&n).last().unwrap(), &format!("move {root} conf {root} conf~ {conf}"));
    assert_eq!(read(&mut t, conf).unwrap(), b"v3");
    assert_ne!(t.lookup(root, "conf").unwrap().nodeid, conf);

    // The new file with a node of its own already, and a folder.
    let v4 = t.lookup(root, "conf").unwrap().nodeid;
    let backup = ino(&t, "conf~");
    std::fs::rename(t.dir.join("conf"), t.dir.join("conf~")).unwrap();
    t.s.changed(&[event(&t, "conf~", 0x800, backup)]);
    assert_eq!(getattr(&mut t, conf).unwrap_err(), ESTALE);
    assert_eq!(read(&mut t, v4).unwrap(), b"v4");

    let d = t.lookup(root, "d").unwrap().nodeid;
    let folder = ino(&t, "d");
    std::fs::remove_dir(t.dir.join("d")).unwrap();
    std::fs::create_dir(t.dir.join("d")).unwrap();
    let n = t.s.changed(&[event(&t, "d", 0x20200, folder)]);
    assert_eq!(notes(&n), [format!("inode {d}"), format!("delete {root} d dir")]);
    assert_eq!(getattr(&mut t, d).unwrap_err(), ESTALE);

    // Removed on the Mac and made again by the guest before FSEvents told of it: no news.
    std::fs::write(t.dir.join("g"), b"").unwrap();
    let (g, old) = (t.lookup(root, "g").unwrap().nodeid, ino(&t, "g"));
    std::fs::remove_file(t.dir.join("g")).unwrap();
    let c = abi::CreateIn { flags: 0o102, mode: 0o100644, ..Default::default() };
    assert_eq!(t.call(abi::CREATE, root, &cat(&[abi::bytes(&c), &z("g")]), 256).0, 0);
    assert_eq!(notes(&t.s.changed(&[event(&t, "g", 0x200, old)])), [format!("inode {g}")]);
  }

  /// A node that takes the file saved over its own takes the class of its path, never the old
  /// file's: a file the guest could write, moved under a read-only rule, then saved over there
  /// with a file of two names, which `place_file` leaves to the node.
  #[test]
  fn files_saved_over_take_their_paths_class() {
    let mut rules = Rules::new(false);
    rules.add(Path::new("ro"), true);
    let mut t = T::with("saved-over-ro", &["a", "ro/"], rules);
    t.s.watched();
    let a = t.lookup(abi::ROOT_ID, "a").unwrap().nodeid;
    let old = ino(&t, "a");
    std::fs::rename(t.dir.join("a"), t.dir.join("ro/f")).unwrap();
    t.s.changed(&[event(&t, "a", 0x800, old), event(&t, "ro/f", 0x800, old)]);

    std::fs::write(t.dir.join("ro/f.tmp"), b"y").unwrap();
    std::fs::hard_link(t.dir.join("ro/f.tmp"), t.dir.join("ro/y2")).unwrap();
    let new = ino(&t, "ro/f.tmp");
    std::fs::rename(t.dir.join("ro/f.tmp"), t.dir.join("ro/f")).unwrap();
    let saved = [
      event(&t, "ro/f.tmp", 0x1900, new),
      event(&t, "ro/f", 0x800, new),
      event(&t, "ro/f", 0x1900, old),
    ];
    t.s.changed(&saved);
    assert_eq!(getattr(&mut t, a).unwrap().ino, new);
    assert_eq!(open_fh(&mut t, abi::OPEN, a, 2).unwrap_err(), EROFS);
    let sa = abi::SetattrIn { valid: abi::FATTR_SIZE, ..Default::default() };
    assert_eq!(t.call(abi::SETATTR, a, abi::bytes(&sa), 256).0, -EROFS);
    assert_eq!(std::fs::read(t.dir.join("ro/f")).unwrap(), b"y");
  }

  /// A file the guest has open, or maps, keeps its node when the Mac saves over it, as on main:
  /// the new file gets one of its own, so one inode never caches pages of both. An open that
  /// found the old file as the node took the new is looked up again.
  #[test]
  fn files_open_when_saved_over_keep_their_nodes() {
    let mut t = T::with("saved-over-open", &["conf"], Rules::new(false));
    t.s.watched();
    let root = abi::ROOT_ID;
    let conf = t.lookup(root, "conf").unwrap().nodeid;
    let fh = open_fh(&mut t, abi::OPEN, conf, 0).unwrap();
    let old = ino(&t, "conf");
    std::fs::write(t.dir.join("conf.tmp"), b"v2").unwrap();
    let new = ino(&t, "conf.tmp");
    std::fs::rename(t.dir.join("conf.tmp"), t.dir.join("conf")).unwrap();
    let saved = [
      event(&t, "conf.tmp", 0x1900, new),
      event(&t, "conf", 0x800, new),
      event(&t, "conf", 0x1900, old),
    ];
    t.s.changed(&saved);

    let rd = abi::ReadIn { fh, offset: 0, size: 64, ..Default::default() };
    assert_eq!(t.call(abi::READ, conf, abi::bytes(&rd), 64), (0, b"secret".to_vec()));
    assert_eq!(getattr(&mut t, conf).unwrap().ino, old);
    let v2 = t.lookup(root, "conf").unwrap().nodeid;
    assert_ne!(v2, conf);
    assert_eq!(read(&mut t, v2).unwrap(), b"v2");
    t.call(abi::RELEASE, conf, abi::bytes(&abi::ReleaseIn { fh, ..Default::default() }), 0);

    // An open that found the old file before the node took the new one adds no handle of it.
    let fd = OwnedFd::from(std::fs::File::open(t.dir.join("conf")).unwrap());
    std::fs::write(t.dir.join("conf.tmp"), b"v3").unwrap();
    let v3 = ino(&t, "conf.tmp");
    std::fs::rename(t.dir.join("conf.tmp"), t.dir.join("conf")).unwrap();
    let saved = [
      event(&t, "conf.tmp", 0x1900, v3),
      event(&t, "conf", 0x800, v3),
      event(&t, "conf", 0x1900, new),
    ];
    t.s.changed(&saved);
    assert_eq!(getattr(&mut t, v2).unwrap().ino, v3);
    assert_eq!(t.s.add_handle(v2, fd).unwrap_err(), ESTALE);
    assert_eq!(read(&mut t, v2).unwrap(), b"v3");
  }

  /// What a container does in a shared folder (compat.py's F17): lists, reads, writes, makes,
  /// renames and removes, and sees the Mac's edits.
  fn works(t: &mut T) {
    std::fs::write(t.dir.join("a.txt"), b"hello").unwrap();
    std::fs::create_dir(t.dir.join("sub")).unwrap();
    std::fs::write(t.dir.join("sub/b"), b"").unwrap();
    assert_eq!(t.list(abi::ROOT_ID), ["a.txt", "sub"]);
    let a = t.lookup(abi::ROOT_ID, "a.txt").unwrap();
    assert_eq!(a.attr.size, 5);
    assert_eq!(read(t, a.nodeid).unwrap(), b"hello");
    let sub = t.lookup(abi::ROOT_ID, "sub").unwrap().nodeid;
    assert_eq!(t.list(sub), ["b"]);

    // Listed with attributes, each file a node of its own, reached again.
    let rd = abi::ReadIn { size: 4096, ..Default::default() };
    let (e, b) = t.call(abi::READDIRPLUS, abi::ROOT_ID, abi::bytes(&rd), 4096);
    assert_eq!(e, 0);
    let mut at = 0;
    let mut listed = Vec::new();
    while at < b.len() {
      let entry: abi::EntryOut = abi::read(&b[at..]).unwrap();
      let d: abi::Dirent = abi::read(&b[at + size_of::<abi::EntryOut>()..]).unwrap();
      if entry.nodeid != 0 {
        listed.push((entry.nodeid, entry.attr.size));
      }

      at += abi::direntplus_size(d.namelen as usize);
    }

    listed.sort();
    assert_eq!(listed.len(), 2);
    assert!(listed.contains(&(a.nodeid, 5)) && listed.iter().any(|x| x.0 == sub));
    for (node, _) in listed {
      assert!(getattr(t, node).is_ok());
    }

    let new = create(t, abi::ROOT_ID, "new.txt", b"hi");
    let m = abi::MkdirIn { mode: 0o755, umask: 0 };
    let (e, b) = t.call(abi::MKDIR, abi::ROOT_ID, &cat(&[abi::bytes(&m), &z("made")]), 256);
    assert_eq!(e, 0);
    let made = abi::read::<abi::EntryOut>(&b).unwrap().nodeid;
    let f = create(t, made, "f", b"");
    let now = abi::FATTR_MTIME | abi::FATTR_MTIME_NOW | abi::FATTR_ATIME | abi::FATTR_ATIME_NOW;
    let sa = abi::SetattrIn { valid: now, ..Default::default() };
    assert_eq!(t.call(abi::SETATTR, f, abi::bytes(&sa), 256).0, 0, "touch");

    // Moved into a folder, then the folder renamed: the same nodes, reached where they are.
    assert_eq!(t.rename(abi::ROOT_ID, "new.txt", made, "moved.txt"), 0);
    assert_eq!(t.lookup(made, "moved.txt").unwrap().nodeid, new);
    assert_eq!(t.rename(abi::ROOT_ID, "made", abi::ROOT_ID, "made2"), 0);
    assert_eq!(t.lookup(abi::ROOT_ID, "made2").unwrap().nodeid, made);
    assert_eq!(t.lookup(abi::ROOT_ID, "made").unwrap_err(), ENOENT);
    assert_eq!(read(t, new).unwrap(), b"hi");
    assert_eq!(getattr(t, f).unwrap().size, 0);
    assert_eq!(t.list(made), ["f", "moved.txt"]);

    // The Mac's edit drops what the guest cached of the file.
    std::fs::write(t.dir.join("a.txt"), b"hello again").unwrap();
    assert_eq!(dropped(&t.s.changed_at(&t.mac_path("a.txt"), 0x1000)), [a.nodeid]);
    assert_eq!(read(t, a.nodeid).unwrap(), b"hello again");

    for name in ["moved.txt", "f"] {
      assert_eq!(t.call(abi::UNLINK, made, &z(name), 0).0, 0, "{name}");
    }

    assert_eq!(t.call(abi::RMDIR, abi::ROOT_ID, &z("made2"), 0).0, 0);
    assert_eq!(t.list(abi::ROOT_ID), ["a.txt", "sub"]);
    assert_eq!(getattr(t, new).unwrap_err(), ESTALE);

    // Two names exchanged, or EINVAL where the volume can't: never one renamed over the other.
    std::fs::write(t.dir.join("sub/c"), b"c").unwrap();
    let rn = abi::Rename2In { newdir: sub, flags: 2, padding: 0 };
    let (e, _) = t.call(abi::RENAME2, sub, &cat(&[abi::bytes(&rn), &z("b"), &z("c")]), 0);
    let want: [&[u8]; 2] = if e == 0 { [b"c", b""] } else { [b"", b"c"] };
    assert!(e == 0 || e == -EINVAL, "{e}");
    assert_eq!(["b", "c"].map(|x| std::fs::read(t.dir.join("sub").join(x)).unwrap()), want);

    // Linux spells names composed, HFS+, exFAT and FAT keep them decomposed: the guest's
    // spelling finds what it made, and what the Mac made.
    std::fs::create_dir(t.dir.join("e\u{301}")).unwrap();
    std::fs::write(t.dir.join("e\u{301}/e\u{301}.txt"), b"mac").unwrap();
    let e = t.lookup(abi::ROOT_ID, "\u{e9}").unwrap().nodeid;
    assert_eq!(t.lookup(abi::ROOT_ID, "e\u{301}").unwrap().nodeid, e);
    let m = abi::MkdirIn { mode: 0o755, umask: 0 };
    assert_eq!(t.call(abi::MKDIR, e, &cat(&[abi::bytes(&m), &z("\u{e9}")]), 256).0, 0);
    assert!(t.lookup(e, "\u{e9}").is_ok());
    let txt = create(t, e, "\u{e9}.txt", b"new");
    assert_eq!(t.lookup(e, "e\u{301}.txt").unwrap().nodeid, txt);
    assert_eq!(read(t, txt).unwrap(), b"new");

    // Saved over, then removed, by the guest's spelling.
    let saved = create(t, e, "tmp", b"saved");
    assert_eq!(t.rename(e, "tmp", e, "\u{e9}.txt"), 0);
    assert_eq!(t.lookup(e, "\u{e9}.txt").unwrap().nodeid, saved);
    assert_eq!(std::fs::read(t.dir.join("e\u{301}/e\u{301}.txt")).unwrap(), b"saved");
    assert_eq!(t.list(e).len(), 2);
    assert_eq!(t.call(abi::UNLINK, e, &z("\u{e9}.txt"), 0).0, 0);
    assert_eq!(t.call(abi::RMDIR, e, &z("\u{e9}"), 0).0, 0);
    assert_eq!(t.call(abi::RMDIR, abi::ROOT_ID, &z("\u{e9}"), 0).0, 0);
    assert_eq!(t.list(abi::ROOT_ID), ["a.txt", "sub"]);
  }

  /// On APFS each node is found by its inode, as fast as before: no paths kept.
  #[test]
  fn folders_work() {
    let mut t = T::new("works");
    works(&mut t);
    let n = t.s.nodes.lock().unwrap();
    assert!(!n.ids[&abi::ROOT_ID].by_path);
    assert!(n.paths.is_empty() && n.at.is_empty() && n.keys.len() > 1);
    drop(n);

    let st = mac::lstat(&CString::new(t.mac_path("a.txt")).unwrap()).unwrap();
    assert_eq!(finds_no_path(&st, t.mac_path("a.txt").as_slice()), Some(false));
    // Only a volume that can't find paths is found by path: a file renamed or removed meanwhile,
    // or an error that may pass, tells nothing.
    assert_eq!(finds_no_path(&st, b"/elsewhere"), None, "renamed");
    let gone = Stat { ino: u64::MAX >> 1, ..st };
    assert_eq!(finds_no_path(&gone, b"/elsewhere"), None, "removed");
  }

  #[test]
  fn folders_work_where_no_inode_finds_a_path() {
    let mut t = T::new("works-by-path");
    t.s.found_by_path();
    works(&mut t);
    let n = t.s.nodes.lock().unwrap();
    assert!(n.ids.values().all(|x| x.by_path));
    assert_eq!(n.at.len(), n.paths.len());
  }

  /// On a volume that finds no path by inode (exFAT, FAT), a node keeps the path the guest found
  /// it by and moved it to, and is the file there of its kind. A file the Mac moves or removes is
  /// gone, as one removed is, and its name finds the file there now.
  #[test]
  fn nodes_keep_their_paths_where_no_inode_finds_one() {
    use std::os::unix::fs::MetadataExt;

    let mut t = T::with("by-path", &["x", "y", "p", "q/r", "m", "c"], Rules::new(false));
    t.s.found_by_path();
    let [x, y, p, q, m, c] = ["x", "y", "p", "q", "m", "c"].map(|n| t.lookup(abi::ROOT_ID, n));
    let [x, y, p, q, m, c] = [x, y, p, q, m, c].map(|e| e.unwrap().nodeid);
    let r = t.lookup(q, "r").unwrap().nodeid;

    // Moved over another: that one is gone, but for what the guest has open of it.
    let fh = open_fh(&mut t, abi::OPEN, y, 0).unwrap();
    assert_eq!(t.rename(abi::ROOT_ID, "x", abi::ROOT_ID, "y"), 0);
    assert_eq!(t.lookup(abi::ROOT_ID, "y").unwrap().nodeid, x);
    assert_eq!(getattr(&mut t, y).unwrap().nlink, 0);
    let rd = abi::ReadIn { fh, size: 64, ..Default::default() };
    assert_eq!(t.call(abi::READ, y, abi::bytes(&rd), 64), (0, b"secret".to_vec()));
    t.call(abi::RELEASE, y, abi::bytes(&abi::ReleaseIn { fh, ..Default::default() }), 0);
    assert_eq!(getattr(&mut t, y).unwrap_err(), ESTALE);

    // Exchanged, a folder with what is in it.
    let rn = abi::Rename2In { newdir: abi::ROOT_ID, flags: 2, padding: 0 };
    let (e, _) = t.call(abi::RENAME2, abi::ROOT_ID, &cat(&[abi::bytes(&rn), &z("p"), &z("q")]), 0);
    assert_eq!(e, 0);
    assert_eq!(getattr(&mut t, q).unwrap().mode & S_IFMT, S_IFDIR);
    assert_eq!(t.lookup(abi::ROOT_ID, "p").unwrap().nodeid, q);
    assert_eq!(t.lookup(abi::ROOT_ID, "q").unwrap().nodeid, p);
    assert_eq!(read(&mut t, r).unwrap(), b"secret");

    // Removed, then made again: another node.
    assert_eq!(t.call(abi::UNLINK, abi::ROOT_ID, &z("y"), 0).0, 0);
    std::fs::write(t.dir.join("y"), b"new").unwrap();
    assert_eq!(getattr(&mut t, x).unwrap_err(), ESTALE);
    assert_ne!(t.lookup(abi::ROOT_ID, "y").unwrap().nodeid, x);

    // Moved on the Mac: gone, and found again by the name.
    std::fs::rename(t.dir.join("m"), t.dir.join("m2")).unwrap();
    assert_eq!(read(&mut t, m).unwrap_err(), ESTALE);
    let m2 = t.lookup(abi::ROOT_ID, "m2").unwrap().nodeid;
    assert_ne!(m2, m);

    // FSEvents may spell the name otherwise than it is stored.
    std::fs::write(t.dir.join("m2"), b"edited").unwrap();
    assert_eq!(dropped(&t.s.changed_at(&t.mac_path("M2"), 0x1000)), [m2]);

    // Saved over on the Mac, as an editor does, or written again, which numbers it anew on
    // exFAT: the same node, its cache dropped. A folder there now is another node.
    let old = std::fs::metadata(t.dir.join("c")).map(|x| x.ino()).unwrap();
    std::fs::write(t.dir.join("c.tmp"), b"v2").unwrap();
    std::fs::rename(t.dir.join("c.tmp"), t.dir.join("c")).unwrap();
    assert_eq!(dropped(&t.s.changed_at(&t.mac_path("c"), 0x800)), [c]);
    assert_eq!(read(&mut t, c).unwrap(), b"v2");
    assert_eq!(t.lookup(abi::ROOT_ID, "c").unwrap().nodeid, c);
    let ino = std::fs::metadata(t.dir.join("c")).map(|x| x.ino()).unwrap();
    assert_eq!(getattr(&mut t, c).unwrap().ino, ino);

    let n = t.s.nodes.lock().unwrap();
    let dev = n.ids[&c].dev;
    assert_eq!(n.ids[&c].ino, ino, "numbered anew");
    assert!(n.keys.get(&(dev, ino)) == Some(&c) && !n.keys.contains_key(&(dev, old)));
    drop(n);

    // Its old number passes to a file the Mac makes: that one is neither the node's file nor
    // read-only as the node is.
    std::fs::write(t.dir.join("n"), b"").unwrap();
    let st = mac::lstat(&CString::new(t.mac_path("n")).unwrap()).unwrap();
    let mut n = t.s.nodes.lock().unwrap();
    n.keys.insert((st.dev, st.ino), c);
    n.ids.get_mut(&c).unwrap().place.class = Class::Ro;
    drop(n);
    assert!(dropped(&t.s.changed_at(&t.mac_path("n"), 0x1000)).is_empty());
    assert!(!t.s.known_read_only(&st));
    std::fs::remove_file(t.dir.join("c")).unwrap();
    std::fs::create_dir(t.dir.join("c")).unwrap();
    assert_eq!(getattr(&mut t, c).unwrap_err(), ESTALE);
    assert_ne!(t.lookup(abi::ROOT_ID, "c").unwrap().nodeid, c);

    // Removed on the Mac: the node's path goes as FSEvents tells, so a file made there later is
    // another node. The guest hears of it by its own spelling too, as `rm M2` is told as `M2`.
    std::fs::remove_file(t.dir.join("m2")).unwrap();
    let n = t.s.changed_at(&t.mac_path("M2"), 0x200);
    assert_eq!(n.iter().map(|x| &x[40..x.len() - 1]).collect::<Vec<_>>(), [b"M2", b"m2"]);
    assert!(!t.s.nodes.lock().unwrap().paths.contains_key(&m2));
    std::fs::write(t.dir.join("m2"), b"").unwrap();
    assert_ne!(t.lookup(abi::ROOT_ID, "m2").unwrap().nodeid, m2);

    // A path found before the guest's rename is found again: it may lead nowhere now.
    std::fs::write(t.dir.join("late"), b"").unwrap();
    let st = mac::lstat(&CString::new(t.mac_path("late")).unwrap()).unwrap();
    let root = t.s.node(abi::ROOT_ID).unwrap();
    let kept = t.s.path_for(&st, abi::ROOT_ID, &root, b"late").unwrap();
    assert_eq!(t.rename(abi::ROOT_ID, "m2", abi::ROOT_ID, "m3"), 0);
    assert_eq!(t.s.add(&st, root.place, kept), Err(EAGAIN));

    // A removal FSEvents tells after the guest found the name again, made anew, keeps its node.
    let since = t.s.nodes.lock().unwrap().finds;
    let late = t.lookup(abi::ROOT_ID, "late").unwrap().nodeid;
    t.s.nodes.lock().unwrap().move_paths(&[(&t.mac_path("late"), None)], Some((since, &[])));
    assert!(t.s.nodes.lock().unwrap().paths.contains_key(&late));

    // So does a node the guest renamed there.
    let since = t.s.nodes.lock().unwrap().finds;
    assert_eq!(t.rename(abi::ROOT_ID, "late", abi::ROOT_ID, "later"), 0);
    t.s.nodes.lock().unwrap().move_paths(&[(&t.mac_path("later"), None)], Some((since, &[])));
    assert!(t.s.nodes.lock().unwrap().paths.contains_key(&late));

    // The guest's rename in a folder it renames meanwhile: paths found before are found again.
    let moved = t.s.nodes.lock().unwrap().moved;
    let (a, b) = (t.mac_path("later"), t.mac_path("latest"));
    assert_eq!(t.rename(abi::ROOT_ID, "later", abi::ROOT_ID, "late"), 0);
    assert!(!t.s.nodes.lock().unwrap().move_paths_at(moved, &[(&a, Some(&b))]));
    assert_eq!(t.s.nodes.lock().unwrap().paths[&late][..], t.mac_path("late"));

    // FAT tells Ж from ж, which fold the same: a move of one takes nothing of the other's.
    {
      let mut n = t.s.nodes.lock().unwrap();
      let node = n.ids[&r];
      for (id, path) in [(1001, "\u{416}/f"), (1002, "\u{436}")] {
        n.ids.insert(id, node);
        n.set_path(id, Some(Arc::from(t.mac_path(path))));
      }

      n.move_paths(&[(&t.mac_path("\u{436}"), Some(&t.mac_path("new")))], None);
      assert_eq!(n.paths[&1001][..], t.mac_path("\u{416}/f"));
      assert_eq!(n.paths[&1002][..], t.mac_path("new"));
      for id in [1001, 1002] {
        n.set_path(id, None);
        n.ids.remove(&id);
      }
    }

    // Forgotten, its path goes too.
    t.call(abi::FORGET, r, abi::bytes(&abi::ForgetIn { nlookup: 1 }), 0);
    let n = t.s.nodes.lock().unwrap();
    assert!(!n.paths.contains_key(&r) && n.at.iter().all(|x| x.1 != r));
    assert_eq!(n.at.len(), n.paths.len());
  }

  /// Files whose names fold alike but a volume keeps apart, ß and ss on each and Ж and ж on FAT,
  /// keep a node and a path each: the Mac's change of one reaches its own node.
  #[test]
  fn nodes_folded_alike_keep_their_own_paths() {
    let mut t = T::with("by-path-twins", &["ss"], Rules::new(false));
    t.s.found_by_path();
    let ss = t.lookup(abi::ROOT_ID, "ss").unwrap().nodeid;
    let st = mac::lstat(&CString::new(t.mac_path("ss")).unwrap()).unwrap();
    let other = Stat { ino: st.ino + 1, ..st };

    let mut n = t.s.nodes.lock().unwrap();
    // As the guest's lookup of ß on FAT makes it: another file, another number.
    let node = Node { ino: other.ino, ..n.ids[&ss] };
    n.ids.insert(1001, node);
    n.keys.insert((other.dev, other.ino), 1001);
    n.set_path(1001, Some(Arc::from(t.mac_path("\u{df}"))));

    assert_eq!(n.paths[&ss][..], t.mac_path("ss"));
    assert_eq!(n.find(&t.mac_path("ss"), &st).map(|x| x.0), Some(ss));
    assert_eq!(n.find(&t.mac_path("\u{df}"), &other).map(|x| x.0), Some(1001));
    assert_eq!(n.find(&t.mac_path("SS"), &st).map(|x| x.0), Some(ss));

    // The same name, but for the normalization, is one file on every volume: it takes the path.
    n.set_path(1001, Some(Arc::from(t.mac_path("ss"))));
    assert!(!n.paths.contains_key(&ss));
    assert_eq!(n.at.len(), n.paths.len());
  }

  /// Names folded alike that FAT keeps apart, ß and ss here: the Mac's change of one finds the
  /// other's node only while its path holds that file, a lookup takes it by its number only
  /// where its path holds no other, and the guest's removal or rename over one keeps the other.
  #[test]
  fn names_folded_alike_stay_apart_by_spelling() {
    let mut t = T::with("by-path-apart", &["ss/x", "other"], Rules::new(false));
    t.s.found_by_path();
    let ss = t.lookup(abi::ROOT_ID, "ss").unwrap().nodeid;
    let x = t.lookup(ss, "x").unwrap().nodeid;
    let stat = |t: &T, x: &str| mac::lstat(&CString::new(t.mac_path(x)).unwrap()).unwrap();
    let (st, other) = (stat(&t, "ss"), stat(&t, "other"));
    let other = Stat { mode: st.mode, ..other };
    assert_eq!(t.s.known(&t.mac_path("SS"), &st), Some(ss));
    assert_eq!(t.s.known(&t.mac_path("\u{df}"), &other), None);

    // The guest removes ß, or renames a file over it, which has no node yet.
    t.s.nodes.lock().unwrap().move_paths(&[(&t.mac_path("\u{df}"), None)], None);
    let n = t.s.nodes.lock().unwrap();
    assert_eq!(n.paths[&x][..], t.mac_path("ss/x"));
    drop(n);

    // ß took the cluster ss had, by which the node knew it.
    let stale = Stat { ino: st.ino + 1000, ..st };
    t.s.nodes.lock().unwrap().numbered(ss, &stale);
    let moved = t.s.nodes.lock().unwrap().moved;
    let kept = Some((Arc::from(t.mac_path("\u{df}")), moved));
    let place = t.s.node(abi::ROOT_ID).unwrap().place;
    assert_ne!(t.s.add(&stale, place, kept), Ok(ss));
    assert_eq!(t.s.nodes.lock().unwrap().paths[&ss][..], t.mac_path("ss"));

    // FSEvents spells a removal as the Mac's call did: in another case where none is so.
    t.s.nodes.lock().unwrap().move_paths(&[(&t.mac_path("SS"), None)], Some((u64::MAX, &[])));
    assert!(!t.s.nodes.lock().unwrap().paths.contains_key(&x));
  }

  /// A removal FSEvents tells of, spelled as the Mac's call did and its folders as their first
  /// lookups did (`DOCS` for `Docs`), takes the nodes at it in any spelling but those whose own
  /// path still holds a file, as FAT's `Ж` beside `ж`, and those found since.
  #[test]
  fn removals_told_keep_the_names_still_there() {
    let t = T::new("told-removal");
    let mut n = t.s.nodes.lock().unwrap();
    let node = n.ids[&abi::ROOT_ID];
    let upper = t.mac_path("Docs/\u{416}");
    let lower = t.mac_path("Docs/\u{436}");
    for (id, path) in [(1001, &upper), (1002, &lower), (1003, &t.mac_path("Docs/\u{416}/f"))] {
      n.ids.insert(id, node);
      n.set_path(id, Some(Arc::from(&path[..])));
    }

    let alive = [Arc::from(&upper[..])];
    let removed = t.mac_path("DOCS/\u{436}");
    assert_eq!(n.gone(&removed, u64::MAX, &alive).as_deref(), Some(&lower[..]));
    assert!(n.paths.contains_key(&1001) && n.paths.contains_key(&1003));
    assert!(!n.paths.contains_key(&1002));

    // Found again since the removal: `ж` keeps its path, and `Ж` its own.
    n.set_path(1002, Some(Arc::from(&lower[..])));
    n.ids.get_mut(&1002).unwrap().found = 2;
    n.gone(&removed, 1, &alive);
    assert!(n.paths.contains_key(&1001) && n.paths.contains_key(&1002));
  }

  /// On a volume found by path no node reaches a file out of the share: the guest's rename moves
  /// the paths under a folder it forgot, and a symlink put where a folder on a node's path was
  /// leads nowhere.
  #[test]
  fn nodes_by_path_stay_in_the_share() {
    stay_in_the_share(&std::env::temp_dir());
  }

  /// As `nodes_by_path_stay_in_the_share`, in `base`.
  fn stay_in_the_share(base: &Path) {
    let mut t = T::on(base, "by-path-out", &["d/secret"], Rules::new(false));
    let out = t.dir.with_extension("out");
    let _ = std::fs::remove_dir_all(&out);
    std::fs::create_dir_all(&out).unwrap();
    std::fs::write(out.join("secret"), b"outside!").unwrap();
    let out = out.canonicalize().unwrap();

    // The guest renames a folder it forgot, and makes a symlink by its old name.
    t.s.found_by_path();
    let d = t.lookup(abi::ROOT_ID, "d").unwrap().nodeid;
    let f = t.lookup(d, "secret").unwrap().nodeid;
    t.call(abi::FORGET, d, abi::bytes(&abi::ForgetIn { nlookup: 1 }), 0);
    assert_eq!(t.rename(abi::ROOT_ID, "d", abi::ROOT_ID, "e"), 0);
    let ln = cat(&[&z("d"), &z(out.to_str().unwrap())]);
    assert_eq!(t.call(abi::SYMLINK, abi::ROOT_ID, &ln, 256).0, 0);
    assert_eq!(getattr(&mut t, f).unwrap().size, 6);
    assert_eq!(read(&mut t, f).unwrap(), b"secret");

    // Moved on the Mac, with a symlink in its place, before FSEvents tells.
    std::fs::rename(t.dir.join("e"), t.dir.join("e2")).unwrap();
    std::os::unix::fs::symlink(&out, t.dir.join("e")).unwrap();
    assert_eq!(getattr(&mut t, f).unwrap_err(), ESTALE);
    assert_eq!(read(&mut t, f).unwrap_err(), ESTALE);
    let _ = std::fs::remove_dir_all(&out);
  }

  /// On a volume found by path, a node's path matches in any spelling the volume finds its name
  /// by: FSEvents spells a removal as the call did, and a folder the Mac renames in another case
  /// keeps its nodes, now by the new name.
  #[test]
  fn nodes_by_path_match_names_in_any_spelling() {
    names_in_any_spelling(&std::env::temp_dir());
  }

  /// As `nodes_by_path_match_names_in_any_spelling`, in `base`.
  fn names_in_any_spelling(base: &Path) {
    let mut t = T::on(base, "by-path-spelling", &["m2", "d/x"], Rules::new(false));
    if !t.dir.join("M2").exists() {
      return; // a case-sensitive volume
    }

    t.s.found_by_path();
    let has_path = |t: &T, id| t.s.nodes.lock().unwrap().paths.contains_key(&id);
    let m2 = t.lookup(abi::ROOT_ID, "m2").unwrap().nodeid;
    std::fs::remove_file(t.dir.join("M2")).unwrap();
    t.s.changed_at(&t.mac_path("M2"), 0x200);
    assert!(!has_path(&t, m2));

    // Kept decomposed, removed by the composed name, as FAT and APFS take it (exFAT finds the
    // file by it, but won't remove it).
    std::fs::write(t.dir.join("e\u{301}"), b"").unwrap();
    let e = t.lookup(abi::ROOT_ID, "e\u{301}").unwrap().nodeid;
    std::fs::remove_file(t.dir.join("e\u{301}")).unwrap();
    t.s.changed_at(&t.mac_path("\u{e9}"), 0x200);
    assert!(!has_path(&t, e));

    let d = t.lookup(abi::ROOT_ID, "d").unwrap().nodeid;
    let x = t.lookup(d, "x").unwrap().nodeid;
    std::fs::rename(t.dir.join("d"), t.dir.join("D")).unwrap();
    t.s.changed_at(&t.mac_path("d"), 0x800 | 0x20000);
    t.s.changed_at(&t.mac_path("D"), 0x800 | 0x20000);
    assert_eq!(t.lookup(abi::ROOT_ID, "D").unwrap().nodeid, d);
    assert_eq!(t.lookup(abi::ROOT_ID, "d").unwrap().entry_valid, 0);
    assert_eq!(t.lookup(d, "x").unwrap().nodeid, x);
    assert_eq!(t.s.nodes.lock().unwrap().paths[&x][..], t.mac_path("D/x"));
    assert_eq!(t.call(abi::UNLINK, d, &z("x"), 0).0, 0);
    std::fs::write(t.dir.join("D/x"), b"new").unwrap();
    assert_eq!(getattr(&mut t, x).unwrap_err(), ESTALE);
  }

  /// On a volume found by path, a file the Mac spells anew in another normalization, then saves
  /// over, is still the node's, with new contents: exFAT numbers a file anew at each write.
  #[test]
  fn nodes_by_path_take_saves_in_any_normalization() {
    let mut t = T::with("by-path-nfd-save", &["\u{e9}"], Rules::new(false));
    t.s.found_by_path();
    let e = t.lookup(abi::ROOT_ID, "\u{e9}").unwrap().nodeid;
    std::fs::rename(t.dir.join("\u{e9}"), t.dir.join("e\u{301}")).unwrap();
    std::fs::write(t.dir.join("tmp"), b"saved").unwrap();
    std::fs::rename(t.dir.join("tmp"), t.dir.join("e\u{301}")).unwrap();
    assert_eq!(t.lookup(abi::ROOT_ID, "\u{e9}").unwrap().nodeid, e);
    assert_eq!(read(&mut t, e).unwrap(), b"saved");
  }

  /// The tests above on each folder in `LODKA_TEST_VOLUMES` (`:`-separated), as on exFAT, FAT or
  /// HFS+ disk images mounted on the test Mac; nothing without it.
  #[test]
  fn folders_work_on_other_volumes() {
    let Ok(dirs) = std::env::var("LODKA_TEST_VOLUMES") else { return };
    for dir in dirs.split(':').filter(|x| !x.is_empty()) {
      let mut t = T::on(Path::new(dir), "volume", &[], Rules::new(false));
      let by_path = t.s.node(abi::ROOT_ID).unwrap().by_path;
      eprintln!("{dir}: nodes found by {}", if by_path { "path" } else { "inode" });
      works(&mut t);
      stay_in_the_share(Path::new(dir));
      names_in_any_spelling(Path::new(dir));
    }
  }
}
