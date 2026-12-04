Done: 2026-12-04

# The Docker socket's folders before the share tops go read-only

#35 links Docker's socket at the Mac socket's path in the guest, making the folders on the way where no share has them; #36 made the tmpfs tops of the shares (/Users, /Volumes, /private) read-only once the shares are mounted, which the guest did before the link. With a share under /Users and not the home (`share = ~/Code`), the socket's folder in the home is on the /Users top, which was read-only by then: no link (`/Users/me is read-only` on the guest's console), and a container mounting the socket's path (Testcontainers' Ryuk, compat's S2) failed with EROFS. Same for a state folder under /private/tmp with only `$TMPDIR` shared. Found by an independent review of #34–#37 together before the release. Done when the link is made before the tops are sealed.

## Decisions

- `shares()` mounts and returns the tops; `seal()` makes them read-only after `docker_link()`. The link's folders on a top stay, read-only like the rest of it.
- The tmpfs `link_sock` puts over an empty read-only folder (the root's /Users with nothing shared there) is sealed with them: since #35 it stayed writable, so `docker run -v` under it made an empty folder instead of failing.
- Not in this change: with `XDG_STATE_HOME` under /tmp and the Mac's /tmp shared, the socket's tmpfs covers one of the guest's two paths to the state folder (/tmp is a bind of /private/tmp), so a container's `-v /tmp` shows lodka's state files there. Only a test setup puts the state there.

## Tasks

- [x] 1. Seal the tops after the socket's link, and the socket's own tmpfs.
- [ ] 2. On M2: the checks below, main's build and the branch's.

## Checks

- `make check`, `make test`.
- On M2 with `share = ~/lodka-sock-check.noindex/code` only and the state folder under `~/lodka-sock-check.noindex`: `docker run -v <socket>:/var/run/docker.sock docker:cli docker version`.

## Result
