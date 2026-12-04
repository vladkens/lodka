Done: 2026-12-04

# Before the release: the socket's folders, the guest's clock, P7

What the checks before the release found on main with #37: an independent review of #34–#37 together, and `scripts/compat.py run` on M2.

- The Docker socket's link. #35 links Docker's socket at the Mac socket's path in the guest, making the folders on the way where no share has them; #36 made the tmpfs tops of the shares (/Users, /Volumes, /private) read-only once the shares are mounted, which the guest did before the link. With a share under /Users and not the home (`share = ~/Code`), the socket's folder in the home is on the /Users top, read-only by then: no link (`/Users/me is read-only` on the guest's console), and a container mounting the socket's path (Testcontainers' Ryuk) failed with EROFS. Same for a state folder under /private/tmp with only `$TMPDIR` shared.
- T2 failed: the guest's clock 0.13 s behind the Mac's, so a file the Mac had just written was from the future in a container (make's "clock skew detected"); on 246112c it was 0.13 s ahead and passed. The guest's clock starts from the RTC's whole seconds, and the Mac's time only set it when 0.5 s off, so it stayed wherever within that each boot.
- P7 was an error: with #34, `docker run -p 5000:5000` fails while AirPlay Receiver holds the Mac's 5000, as on Linux and Docker Desktop, and the case only knew the old answer, the container on 127.0.0.1 beside it.

Done when the link is made before the tops are sealed, the guest's clock is the Mac's within milliseconds, and P7 takes the refusal.

## Decisions

- `shares()` mounts and returns the tops; `seal()` makes them read-only after `docker_link()`. The link's folders on a top stay, read-only like the rest of it.
- The tmpfs `link_sock` puts over an empty read-only folder (the root's /Users with nothing shared there), and the one over the socket's folder in a share, go read-only once the link is on them, or when making it failed: since #35 they stayed writable, so `docker run -v` there made an empty folder in the guest instead of failing.
- The Mac's first time after boot sets the guest's clock whatever the gap; later ones step it only past half a second (a Mac's sleep) and slew a smaller gap with `adjtime`, as the Mac's NTP makes them, so the clock never steps back a little.
- P7 passes when `docker run` is refused naming 5000 as in use (lsof shows the holder unless it is root's), or when localhost:5000 reaches the registry; another failure of `docker run` is an error, not a fail.
- Not in this change: with `XDG_STATE_HOME` under /tmp and the Mac's /tmp shared, the socket's tmpfs covers one of the guest's two paths to the state folder (/tmp is a bind of /private/tmp), so a container's `-v /tmp` shows lodka's state files there. Only a test setup puts the state there.

## Tasks

- [x] 1. Seal the tops after the socket's link, and the socket's own tmpfs.
- [x] 2. The guest's clock set exactly once, then slewed.
- [x] 3. compat's P7.
- [x] 4. On M2: the checks below.

## Checks

- `make check`, `make test`.
- On M2 with `share = ~/lodka-sock-check.noindex/code` only and the state folder under `~/lodka-sock-check.noindex`, main's build and the branch's: `docker run -v <socket>:/var/run/docker.sock docker:cli docker version`.
- On M2, the branch's build: `compat.py run --cases T2,P7,S2`, T2 over several starts.

## Result

On M2 (macOS 27.0.1), main's build with #37 failed the socket check: `error while creating mount source path '…/state/lodka/docker.sock': mkdir …/state: read-only file system`, exit 125. The branch's first commit passed it: `server 29.9.3`, the link in the guest.

The branch at 6dc02b4, its build from CI: the socket in a container works with the state folder in the home beside a share of `~/…/code` alone and with it in the shared /private/tmp (`server 29.9.3`, exit 0), and a new folder beside the socket is refused in both (`mkdir …/state/lodka/new: read-only file system`, exit 125). `compat.py run --cases T2,P7,S2`: all pass, P7 by the refusal while ControlCenter (AirPlay) holds 5000. T2 over four starts: the guest's clock +0.01 s each time, a fresh Mac file 0.03 s old in the container, where main's was −0.11 s.
