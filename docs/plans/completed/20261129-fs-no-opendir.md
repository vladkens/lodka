Done: 2026-11-29

# Folders listed with no OPENDIR

The guest opens and closes no directory on the Mac: OPENDIR and RELEASEDIR were two round trips per directory, some 12 µs, about 75 of the 140 ms of a warm `git status` in kubernetes. The file server answers OPENDIR with ENOSYS once FSEvents tells the guest of changes, and the guest's kernel (FUSE_NO_OPENDIR_SUPPORT) then sends none, keeps each listing across opens (`FOPEN_KEEP_CACHE | FOPEN_CACHE_DIR`, its own default) and asks READDIR by the node alone. Done when, on the test Mac, a warm `git status` and `find` are faster than on main by about that much, nothing else is slower, and a name made or removed on the Mac is listed at once.

## Decisions

- READDIR lists by node, whatever the `fh`: a listing opened at offset 0, read on from where the last READDIR ended, at most LISTS of them, dropped at its end, at a FORGET or past the bound. Two readers of one directory each keep their own. An offset from no listing (a seek back, one dropped) is listed again from the start to it.
- ENOSYS only while FSEvents is watched: without it the guest keeps no listing across opens, and OPENDIR still checks the directory may be opened, as before.
- The guest's cached listing is dropped where an OPENDIR would have refused it: a known folder whose mode changes or that moves on the Mac (INVAL_INODE from offset 0), also to a hidden name. Its next listing asks the server, which gives EACCES or ESTALE.
- opendir(3) of a directory the user may not read succeeds; its first READDIR gives EACCES.
- A folder the Mac moves out of the share while a guest process is in it still lists the names the guest had, from its cache, as a folder held open did before; nothing in it is reached (ESTALE). FSEvents gives only its old path, which leads to no node.
- FSYNCDIR by the node's descriptor.

## Tasks

- [x] 1. The server: INIT, OPENDIR, READDIR and FSYNCDIR by node, listings by node, notifications for folders; tests.
- [x] 2. On the test Mac: main against the branch, the folders benchmark, and listings after the Mac makes and removes files.

## Checks

- `make check`, `make test`; unit tests for ENOSYS, READDIR with `fh` 0 by two readers, the bound, FSYNCDIR and the notifications.
- On the test Mac: the 2026-11-27 benchmark set, main and the branch in turn; `ls` of a folder after files are made and removed on the Mac, hidden names, read-only shares.

## Result

On the test Mac (M2, macOS 27.0.1), main (d338f34) and the branch built alike, main's guest, 8 vCPU, in turn. Warm `git status` in kubernetes 139.5–143.5 → 45.3–46.2 ms, warm `find -type f` 154.8–156.2 → 55.0–55.5 ms, `find -newer` 153.8–154.4 → 52.5–52.7 ms; the first after a start: `git status` 422–429 → 387–392 ms, `find` 312–315 → 278–280 ms. opendir and closedir 12.96–13.52 → 1.24–1.30 µs, a listing of 94 names 15.27–15.83 → 3.26–3.38 µs; `stat`, open and read, a missing name, reads and writes of 1 GiB and `npm ci` as before. A Mac edit reaches a `git status` loop in 71–137 ms, was 185–331. Listings follow the Mac's makes, renames and removes in 11–15 ms, as before, 25 of 25 as on the Mac; hidden names stay out, a folder moved to a hidden name or made unreadable lists nothing, 3000 names list whole for 8 readers at once, a read-only share lists, `lodka stop` clean.
