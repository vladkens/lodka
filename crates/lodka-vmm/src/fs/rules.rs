// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! What the guest may see and change in a shared folder: a class for each file, from the names on
//! its path. In the Mac user's home, Library and the dot names are hidden; a rule makes a path
//! under the folder visible, read-only or read-write, and the folders on the way to it can be
//! walked through but not changed. A node gets its class from its parent's and its name, so no
//! request has to find a file's path again; a directory's comes from its path once more as it is
//! opened, as the Mac may have moved it.

use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path};

use super::mac;

/// What the guest may do with a file, from the least strict to the most.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Class {
  /// Read and change it.
  Rw,
  /// Read it, never change it: EROFS.
  Ro,
  /// A folder on the way to a rule's path: it lists only the names that lead to rules, and
  /// nothing in it changes but in those.
  Traverse,
  /// Not there for the guest.
  Hidden,
}

/// A file's class, and its rules when rules name what is in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Place {
  pub class: Class,
  pub rule: Option<u32>,
}

impl Place {
  /// A rule names this file or one under it: the guest may neither move nor remove it, as with a
  /// mount point.
  pub fn fixed(&self) -> bool {
    self.rule.is_some()
  }
}

/// A shared folder's rules: a tree of the names on the rules' paths.
pub struct Rules {
  dirs: Vec<Dir>,
}

#[derive(Default)]
struct Dir {
  /// The class a rule gives the path; None on the way to one, which keeps the class it has.
  class: Option<Class>,
  /// The Mac user's home: its Library and dot names are hidden.
  home: bool,
  /// The names under it, composed (`mac::composed`) and folded (`mac::fold`).
  names: Vec<(Vec<u8>, Vec<u8>, u32)>,
  /// A name of them has more than ASCII, so another case of it isn't ASCII's.
  wide: bool,
}

impl Rules {
  /// The whole folder, read-only or read-write, with nothing hidden.
  pub fn new(ro: bool) -> Rules {
    Rules { dirs: vec![Dir { class: Some(mode(ro)), ..Default::default() }] }
  }

  /// The Mac user's home is `rel` under the folder (empty: the folder itself).
  pub fn home(&mut self, rel: &Path) {
    let i = self.dir(rel);
    self.dirs[i].home = true;
  }

  /// A rule: `rel` under the folder and what is under it, read-only or read-write, visible even
  /// where it would be hidden.
  pub fn add(&mut self, rel: &Path, ro: bool) {
    let i = self.dir(rel);
    self.dirs[i].class = Some(mode(ro));
  }

  /// A folder walked through, as one on the way to a rule: a lookup in it finds it, and it
  /// shows nothing more than it would.
  pub fn way(&mut self, rel: &Path) {
    self.dir(rel);
  }

  fn dir(&mut self, rel: &Path) -> usize {
    let mut at = 0;
    for c in rel.components() {
      let Component::Normal(name) = c else { continue };
      let (name, folded) = (mac::composed(name.as_bytes()), mac::fold(name.as_bytes()));
      at = match self.dirs[at].names.iter().find(|x| x.0.eq_ignore_ascii_case(&name)) {
        Some(x) => x.2 as usize,
        None => {
          self.dirs.push(Dir::default());
          let i = self.dirs.len() - 1;
          self.dirs[at].wide |= !name.is_ascii();
          self.dirs[at].names.push((name, folded, i as u32));
          i
        }
      };
    }

    at
  }

  /// The shared folder's own place.
  pub fn root(&self) -> Place {
    Place { class: self.dirs[0].class.unwrap_or(Class::Rw), rule: Some(0) }
  }

