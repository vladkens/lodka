# How lodka works

- The VMM: Hypervisor.framework's vCPUs and its in-kernel GICv3; virtio over MMIO for the console,
  entropy, the two disks, the network, vsock, the Mac's folders and the balloon; PSCI for the vCPUs
  and power; the Linux `Image` booted directly with a device tree, no firmware.
- The Mac's folders: virtio-fs, served from macOS files on the vCPU's own thread. Edits on the Mac
  reach the guest's caches and inotify in containers. A file is found again by its inode, or on a
  volume that can't turn an inode into a path (exFAT, FAT) by the path the guest found it at.
- Memory: guest RAM in 2 MiB pieces, then 64 KiB once given back; the guest reports the memory it
  frees (free page reporting), and the VMM gives whole pieces back to macOS at once. Idle, the
  guest trims its page cache.
- The network: a vmnet shared network, so macOS does NAT, DHCP and DNS. Packets go between vmnet
  and guest memory with no copy. The guest's MTU is that of the Mac's route at the VM's start: a
  VPN turned on later with a smaller MTU takes a `lodka stop` and `lodka start`.
- Docker's socket and containers' ports on the Mac: each connection goes over vsock into the
  guest, to dockerd's socket or the port on the guest's loopback.
- In the guest, `lodka-guest` is PID 1: it mounts the file systems, starts DHCP, sshd and dockerd
  and keeps them running, and tells lodka the guest's address and listening ports. At boot it
  takes the Mac's time zone, and puts a link to dockerd's socket at the path of the Mac's, which
  containers mount (Testcontainers). As the VM stops, dockerd gets up to 90 s, as systemd gives
  it, to stop the containers within their stop timeouts; a second `lodka stop` waits for the
  first, and only `--force` cuts it short.
- `lodka-guest` is also dockerd's userland proxy, in place of docker-proxy: for each port Docker
  publishes, lodka listens on the Mac before the container starts, or `docker run` fails with
  why, as on Docker Desktop. Idle, a proxy is one thread and about 0.3 MB of the VM's memory,
  docker-proxy 4.5 MB.
- Out of memory in the guest, the kernel kills any container's or `lodka ssh` session's process
  before dockerd and what it starts (containerd, the shims, the proxies, a build's RUN steps):
  those run at oom_score_adj -500, as Docker's packages set it; udhcpc and sshd's listener at
  -1000; PID 1 it never kills.
- A box (`lodka box`) is a second `lodka _vm` for one git repository, with its own disk and
  dockerd, and no network card, shares, Rosetta or ports. `lodka-guest` puts 10.0.2.2 on the loopback,
  which containers on Docker's bridge reach too, and joins TCP on ports 3128 and 3129 there to
  lodka on the Mac over vsock. On 3128 is an HTTP proxy, which takes names on its list only:
  `CONNECT` to port 443, whose TLS hello must ask for the same name, never encrypted, unless
  `allow = *` lets out any name (a CDN's address serves other sites too), and plain `http://` to
  port 80. It resolves them on the Mac and connects only when every address is public and not
  the Mac's or its network's. The guest has no DNS: a program that ignores the proxy reaches
  nothing. On 3129 is the key gateway: a request to `/NAME/...`
  goes on over TLS (Network.framework) to the API NAME stands for, any key in its headers or
  query replaced with the user's, its body sent as its head frames it and no further. The agent
  runs in a container on the guest's network with the box's Docker socket; its code is a clone
  from a git bundle, and `lodka box fetch` takes back the box's new commits in a bundle the box
  makes, as `box/*` (`box-NAME/*` from a linked worktree, whose box is another).

Files, by the XDG Base Directory spec: settings in `~/.config/lodka/lodka.conf`, the disk and SSH
key in `~/.local/share/lodka`, logs (`lodka.log`, `console.log`) and the Docker socket in
`~/.local/state/lodka`; a box's in `boxes/NAME` in the last two, the keys its gateway adds in
`~/.local/share/lodka/keys`, a file each that only the user reads. lodka.conf holds only what the
user chose: lines written by hand, and the sizes given to `lodka start`, which `lodka delete`
drops; the rest are lodka's defaults, so a new lodka's reach everyone. One saved by lodka 0.1 or
0.2, which wrote the defaults too, loses `share = ~` alone and `rosetta = true` at the next start;
its sizes stay.
