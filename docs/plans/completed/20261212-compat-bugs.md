Done: 2026-12-13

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
- [x] Unit tests, `make check`, `make test`.
- [x] M2: each bug by its case, after `lodka stop`/`start` and a sleep where it matters.
- [x] Fable's review of the branch, fixes, PR.

## Result

On M2 (macOS 27.2.1), v0.4.0 then the branch with v0.4.0's kernel, 2 CPUs and 4 GiB, folders under `/private/tmp`; compat.py's steps for P9, S3 and K2 ran by hand. With v0.4.0, `-p 192.168.8.237:18087:80` failed with "cannot assign requested address", the socket answered `-u 1000` with "permission denied", data.img had no exclusion, and `lodka status | head -1` panicked with exit 101. With the branch: `-u 1000` and root both list containers, the socket is 666; data.img carries the same bytes `tmutil addexclusion` writes, on a disk v0.4.0 made and on a new one; `lodka status | head -1` exits 0 with nothing on stderr; `docker run`, `lodka ssh` and `lodka stop` work; the guest's unit tests pass in the VM. An address the Mac hasn't fails `docker run` with "the Mac's 192.168.8.99:18088: the Mac has no such address" (UDP too), port 880 with "below 1024 only root may listen on one address"; the guest's own address still answers. On M2 the Mac listens on 192.168.8.237:18087, but M2's firewall holds every connection to it for an answer on its screen, as for any new unsigned program: its traffic wasn't checked there.

So the traffic was checked on this Mac (M5, firewall off), the user's VMs alongside: TCP and UDP on 192.168.8.165 answer from the Mac and from M2 over the network, not on localhost; a container reaches a server on the Mac's address that isn't published, and the published port too. With `--restart always`, both answer within 2 s of `lodka start` after a stop; after a sleep, `docker run -p` on the address woke the VM and answered.

The flaky test failed 4 times in 200 runs with 8 at once, from `F_GETPATH`; 0 in 320 after. Fable found that a port below 1024 on the Mac's address failed with "Permission denied", that a failed socket scan forgot every container for good, and that the first hard link fix made a file read-only once `F_GETPATH` gave another writable name: the scan's failure now keeps them, the hard link takes the guest's own name's class (a test covers it), and the low port says why; it stays refused, as only root may take it on one address. Not checked: OrbStack, Colima and Docker Desktop on these cases, a Mac sleep.
