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
