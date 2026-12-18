# How lodka works

- The VMM: Hypervisor.framework's vCPUs and its in-kernel GICv3; virtio over MMIO for the console,
  entropy, the two disks, the network, vsock, the Mac's folders and the balloon; PSCI for the vCPUs
  and power; the Linux `Image` booted directly with a device tree, no firmware.
- The Mac's folders: virtio-fs, served from macOS files on the vCPU's own thread. Edits on the Mac
  reach the guest's caches and inotify in containers. A file is found again by its inode, or on a
  volume that can't turn an inode into a path (exFAT, FAT) by the path the guest found it at.
  A file the guest wrote is closed on a thread of its own, so the guest's `close()` doesn't wait
  for macOS. A file the guest made itself has no capability to look up, so its first write asks
  macOS nothing.
- Memory: guest RAM in 2 MiB pieces, then 64 KiB once given back; the guest reports the memory it
  frees (free page reporting), and the VMM gives whole pieces back to macOS at once. Idle, the
  guest trims its page cache down to 128 MiB. Its kernel reserves little at boot (a 1 MiB bounce
  buffer, the linear map in 2 MiB blocks), and gives huge pages only to programs that ask.
- The network: a vmnet shared network, so macOS does NAT, DHCP and DNS. Packets go between vmnet
  and guest memory with no copy. The guest's MTU is that of the Mac's route at the VM's start: a
  VPN turned on later with a smaller MTU takes a `lodka stop` and `lodka start`. The guest's MAC
  address is lodka's own, so the guest boots while vmnet starts the interface. Its kernel ticks at
  1000 Hz and expedites RCU's grace periods, which each iptables change Docker makes waits for.
- Docker's socket and containers' ports on the Mac: each connection goes over vsock into the
  guest, to dockerd's socket or the port on the guest's loopback. A UDP port's datagrams go on
  one stream for each of its addresses, each with its client's address; in the guest each client
  gets a flow, a socket of its own to the port, which ends after 90 s with no datagram, as
  docker-proxy's do. Replies leave from the port on the Mac.
- The Mac from containers: `host.docker.internal` is the Mac's address on the shared network,
  the guest's gateway, and dockerd's `host-gateway`. In the guest iptables redirects TCP to it,
  but for the DNS port, to lodka-guest, which dials lodka over vsock with the port; lodka
  connects to it on the Mac's 127.0.0.1, else ::1, so a server on the Mac's localhost answers,
  and a port nothing listens on resets the connection. DNS queries to the Mac go to lodka-guest
  too, which answers the name and passes the rest on. UDP and ping to it reach the Mac itself.
- The Mac's SSH agent: the guest listens at `/run/host-services/ssh-auth.sock`, made before
  dockerd starts a container that mounts it; each connection goes over vsock to the Mac, where
  lodka connects anew to the agent `lodka start` saved (`agent` in the state folder), so one that
  went away and came back at its path answers again.
