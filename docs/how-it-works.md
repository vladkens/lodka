# How lodka works

Written for main at `e9f23b4` (2026-12-15), after v0.4.0. Updated once per release, in the release commit.

lodka is one process on the Mac for each VM, and one small Linux inside it. No firmware, no helper daemons, no root.

## The VM

lodka's own VMM runs on Hypervisor.framework: a thread for each vCPU, and the Linux kernel booted directly, with no firmware. The guest sees virtio devices: a console, a read-only root disk, the data disk, the network, vsock, the Mac's folders and a memory balloon.

In the guest, `lodka-guest` is PID 1. It mounts the file systems, gets an address, takes the Mac's time zone and time, starts sshd and dockerd and keeps them running.

## Memory

The guest takes memory from macOS only as it uses it. It reports the memory it frees, and lodka gives that back to macOS. Idle, the guest trims its file cache.

When the guest runs out of memory, the kernel kills a container's process before dockerd.

## The Mac's folders

Shared folders are virtio-fs, served straight from macOS files. An edit on the Mac reaches the guest at once, inotify in containers included.

## The network

The VM is on a vmnet shared network, so macOS does NAT, DHCP and DNS. `host.docker.internal` is the Mac: TCP to it reaches a server on the Mac's localhost.

The guest's MTU is that of the Mac's route when the VM starts. A VPN turned on later with a smaller MTU takes a `lodka stop` and `lodka start`.

## Docker's socket and ports

Docker's socket on the Mac and every published port go over vsock into the guest. lodka listens on the Mac before the container starts, so a port that is taken fails `docker run` with the reason, as on Docker Desktop.

A port is on the Mac's localhost. Published on one of the Mac's addresses (`-p 192.168.1.20:8080:80`), it is on that address alone, for the network too.

The Mac's SSH agent is in containers at `/run/host-services/ssh-auth.sock`.

## Sleep and time

The guest powers off once nothing of yours has run in it for the time `sleep` sets: no container, build, `docker exec` or `lodka ssh` session, no open Docker connection, and no container that would start with dockerd. The process on the Mac stays and keeps Docker's socket, so the next `docker` command boots the guest again and waits for it. `lodka ssh` and `lodka start` wake it too; `lodka status` doesn't.

After `brew upgrade`, the VM wakes as the new version.

The guest's clock stands still while the Mac sleeps. lodka sets it within 2 s of a wake, and every 30 s.

## Stopping

As the VM stops, dockerd gets up to 90 s to stop the containers within their stop timeouts. `lodka stop --force` cuts it short.

## Files

By the XDG Base Directory spec:

- `~/.config/lodka`: `lodka.conf`, and dockerd's `daemon.json`.
- `~/.local/share/lodka`: the data disk and the SSH key.
- `~/.local/state/lodka`: the logs (`lodka.log`, `console.log`) and Docker's socket.

`lodka.conf` holds only what you chose: lines written by hand, and the sizes given to `lodka start`, which `lodka delete` drops. The rest are lodka's defaults, so a new version's defaults reach everyone.

## The data disk

Docker's data is an ext4 on `data.img`, a sparse file. What Docker frees goes back to the Mac at once, and the rest of the free space when the VM stops.

A flush from the guest is an `F_BARRIERFSYNC` on the Mac: writes before it reach the SSD before any write after it. What a flushed write survives:

- lodka, the guest or a container crashing, or `lodka stop --force`: all of it.
- A power cut, a forced power-off or a macOS panic: the last seconds may be lost, but only from the end. The file system stays whole, and a database opens at an earlier commit.

Two other choices, for comparison:

- A plain `fsync`, which Kiri, Lima (Colima's `vz`) and Apple's containerization use: the same seconds lost, in any order, which can break the file system or a database.
- `F_FULLFSYNC`: nothing lost, and about 15 times slower.

On the test Mac, 8 KiB written and flushed takes 60 µs with `fsync`, 300 µs with `F_BARRIERFSYNC` and 4,100 µs with `F_FULLFSYNC`. pgbench in a container gives 8,600–9,600 TPS with lodka's flush and 640 with `F_FULLFSYNC`.
