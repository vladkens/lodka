// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! lodka's binary as the VM's process runs it: by the path it was run by, so that after
//! `brew upgrade` Homebrew's link leads to the new version, and signed ad hoc with the
//! entitlements the VM needs.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::{env, fs, io, path};

use crate::{bad, dirs};

const ENTITLEMENTS: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>com.apple.security.hypervisor</key><true/>
<key>com.apple.security.virtualization</key><true/>
</dict></plist>
"#;

/// The path this process was run by, whole but with its links kept: Homebrew's
/// `/opt/homebrew/bin/lodka`, not the version's own binary in the Cellar, which `brew upgrade`
/// removes.
pub fn path() -> io::Result<PathBuf> {
  path::absolute(env::current_exe()?)
}

/// What the binary at `path` is now: its file and when it was last written. Another one there,
/// after an upgrade or a copy over it, isn't signed yet.
#[derive(Debug, PartialEq)]
pub struct Id(u64, u64, i64, i64);

pub fn id(path: &Path) -> Option<Id> {
  let m = fs::metadata(path).ok()?;
  Some(Id(m.dev(), m.ino(), m.mtime(), m.mtime_nsec()))
}

/// Signs the binary at `path` ad hoc with the hypervisor entitlement (Hypervisor.framework) and
/// the virtualization one (a vmnet network without root), unless it has them: a copy signed,
/// then renamed over the binary. Whether it signed it now.
pub fn sign(path: &Path) -> io::Result<bool> {
  let exe = path.canonicalize()?;
  let out =
    Command::new("codesign").args(["-d", "--entitlements", "-", "--xml"]).arg(&exe).output()?;
  let have = String::from_utf8_lossy(&out.stdout);
  if have.contains("com.apple.security.hypervisor")
    && have.contains("com.apple.security.virtualization")
  {
    return Ok(false);
  }

  let plist = dirs::state_dir().join(format!("entitlements{}.plist", std::process::id()));
  fs::write(&plist, ENTITLEMENTS)?;
  let copy = exe.with_extension(format!("signing{}", std::process::id()));
  fs::copy(&exe, &copy)?;
  // Its "replacing existing signature" line only when it fails.
  let out = Command::new("codesign")
    .args(["--force", "--sign", "-", "--entitlements"])
    .arg(&plist)
    .arg(&copy)
    .output()?;
  let _ = fs::remove_file(&plist);
  if !out.status.success() {
    let _ = fs::remove_file(&copy);
    let err = String::from_utf8_lossy(&out.stderr);
    return Err(bad(format!("codesign {}: {}", exe.display(), err.trim())));
  }

  fs::rename(&copy, &exe)?;
  Ok(true)
}
