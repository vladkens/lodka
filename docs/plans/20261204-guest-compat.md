# The guest and the VM's life

`scripts/compat.py` still fails three cases on main 246112c (v0.2.0) on M2. L3: `lodka stop` gives containers 12 s whatever their `--stop-timeout`, so one with `--stop-timeout 30` and 20 s of cleanup is killed. F4: the guest has no `/etc/localtime` or `/etc/timezone`, so containers that mount them run in UTC, and one that mounts `/etc/timezone` doesn't start. S2: the socket the Docker context names, `~/.local/state/lodka/docker.sock`, can't be mounted into a container, which Testcontainers' Ryuk does. And two of `lodka ssh`'s: it opens in `/root` whatever the Mac's folder, and the guest's shell has no `ll`. Done when L3, F4 and S2 pass on M2, no case that passed on main fails, and `lodka ssh` opens in the Mac's shared folder with the usual aliases.

## Decisions

- L3: dockerd gets 90 s to stop the containers, systemd's default stop timeout, which Docker's own unit keeps, so a Linux host's shutdown honours a stop timeout up to it. dockerd stops all containers at once, each within its own stop timeout (10 s by default), and exits when they have, so a stop takes only what the slowest container needs. The processes left then get 5 s, and the killed 2 s. The power-off budget is one constant both sides use (`lodka_proto::POWEROFF_WAIT`, 100 s): the VM stops a guest that hasn't powered off in it, and `lodka stop` waits 10 s more.
- F4: the guest has the Mac's time zone, as Docker Desktop's VM has, set at boot, as Lima sets Colima's. lodka reads the zone's name from the Mac's `/etc/localtime` link and passes it on the kernel command line (`lodka.tz=`); before dockerd starts, the guest links `/etc/localtime` to `/usr/share/zoneinfo/<zone>` and writes `/etc/timezone`, as Alpine's `setup-timezone` and Debian do, so a container restarted at boot gets them too. Alpine's tzdata goes into the root: a container that mounts `/usr/share/zoneinfo` gets it, and `TZ=` works in `lodka ssh`. A zone the guest doesn't know, or none, is UTC. A zone changed on the Mac reaches the VM at its next start, as with Lima; on Linux too a running container keeps the file it mounted.
- S2: the Mac socket's path in the guest is a link to dockerd's socket, so a container that mounts it gets the VM's Docker, as with Colima and Docker Desktop. A link, not a bind mount: it outlives a restarted dockerd's new socket. lodka passes the path on the kernel command line (`lodka.sock=`, in hex, as the shares). In a shared folder, which hides lodka's dot folders, a rule makes only the socket's name visible and read-only and the folders on the way walkable, as a `share` inside the home does; the guest covers the socket's folder with a tmpfs, so no file of the Mac's is written and lodka's logs stay unseen. Outside the shares the guest makes the folders on its own file systems, with a tmpfs over an empty read-only one (`/private`, `/Users` with nothing shared). Rewriting the API's binds, as Docker Desktop does, would take parsing HTTP in a proxy that now only moves bytes.
- `lodka ssh` starts in the Mac's current folder when the VM has it at the same path, as `limactl shell` does: in a shared folder and not hidden there (not `~/Library`, a dot folder, or a folder only walked through to a rule), else in root's home as before. lodka decides from the shares on the Mac, because a path the guest has of its own (`/usr/bin`, `/`) isn't the Mac's. The folder goes single-quoted into `cd -- '…' 2>/dev/null`, so a folder gone since the VM started leaves the shell in its home.
- The shell is always a login shell, `exec "$SHELL" -l`, with `-c` for `lodka ssh -- command`, as `limactl shell` runs it: the profile, and its aliases, apply to a command too, which busybox ash otherwise reads only for an interactive login.
- The aliases are Ubuntu's `.bashrc`'s three, in `/etc/profile.d/aliases.sh`, which Alpine's `/etc/profile` reads: `ll` (`ls -alF`), `la` (`ls -A`), `l` (`ls -CF`); busybox's `ls` colours a terminal's listing already.

## Tasks

- [ ] 1. L3: the power-off budget in lodka-proto; dockerd's 90 s in the guest; the VM's and `lodka stop`'s waits from it; a unit test.
- [ ] 2. F4: tzdata in the root; the Mac's zone on the command line; the guest's `/etc/localtime` and `/etc/timezone`; unit tests.
- [ ] 3. S2: the socket's path on the command line and its rule in a share; the guest's link; unit tests.
- [ ] 4. `lodka ssh`: the Mac's folder, a login shell; unit tests.
- [ ] 5. The aliases.
- [ ] 6. On M2: main and the branch, the checks below.

## Checks

- `make check`, `make test`; the guest's unit tests in the VM (they need Linux).
- On M2 with folders under `/private/tmp`, main's build and then the branch's: `compat.py run --cases L3,F4,S2,L2,K4`; `docker run`, `lodka ssh`; `lodka stop` of an empty VM and of one with six containers with the default stop timeout, three times; `lodka ssh` in a shared folder with a quote, a space and Cyrillic in its name, in `~/Library`, in `/private/tmp` and in `/usr/bin`; `ll`, `la`, `l` in a login and in `lodka ssh -- …`; the guest's zone and a container's; the socket's path mounted into a container.
- A whole `compat.py run` on the branch: no case that passed on main fails.
