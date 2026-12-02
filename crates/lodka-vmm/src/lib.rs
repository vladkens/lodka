// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! lodka's VMM on Hypervisor.framework: a machine with its devices that boots an arm64 Linux
//! kernel. It knows nothing of lodka's commands, files or settings; the `lodka` binary builds
//! the VM from them.

pub mod balloon;
pub mod blk;
pub mod console;
mod fdt;
pub mod fs;
mod hv;
pub mod machine;
mod mem;
pub mod net;
pub mod rosetta;
mod virtio;
pub mod vsock;

/// Lets the process open as many files as macOS allows one, not the shell's 256: a VM holds one
/// for each file the guest has open in a shared folder and for each vsock connection. Its
/// embedder calls this as it starts, for the files of its own besides.
pub fn raise_nofile() {
  let mut max: libc::c_int = 0;
  let mut len = size_of::<libc::c_int>();
  // SAFETY: sysctlbyname reads one int into `max`; getrlimit and setrlimit take a local rlimit.
  unsafe {
    if libc::sysctlbyname(
      c"kern.maxfilesperproc".as_ptr(),
      (&mut max as *mut libc::c_int).cast(),
      &mut len,
      std::ptr::null_mut(),
      0,
    ) != 0
    {
      return;
    }

    let mut rl: libc::rlimit = std::mem::zeroed();
    if libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) != 0 {
      return;
    }

    let want = (max as libc::rlim_t).min(rl.rlim_max);
    if rl.rlim_cur < want {
      rl.rlim_cur = want;
      libc::setrlimit(libc::RLIMIT_NOFILE, &rl);
    }
  }
}
