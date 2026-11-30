Done: 2026-11-30

# Ports published on 127.0.0.1

A port published as `-p 127.0.0.1:5432:5432` never reaches the Mac: docker-proxy in the guest listens on 127.0.0.1 only, and the guest reports only ports listened on for every address, so lodka opens nothing on the Mac and the app there gets "connection refused". Docker Desktop, OrbStack and Colima have such a port on the Mac's localhost. Done when a port published on the guest's 127.0.0.1 or ::1 answers on the Mac's localhost, as one published on every address does.

## Decisions

- The guest reports a port listened on for every address or on the loopback, 127.0.0.1 or ::1: those its forwarding dials. A port on another address of the guest (its eth0's, 127.0.0.2) stays unreported: the forwarding couldn't reach it.
- On the Mac such a port gets the same listeners as any other, on 127.0.0.1 and ::1: the Mac's localhost only either way.
- With no containers the guest listens on nothing else on its loopback, only sshd's 22, so no service of the guest itself comes out.

## Tasks

- [x] 1. The guest's port scan: the loopback too; unit tests.
- [x] 2. On a Mac: the bug with v0.1.0's guest, then the fix.

## Checks

- `make check`, `make test`; the guest's unit tests run in a container in the VM (they need Linux).
- In a VM: containers published on every address, on 127.0.0.1 and on ::1, and Postgres on 127.0.0.1; HTTP and Postgres from the Mac; the Mac's listeners; their closing once the containers stop.

## Result

On M5 with temporary XDG folders, v0.1.0's kernel, v0.1.0's rootfs and then the branch's, on one data disk. With v0.1.0's guest: nginx on `-p 18080:80` answers on 127.0.0.1 and ::1; on `-p 127.0.0.1:18081:80` and `-p [::1]:18083:80` and Postgres on `-p 127.0.0.1:18082:5432` the Mac has no listener, connection refused. With the branch's guest: all four answer on the Mac's 127.0.0.1 and ::1 (HTTP 200, Postgres answers its SSL request), lodka listens on them only on 127.0.0.1 and ::1, and closes them once the containers stop. With no containers the guest listens only on sshd's 22, which isn't forwarded. The guest's 7 unit tests pass in a container.