  /// The place of `name` in the folder at `parent`. Names match their rules in ASCII case and
  /// either normalization, as the Mac's volumes find them; in another case only for the stricter,
  /// as FAT keeps Ж and ж apart, and never ß as ss.
  pub fn child(&self, parent: Place, name: &[u8]) -> Place {
    let hidden = Place { class: Class::Hidden, rule: None };
    let Some(r) = parent.rule else {
      return match parent.class {
        Class::Rw | Class::Ro => Place { class: parent.class, rule: None },
        _ => hidden,
      };
    };

    if parent.class == Class::Hidden {
      return hidden;
    }

    let dir = &self.dirs[r as usize];
    let unseen = parent.class == Class::Traverse || dir.home && secret(name);
    let find = |x: &[u8]| dir.names.iter().find(|n| n.0.eq_ignore_ascii_case(x)).map(|n| n.2);
    // Composed where it has more than ASCII, even for ASCII rule names: the Kelvin sign is K.
    let composed = !name.is_ascii() && !dir.names.is_empty();
    match find(name).or_else(|| composed.then(|| find(&mac::composed(name))).flatten()) {
      Some(i) => {
        let inherited = if unseen { Class::Traverse } else { parent.class };
        Place { class: self.dirs[i as usize].class.unwrap_or(inherited), rule: Some(i) }
      }
      None if unseen => hidden,
      None => Place { class: self.folded(dir, name).max(parent.class), rule: None },
    }
  }

  /// The strictest of the rules in `dir` that `name` is in another case of, Rw where none: exFAT
  /// and FAT give a name, to `F_GETPATH` and `getattrlist` too, as its first lookup spelled it,
  /// and the guest's may be `ж` for a rule's `Ж` (M2).
  fn folded(&self, dir: &Dir, name: &[u8]) -> Class {
    if !dir.wide || name.is_ascii() {
      return Class::Rw;
    }

    let name = mac::fold(name);
    let rules = dir.names.iter().filter(|x| x.1 == name);
    rules.map(|x| self.strictest(x.2 as usize)).max().unwrap_or(Class::Rw)
  }

  /// The strictest class of the rule `i` and those under it; a home's, which hides names, hidden.
  fn strictest(&self, i: usize) -> Class {
    let dir = &self.dirs[i];
    let own = if dir.home { Class::Hidden } else { dir.class.unwrap_or(Class::Rw) };
    dir.names.iter().fold(own, |x, n| x.max(self.strictest(n.2 as usize)))
  }

  /// The place of a path under the folder, `a/b/c`: hidden once a name on the way is.
  pub fn path(&self, rel: &[u8]) -> Place {
    let mut p = self.root();
    for name in rel.split(|&x| x == b'/').filter(|x| !x.is_empty()) {
      p = self.child(p, name);
      // No rules below: all of it is as this.
      if p.class == Class::Hidden || p.rule.is_none() {
        return p;
      }
    }

    p
  }
}

fn mode(ro: bool) -> Class {
  if ro { Class::Ro } else { Class::Rw }
}

/// Hidden in the home: Library, with the keychains, mail, cookies and apps' data, and the dot
/// names, with keys, tokens and the shell's startup files.
fn secret(name: &[u8]) -> bool {
  name.starts_with(b".") || name.eq_ignore_ascii_case(b"Library")
}

#[cfg(test)]
mod tests {
  use super::*;

  fn class(r: &Rules, path: &str) -> Class {
    r.path(path.as_bytes()).class
  }

  #[test]
  fn home_hides_library_and_dot_names() {
    let mut r = Rules::new(false);
    r.home(Path::new(""));
    for x in [".ssh", ".zshrc", ".ssh/id_ed25519", "Library", "library/Keychains", "LIBRARY"] {
      assert_eq!(class(&r, x), Class::Hidden, "{x}");
    }

    for x in ["Code", "Code/.git", "Code/Library", "Documents/a.txt", "Library2", "x.y"] {
      assert_eq!(class(&r, x), Class::Rw, "{x}");
    }

    // Only the home's own names: elsewhere nothing is hidden.
    let mut r = Rules::new(true);
    r.home(Path::new("Users/me"));
    assert_eq!(class(&r, ".x"), Class::Ro);
    assert_eq!(class(&r, "Users/me/.x"), Class::Hidden);
    assert_eq!(class(&r, "Users/me/Code"), Class::Ro);
    assert!(r.path(b"Users/me").fixed());
  }

