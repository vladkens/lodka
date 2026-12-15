Done: 2026-12-15

# Files the guest writes in the Mac's folders

`npm ci` in a Mac folder took 1.44 s on lodka against 1.23 on OrbStack, 2.46 on Colima, 2.92 on Docker Desktop and 1.00 on the Mac itself (docs/benchmarks.md, M2, 4 CPUs), while reads are far ahead (`git status` 47 ms against 241). Find where the time of the writes goes, by FUSE request and by the Mac's calls under each, and take out what is lodka's own. Done when, on the test Mac, `npm ci` in a Mac folder takes at most OrbStack's 1.23 s and nothing else in docs/benchmarks.md is slower, or, where that can't be, the numbers show where the rest of the time goes and why it stays.

## Tasks

- [x] 1. Profile `npm ci` on a share: requests, counts, time in the server and in the Mac's calls under each; `npm ci` in a container, for what isn't the share's.
- [x] 2. The Mac's calls alone, in C, for what the profile shows costs most.
- [x] 3. Close a file the guest wrote off the vCPU, one only read in place, one on a network volume in place.
- [x] 4. A file the guest made answers Linux's capability check at its first write with no Mac call; made with `O_EXCL`, to be known as made.
- [x] 5. Fewer Mac calls at a create (one fstat, a chmod only where the mode differs), a folder's class found again only after a move on the Mac, the directories in use kept open: no saving measured for any alone, left out.
- [x] 6. What in a container is slower than on OrbStack: page size, huge pages, free page reporting, idle vCPUs, the vCPUs' QoS.
- [x] 7. On the test Mac, main against the branch in turn on big work in a Mac folder: `git clone` and `git status` of a large repo, a large tarball unpacked, `npm ci` of a large project; each tree checked from the Mac.
- [x] 8. Unit tests, `make check`, `make test`, reviews, PR.

## Result

On M2 (MacBook Pro 13" M2, 24 GiB, macOS 27.2.1), the VM with 4 CPUs and 8 GiB; main e9f23b4 and the branch in turn, 4 rounds through heavy-run, main first in the odd ones; the work in a Mac folder under /private/tmp, in a node 24 container (npm 11.21, git 2.39) with umask 022. Medians [range], main → branch:

- `git clone` of llvm-project (194,876 files, from a shallow copy on the VM's disk): 37.9 s [37.5–38.0] → 35.2 [35.1–35.3]; 17.1 on the container's own disk.
- `git status` just after: 1.54 s [1.14–1.64] → 1.25 [1.14–1.44], within the spread; the next one 0.31 → 0.32 s; 0.48 on the container's own disk.
- boost 1.87's tarball unpacked (79,424 files): 13.3 s [13.2–13.4] → 11.7 [11.5–11.8]; 1.7 on the container's own disk.
- `npm ci` of gutenberg offline (90,498 files, 7,857 links, some 19,000 folders): 19.6 s [19.5–19.9] → 19.2 [19.1–19.4]; 18.1 on the container's own disk.

Each tree read from the Mac after each run had the files, links, executable bits and contents of the same work at the same path on the container's own disk: 24 of 24. The short check on the branch: `docker run`, `lodka ssh`, 200 files written in a container read back on the Mac at once, modes as the guest asks with umask 022, 0 and 077, the same on the Mac; a capability set by `setcap` reads back and a write drops it, as on Linux; a Mac edit reaches the guest's cache; 600 folders read back; `lodka stop` in 1.4 s with no VM left. Not tried: a share on an SMB or NFS volume, where a written file closes in place.

Per `npm ci` of a small project (10,448 files) the server's time on the vCPUs, main → branch: RELEASE 137 → 11 ms, GETXATTR 99 → 2.5 ms. What is left is the Mac's own calls: 35 µs to make a file, 17 µs a write. `npm ci` of that project on a share less in a container is about 250 ms on main and on OrbStack: what keeps lodka above OrbStack's 1.23 s there is `npm ci` in the container itself, 1.10 s against 0.98, and none of transparent huge pages, 64 KiB mTHP, free page reporting, idle=poll, a halt poll, a WFI spin or the vCPUs' QoS moved it past the spread.

Left out, with no saving measured alone: one fstat and a chmod only where the mode differs at a create (`npm ci` with no chmod at all 1,330 ms against 1,335); a folder's class found again only after a Mac move; the directories in use kept open (the first `git status` 380 → 400 ms). Tried and dropped: a written file held open 50 ms before its close, 1,331 against 1,335 ms.
