// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! What the unit tests share.

use std::sync::{PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

/// macOS marks a new socket close-on-exec only after it makes it, so a process one test spawns
/// meanwhile keeps another test's socket, and its port, as long as it runs: tests that spawn
/// hold this to write, tests that bind ports to read.
static LOCK: RwLock<()> = RwLock::new(());

pub fn spawning() -> RwLockWriteGuard<'static, ()> {
  LOCK.write().unwrap_or_else(PoisonError::into_inner)
}

pub fn binding() -> RwLockReadGuard<'static, ()> {
  LOCK.read().unwrap_or_else(PoisonError::into_inner)
}
