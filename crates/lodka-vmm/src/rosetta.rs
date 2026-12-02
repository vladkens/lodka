// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! Rosetta for Linux in the guest: Apple's translator of x86-64 Linux programs, its folder shared
//! from the Mac read-only. Before it runs anything, Rosetta asks the file system it was loaded
//! from four ioctls on its own binary, and runs only if two of them return a 69-byte constant of
//! Apple's: the share's server answers them, for that file alone. The constant isn't in lodka: it
//! is found in the Mac's own copy of Rosetta by its SHA-256.
//!
//! The ioctls and the constant's hash are lighter's findings (Apache-2.0,
//! https://github.com/fieldwork-ai/lighter/blob/main/crates/lighter-vmm/src/rosetta.rs).

use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::{fs, io};

use crate::fs::{Fs, Ioctls, Rules};

/// Where macOS keeps Rosetta for Linux: installed with Rosetta on macOS 26
/// (`softwareupdate --install-rosetta`), part of the system from 27.
pub const DIR: &str = "/Library/Apple/usr/libexec/oah/RosettaLinux";

const KEY_LEN: usize = 69;
const KEY_SHA256: [u8; 32] = [
  0x20, 0x39, 0x80, 0xd5, 0x04, 0x72, 0x29, 0x67, 0xf0, 0xf9, 0xee, 0x2f, 0xc7, 0xa9, 0x76, 0x68,
  0x9d, 0xa9, 0x1d, 0x71, 0x5d, 0x30, 0x2f, 0x80, 0xbf, 0xbd, 0xfb, 0xfa, 0x1a, 0xd4, 0xff, 0x83,
];

/// Whether the Mac has Rosetta for Linux.
pub fn installed() -> bool {
  Path::new(DIR).join("rosetta").is_file()
}

/// Rosetta's folder as a virtio-fs device: read-only, with its binary's ioctls answered. Fails
/// when Rosetta isn't installed, or its check isn't the one lodka knows (a newer Rosetta).
pub fn share(tag: &str, queues: usize) -> io::Result<Fs> {
  let bin = Path::new(DIR).join("rosetta");
  let data = fs::read(&bin)?;
  let Some(key) = find(&data, &KEY_SHA256) else {
    return Err(io::Error::other("this Rosetta checks its host in a way lodka doesn't know"));
  };

  let meta = fs::metadata(&bin)?;
  let answers = vec![
    // _IOR('a', 0x25, char[69]), and 0x22 as Rosetta asked in 2022: the check.
    (0x8045_6125, key.to_vec()),
    (0x8045_6122, key.to_vec()),
    // _IOR('a', 0x23, char[128]): zeros, which leave Rosetta's AOT cache (rosettad) off.
    (0x8080_6123, vec![0; 128]),
    // _IO('a', 0x24)
    (0x0000_6124, Vec::new()),
  ];
  let ioctls = Ioctls { file: (meta.dev() as i32, meta.ino()), answers };
  Fs::answering(tag, Path::new(DIR), Rules::new(true), queues, ioctls)
}

/// The 69 bytes hashing to `want`, a NUL-terminated string in the binary's data: only the windows
/// that end at a NUL with no other NUL in them are hashed, a few hundred.
fn find<'a>(data: &'a [u8], want: &[u8; 32]) -> Option<&'a [u8]> {
  let mut start = 0;
  for (i, &b) in data.iter().enumerate() {
    if b != 0 {
      continue;
    }

    if i - start >= KEY_LEN - 1 {
      let window = &data[i + 1 - KEY_LEN..=i];
      if sha256(window) == *want {
        return Some(window);
      }
    }

    start = i + 1;
  }

  None
}

fn sha256(data: &[u8]) -> [u8; 32] {
  let mut md = [0u8; 32];
  // SAFETY: CC_SHA256 reads `len` bytes of `data` and writes 32 bytes into `md`.
  unsafe { CC_SHA256(data.as_ptr(), data.len() as u32, md.as_mut_ptr()) };
  md
}

// libSystem's CommonCrypto.
unsafe extern "C" {
  fn CC_SHA256(data: *const u8, len: u32, md: *mut u8) -> *mut u8;
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn sha256_of_abc() {
    let want = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    let got: String = sha256(b"abc").iter().map(|x| format!("{x:02x}")).collect();
    assert_eq!(got, want);
  }

  #[test]
  fn finds_the_string_by_its_hash() {
    let key = [[b'k'; KEY_LEN - 1].as_slice(), &[0]].concat();
    let want = sha256(&key);
    let near = [[b'k'; KEY_LEN - 2].as_slice(), &[0]].concat();
    let longer = [b"xx".as_slice(), &key].concat();
    for (data, found) in [
      ([b"\0abc\0".as_slice(), &key, b"tail"].concat(), true),
      (key.clone(), true),
      (longer, true),
      ([near.as_slice(), &near].concat(), false),
      (key[..KEY_LEN - 1].to_vec(), false),
      (vec![b'x'; 4096], false),
    ] {
      assert_eq!(find(&data, &want), found.then_some(key.as_slice()));
    }
  }

  /// Apple's Rosetta still checks with the constant lodka knows: on a Mac that has it.
  #[test]
  fn the_macs_rosetta_has_the_key() {
    if !installed() {
      return;
    }

    let data = fs::read(Path::new(DIR).join("rosetta")).unwrap();
    let key = find(&data, &KEY_SHA256).expect("this Rosetta has no constant lodka knows");
    assert_eq!((key.len(), key[KEY_LEN - 1]), (KEY_LEN, 0));
  }
}
