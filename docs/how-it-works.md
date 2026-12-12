# How lodka works

- The VMM: Hypervisor.framework's vCPUs and its in-kernel GICv3; virtio over MMIO for the console,
  entropy, the two disks, the network, vsock, the Mac's folders and the balloon; PSCI for the vCPUs
  and power; the Linux `Image` booted directly with a device tree, no firmware.
- The Mac's folders: virtio-fs, served from macOS files on the vCPU's own thread. Edits on the Mac
  reach the guest's caches and inotify in containers. A file is found again by its inode, or on a
  volume that can't turn an inode into a path (exFAT, FAT) by the path the guest found it at.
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
  guest, to dockerd's socket or the port on the guest's loopback.
- In the guest, `lodka-guest` is PID 1: it mounts the file systems, starts DHCP, sshd and dockerd
  (once DHCP gave DNS, as Docker's systemd unit waits for the network) and keeps them running, and tells lodka the guest's address and listening ports. At boot it
  takes the Mac's time zone, and puts a link to dockerd's socket at the path of the Mac's, which
  containers mount (Testcontainers). As the VM stops, dockerd gets up to 90 s, as systemd gives
  it, to stop the containers within their stop timeouts; a second `lodka stop` waits for the
  first, and only `--force` cuts it short.
- `lodka-guest` is also dockerd's userland proxy, in place of docker-proxy: for each port Docker
  publishes, lodka listens on the Mac before the container starts, or `docker run` fails with
  why, as on Docker Desktop. Idle, a proxy is one thread and about 0.3 MB of the VM's memory,
  docker-proxy 4.5 MB.
- Sleep: once nothing of the person's runs in the guest (a container, `docker exec`, a build, a `lodka ssh` session), no Docker API connection is open and no container would start with dockerd (`--restart always`, even stopped), for the time `sleep` sets, the guest powers off. `lodka _vm` stays, holding the VM's lock, its disk and Docker's socket, whose next connection waits in the socket's queue while the VM boots again in the same process. `lodka ssh` and `lodka start` wake it that way, `lodka status` doesn't. What the guest kept in memory goes, as at a stop.
- Out of memory in the guest, the kernel kills any container's or `lodka ssh` session's process
  before dockerd and what it starts (containerd, the shims, the proxies, a build's RUN steps):
  those run at oom_score_adj -500, as Docker's packages set it; udhcpc and sshd's listener at
  -1000; PID 1 it never kills.

Files, by the XDG Base Directory spec: settings in `~/.config/lodka/lodka.conf`, the disk and SSH
key in `~/.local/share/lodka`, logs (`lodka.log`, `console.log`) and the Docker socket in
`~/.local/state/lodka`. lodka.conf holds only what the user chose: lines written by hand, and
the sizes given to `lodka start`, which `lodka delete` drops; the rest are lodka's defaults, so a
new lodka's reach everyone. One saved by lodka 0.1 or 0.2, which wrote the defaults too, loses
`share = ~` alone and `rosetta = true` at the next start; its sizes stay.