  /// In either normalization and ASCII case, as the Mac's volumes find names; never another
  /// name a volume keeps apart.
  #[test]
  fn rules_match_names_in_any_spelling() {
    let mut r = Rules::new(true);
    r.add(Path::new("\u{e9}"), false);
    r.add(Path::new("Stra\u{df}e"), false);
    r.add(Path::new("\u{416}"), false);
    for x in ["\u{e9}", "e\u{301}/x", "stra\u{df}e", "STRA\u{df}E/x", "\u{416}"] {
      assert_eq!(class(&r, x), Class::Rw, "{x}");
    }

    // ß is not ss, nor É é (FAT tells Ж from ж).
    for x in ["strasse", "Strasse/x", "\u{c9}", "\u{436}", "e"] {
      assert_eq!(class(&r, x), Class::Ro, "{x}");
    }

    // Composed to ASCII, as APFS finds them: the Kelvin sign, the Greek question mark and varia.
    let mut r = Rules::new(false);
    r.add(Path::new("Keys"), true);
    r.add(Path::new("a;b"), true);
    r.add(Path::new("a`b"), true);
    for x in ["\u{212a}eys", "\u{212a}EYS/x", "a\u{37e}b", "a\u{1fef}b"] {
      assert_eq!(class(&r, x), Class::Ro, "{x}");
    }
  }

  /// exFAT and FAT give a name as its first lookup spelled it, `ж` for `Ж` (M2): a rule counts in
  /// another case too, at the strictest of it and those under it, and never for more.
  #[test]
  fn rules_in_another_case_count_for_the_stricter() {
    let mut r = Rules::new(false);
    r.add(Path::new("\u{416}"), true);
    r.add(Path::new("\u{c9}t\u{e9}/keys"), true);
    r.add(Path::new("\u{c9}t\u{e9}/open"), false);
    r.home(Path::new("\u{c5}sa"));
    for x in ["\u{436}", "\u{436}/x", "\u{e9}t\u{e9}", "\u{e9}T\u{c9}/open", "E\u{301}T\u{c9}/x"] {
      assert_eq!(class(&r, x), Class::Ro, "{x}");
    }

    assert_eq!(class(&r, "\u{e5}sa/x"), Class::Hidden);
    for x in ["\u{c9}t\u{e9}/open", "\u{c9}t\u{e9}/x", "\u{436}x", "\u{c5}sa/x"] {
      assert_eq!(class(&r, x), Class::Rw, "{x}");
    }

    let mut r = Rules::new(true);
    r.add(Path::new("\u{416}"), false);
    assert_eq!(class(&r, "\u{416}"), Class::Rw);
    assert_eq!(class(&r, "\u{436}"), Class::Ro);
  }

  #[test]
  fn rules_open_paths_through_hidden_folders() {
    let mut r = Rules::new(false);
    r.home(Path::new(""));
    r.add(Path::new(".config/gh"), true);
    r.add(Path::new(".aws"), false);
    r.add(Path::new("Code/secret"), true);

    // On the way: walked through, read-only, only the names that lead on.
    assert_eq!(class(&r, ".config"), Class::Traverse);
    assert_eq!(class(&r, ".config/gh"), Class::Ro);
    assert_eq!(class(&r, ".config/gh/hosts.yml"), Class::Ro);
    assert_eq!(class(&r, ".config/GH"), Class::Ro);
    assert_eq!(class(&r, ".config/git"), Class::Hidden);
    assert_eq!(class(&r, ".aws/credentials"), Class::Rw);
    assert_eq!(class(&r, ".ssh"), Class::Hidden);

    // In a visible folder the way keeps its class, and the rule's path is read-only.
    assert_eq!(class(&r, "Code"), Class::Rw);
    assert_eq!(class(&r, "Code/other"), Class::Rw);
    assert_eq!(class(&r, "Code/secret/x"), Class::Ro);
    assert!(r.path(b"Code").fixed() && r.path(b".config").fixed());
    assert!(!r.path(b"Code/other").fixed());
  }

  #[test]
  fn rules_inside_read_only_folders() {
    let mut r = Rules::new(true);
    r.add(Path::new("build"), false);
    assert_eq!(r.root().class, Class::Ro);
    assert_eq!(class(&r, "src/main.rs"), Class::Ro);
    assert_eq!(class(&r, "build/out"), Class::Rw);
    assert_eq!(class(&r, ".git"), Class::Ro, "not the home: nothing hidden");
  }
}