- In the guest, `lodka-guest` is PID 1: it mounts the file systems, starts DHCP, sshd and dockerd
  (once DHCP gave DNS, as Docker's systemd unit waits for the network) and keeps them running, and tells lodka the guest's address and listening ports. Before dockerd, it takes from lodka, over vsock, the files `lodka start` read, which lodka gives only to a boot's first connection: daemon.json into `/etc/docker`, the root CAs into a tmpfs over `/usr/local/share/ca-certificates` and by `update-ca-certificates` into the system's bundle, registries' certificates into `/etc/docker/certs.d`; the same at each wake. dockerd checks the user's daemon.json first (`--validate`); one it refuses, or one dockerd exits with twice before Docker first answers, gives way to lodka's defaults, and the guest tells lodka why. A reboot reads the files again, and keeps the ones it ran with when it can't. dockerd's flags are only its socket and its userland proxy, lodka's other settings (`log-level`) in daemon.json: dockerd refuses a key set both ways. At boot it
  takes the Mac's time zone and time, and puts a link to dockerd's socket at the path of the Mac's, which
  containers mount (Testcontainers). As the VM stops, dockerd gets up to 90 s, as systemd gives
  it, to stop the containers within their stop timeouts; a second `lodka stop` waits for the
  first, and only `--force` cuts it short.
- dockerd starts containerd through a small wrapper that sets umask 0022, as Docker's packages
  do on Linux. dockerd clears its own umask since Docker 29.6, and `docker exec` processes take
  containerd's, so the files they make are 644 and their folders 755.
- The Mac's proxy: dockerd's own traffic (pulls, pushes, a build's image fetches) goes through a
  small proxy lodka runs on the Mac, set as `proxies` in dockerd's daemon.json. For each request
  it asks macOS where the URL goes, as Safari would: to the HTTP or HTTPS proxy set in System
  Settings, or straight for a host on its bypass list. So a proxy turned on or off counts from
  the next request, with no restart. A proxy in the user's daemon.json wins; a PAC file or a
  SOCKS proxy is not followed.
- `lodka-guest` is also dockerd's userland proxy: for each port Docker publishes, TCP or UDP,
  lodka listens on the Mac before the container starts, or `docker run` fails with why, as on
  Docker Desktop. For a TCP port it is the proxy, in place of docker-proxy: idle, one thread and
  about 0.3 MB of the VM's memory, docker-proxy 4.5 MB; a UDP port then goes to docker-proxy.
  A port published on one of the Mac's own addresses (`-p 192.168.1.20:8080:80`) is bound in the
  guest without the address (`ip_nonlocal_bind`, set before dockerd starts); lodka listens on
  that address alone, for the network too, and the guest joins each connection or datagram to
  the container the proxy names. An address the Mac hasn't, or a port below 1024 there, which
  only root may take on one address, fails `docker run`.
- Sleep: once nothing of the person's runs in the guest (a container, `docker exec`, a build, a `lodka ssh` session), no Docker API connection is open and no container would start with dockerd (`--restart always`, even stopped), for the time `sleep` sets, the guest powers off. `lodka _vm` stays, holding the VM's lock, its disk and Docker's socket, whose next connection waits in the socket's queue while the VM boots again in the same process. `lodka ssh` and `lodka start` wake it that way, `lodka status` doesn't. What the guest kept in memory goes, as at a stop. The process runs again by the path `lodka start` was run by, so after `brew upgrade` the VM sleeps and wakes as the new version, which it signs first, as `lodka start` would.
- The terminal UI talks to dockerd over the same socket as the Docker CLI. With no container
  running, it closes its connection a minute after the last key, so the VM still sleeps, and the
  next key opens it again.
- Time: the guest's clock stands still while the Mac sleeps. lodka sends it the Mac's time every 30 s, and within 2 s of a wake: it looks every 2 s whether the Mac's clock moved on more than its monotonic one, which stops in sleep too. The guest steps its clock when it is off by half a second or more, and slews a smaller gap.
- Out of memory in the guest, the kernel kills any container's or `lodka ssh` session's process
  before dockerd and what it starts (containerd, the shims, the proxies, a build's RUN steps):
  those run at oom_score_adj -500, as Docker's packages set it; udhcpc and sshd's listener at
  -1000; PID 1 it never kills.

Files, by the XDG Base Directory spec: settings in `~/.config/lodka/lodka.conf`, dockerd's in
`daemon.json` next to it, the terminal UI's choices (the logs' wrap and times, each tab's sort)
in `ui.conf` there too (root CAs and registries' certificates are the Docker CLI's, in
`~/.docker/certs.d`), the disk and SSH
key in `~/.local/share/lodka`, logs (`lodka.log`, `console.log`), the Docker socket and the SSH
agent's path in `~/.local/state/lodka`. lodka.conf holds only what the user chose: lines written by hand, and
the sizes given to `lodka start`, which `lodka delete` drops; the rest are lodka's defaults, so a
new lodka's reach everyone. One saved by lodka 0.1 or 0.2, which wrote the defaults too, loses
`share = ~` alone and `rosetta = true` at the next start; its sizes stay.

## The data disk

Docker's data is an ext4 in the guest on `data.img`, a sparse file in `~/.local/share/lodka`. What
ext4 frees becomes a hole in the file at once: ext4 discards it, and lodka punches the hole
(`F_PUNCHHOLE`). ext4 sends those discards from a worker that gives up once an unmount starts, so
as the VM stops the guest trims the disk, for up to a second, before unmounting it. The first
trim since a boot takes all the free space, so it also gives back what a `--force` stop left.

A flush from the guest is an `F_BARRIERFSYNC` on the Mac: the writes before it go to the SSD,
which stores them before any write after it, though maybe not yet when it returns. ext4 sends two
for each commit of its journal (before the commit block and after it, as virtio-blk has no FUA),
so an `fsync` that grows a file waits for two, one that overwrites in place for one. What a write
the guest flushed survives, by what a flush is on the Mac (Apple's fsync(2) and fcntl(2)):

- lodka, the guest or a container crashing, `lodka stop --force`: all of it, with any of them. It
  is in macOS's cache, which macOS writes out.
- A power cut on a Mac with no battery, a forced power-off, a macOS panic or hang that resets the
  Mac: with the barrier, the last seconds of writes may be lost, flushed ones too, but only from
  the end. ext4 replays its journal to a whole file system; a database opens at an earlier commit.
- The same with a plain `fsync`, Virtualization.framework's `.fsync`, which Kiri, Lima (Colima's
  `vz`) and Apple's containerization use: the same seconds lost, in any order. The SSD may keep a
  later write and lose an earlier one ("This is not a theoretical edge case", fsync(2)), which
  ext4's journal can't replay past: its tail may move past a transaction whose blocks never
  reached their places, which leaves a broken file system, and a database may keep data pages
  whose log is lost. Pulling the power of an M1 Mac mini loses some 5 s of data written with
  `fsync` ([Hector Martin](https://news.ycombinator.com/item?id=30370913)).
- With `F_FULLFSYNC`, Virtualization.framework's `.full`: all of it, though Apple calls even that
  a best effort.

On the M2, 8 KiB written and flushed on APFS takes 60 µs with `fsync`, 300 with `F_BARRIERFSYNC`
and 4 100 with `F_FULLFSYNC`. In a container, 8 KiB written in place and fsynced takes 230 µs, 90
with the guest's flush a plain `fsync` and 4 500 with `F_FULLFSYNC`; pgbench (8 clients, scale
20, `synchronous_commit=on`) gives 8 600–9 600 TPS, 10 300–13 100 and 640. 8 KiB appended and
fsynced: 630–790 µs, Kiri 273; pgbench in Kiri 15 000 TPS. Of a flush, 10–40 µs are lodka's,
the rest is the Mac's.
