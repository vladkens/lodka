## v0.2.0 – 2026-12-03

### Features

- Added amd64 images through the Mac's Rosetta: `docker run --platform linux/amd64` and multi-platform builds work, and `rosetta = false` in `lodka.conf` turns it off (#26)

### Improvements

- A new VM gets 2 CPUs and 4 GiB by default instead of all the Mac's CPUs and half its memory; a VM made before keeps its sizes (#20)
- `lodka help` is shorter: the commands a line each and the readme's link (#21)

### Fixes

- Fixed ports below 1024, such as `-p 80:80`, not reaching the Mac's localhost; they stay closed to the network (#25)
- Fixed forwarded ports dropping connections under load, such as 200 at once, and with `share = none` (#28, #30)
- Fixed shared folders on exFAT and FAT32 volumes, such as USB sticks, failing with "Not supported", and names with accents (`é`) made in a container on HFS+ (#29)
- Fixed a container running the VM out of memory or processes killing dockerd, and the other containers with it (#31)
- Fixed `lodka stop && lodka start` failing now and then with "another VM uses it", and the disk's journal replayed at each start (#24)
- Fixed `lodka start` failing after 64 starts within an hour (#32)
- Fixed amd64 emulators registered by `tonistiigi/binfmt` going away as soon as its container exits (#26)

**Full Changelog**: https://github.com/vladkens/lodka/compare/v0.1.1...v0.2.0

---

## v0.1.1 – 2026-11-30

### Improvements

- `lodka start` makes `lodka` Docker's current context, so `docker` talks to the VM right after the start in every shell, and warns when `DOCKER_HOST` or `DOCKER_CONTEXT` in the shell points elsewhere (#17)
- Colored output in a terminal (plain in a pipe or with `NO_COLOR`), `lodka status` as aligned fields with the uptime and the Docker context, and the help grouped by topic (#17)
- Docker's commands tried as lodka's, such as `lodka ps`, say to run them with `docker` (#17)

### Fixes

- Fixed ports published on 127.0.0.1 or ::1, such as `-p 127.0.0.1:5432:5432`, not reaching the Mac's localhost (#18)
- Fixed `lodka delete` saying the VM was deleted when there was none (#17)

**Full Changelog**: https://github.com/vladkens/lodka/compare/v0.1.0...v0.1.1

---

## v0.1.0 – 2026-11-30

### Features

- Added a Docker VM for Apple silicon Macs on its own VMM over Hypervisor.framework, with a small Linux guest: Docker answers within 1.5 s of `lodka start` (#2, #3)
- Added Docker's socket on the Mac and containers' ports on `localhost`, IPv4 and IPv6 (#4)
- Added the VM's network through macOS's shared network, with the MTU of the Mac's route, so pulls work behind a VPN too (#4, #15)
- Added `lodka start`, `stop`, `status`, `ssh` and `delete`, with the VM's CPUs, memory and disk size kept between starts (#5)
- Added your home in the VM at the same path, so `docker run -v "$PWD:/app"` works from any folder, with `~/Library` and the dot names in `~` hidden (#6, #11)
- Added `share` lines in `~/.config/lodka/lodka.conf` to share other folders, read-only ones (`:ro`) or nothing (`share = none`) (#11)
- Added fast Mac folders: edits on the Mac reach containers' inotify, and `git status` in a large repository is 5× faster than in OrbStack (#6, #13)
- Added Docker's data on a sparse disk that gives freed space back to the Mac (#3, #12)
- Added memory returning to the Mac: what the VM frees goes back at once, and its file cache once it is idle (#7)
- Added a `lodka` Docker context, so `docker context use lodka` works without `DOCKER_HOST` (#8)
- Added installation with Homebrew: `brew install vladkens/tap/lodka` (#9)

### Docs

- Added benchmarks against OrbStack, Colima and Docker Desktop: speed in the Mac's folders, builds, starts and idle memory (#14)

**Full Changelog**: https://github.com/vladkens/lodka/commits/v0.1.0
