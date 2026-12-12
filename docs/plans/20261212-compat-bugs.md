# Bugs reported against other Docker VMs, round two

Bugs from the compatibility run (`scripts/compat.py`) and ones found on the way, fixed in one PR
as #46 was: each is a thing that worked on Docker Desktop and broke on lodka.

- [x] `lodka status | head -1` panics with "failed printing to stdout: Broken pipe": all that
  lodka prints goes through `ui::out`, which ends lodka quietly when the reader has gone.
- [x] The flaky test `files_open_by_path_found_nowhere_are_read_only` (about 2 runs in 10):
  `F_GETPATH` on a hard-linked file gives any of its names, and under load one it no longer has.
  The class is the strictest of the name it gives, if still this file's, and the guest's own
  name's; with the guest's name no longer this file's, read-only.
- [x] K2: the data disk is backed up by Time Machine, all of it at each change. Exclude it with
  the sticky xattr, as Docker Desktop does and OrbStack does for new installs (orbstack#29):
  set once per disk, new or old, so `tmutil removeexclusion` keeps it in backups for good.
- [x] S3: the VM's socket mounted in a container answers root only; `-u 1000` gets "permission
  denied". Docker Desktop lets any user since 4.21.1; OrbStack doesn't (orbstack#1673). The
  guest makes dockerd's socket 0666 as soon as dockerd made it 0660, before the containers it
  restarts start. Safe enough: the VM has one user, the Mac's, whose Docker it is, and `lodka
  ssh` is root; only containers it is mounted into reach the socket, and mounting it gives the
  container Docker, so its user inside guards nothing the Mac's user meant to keep.
- [x] P9: `-p <the Mac's own address>:8083:80` fails "cannot assign requested address": the
  guest has no such address. Docker Desktop binds it on the Mac; Colima added the Mac's
  addresses to the VM in 2024 (colima#492) and loses the ports when Docker starts first. The
  guest lets dockerd bind any address (`ip_nonlocal_bind`, set before dockerd starts); the
  proxy asks lodka for the port on that address, with its container; lodka listens there alone
  and the guest joins each connection or datagram to the container. The guest's own addresses
  stay as they were; one the Mac hasn't fails `docker run`, and so does a port below 1024
  there, which macOS gives on one address to root alone (Docker Desktop has a root helper for
  it). The address stays the Mac's for containers: only lodka's connections go to the
  published one.
- [ ] Unit tests, `make check`, `make test`.
- [ ] M2: each bug by its case, after `lodka stop`/`start` and a sleep where it matters.
- [ ] Fable's review of the branch, fixes, PR.
