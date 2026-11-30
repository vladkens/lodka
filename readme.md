# lodka

<div align="center">

**A small, fast Docker VM for Apple silicon Macs**

[<img src="https://badges.ws/github/release/vladkens/lodka" alt="version" />](https://github.com/vladkens/lodka/releases)
[<img src="https://badges.ws/github/license/vladkens/lodka" alt="license" />](https://github.com/vladkens/lodka/blob/main/LICENSE)
[<img src="https://badges.ws/badge/-/buy%20me%20a%20coffee/ff813f?icon=buymeacoffee&label" alt="donate" />](https://buymeacoffee.com/vladkens)

</div>

lodka runs Docker in a small Linux VM, started from the terminal as Colima is, and aims to be as
fast as OrbStack: its own VMM on Hypervisor.framework, no QEMU, no Virtualization.framework.

## 🌟 Features

- 🦀 One binary in Rust; the VM runs in the background in a process of its own
- 🪶 A small guest: a kernel with only what Docker needs and a read-only erofs root
- 💾 Docker's data on a sparse disk that gives freed space back to the Mac
- 🔌 Containers' ports on `localhost`; the VM's own address (new each start) reachable too
- 📂 Your home in the VM at the same path: `docker run -v "$PWD:/app"` just works
- 🔒 No `~/Library` or `~/.*` in the VM; read-only folders even its root can't change
- 🧠 Memory the VM no longer uses goes back to the Mac, its idle file cache too
- 🔑 `lodka ssh` into the VM as root, with a key lodka makes

Requires a Mac with Apple silicon on macOS 26 or later.

## 📥 Installation

```sh
brew install vladkens/tap/lodka
```

Or from the sources:

```sh
git clone https://github.com/vladkens/lodka && cd lodka
make build images    # the guest is built in a container: OrbStack or Colima running
cp target/release/lodka /usr/local/bin/ && mkdir -p /usr/local/share/lodka
cp guest/out/Image guest/out/rootfs.img /usr/local/share/lodka/
```

lodka signs itself ad hoc with the hypervisor and virtualization entitlements the first time it
starts the VM.

## 🚀 Usage

```sh
lodka start                        # all the Mac's CPUs, half its memory up to 8 GiB, 64 GiB disk
lodka start --cpus 4 --memory 6    # sizes are kept for the next start
docker context use lodka           # the context lodka start adds
docker run --rm -p 8080:80 nginx   # http://localhost:8080
lodka ssh                          # a root shell in the VM; lodka ssh -- uname -a
lodka status
lodka stop
lodka delete                       # the disk, with all images, containers and volumes
```

## 📂 Folders

The VM has your home at the same path, read-write, but not `~/Library` (keychains, browsers'
cookies, mail) or the dot names in `~` (`~/.ssh`, `~/.aws`, `~/.zshrc`). `share` lines in
`~/.config/lodka/lodka.conf` share exactly what they list instead, from the next `lodka start`:

```conf
# the default
share = ~
# read-only, though under a hidden name
share = ~/.config/gh:ro
# only folders under /Users and /Volumes
share = /Volumes/Data
# or nothing: share = none
```

A folder inside another one shared is a rule of it: seen even where it would be hidden, with its
own mode, and the folders on the way to it list only it and are read-only. lodka's file server
holds to this, not the guest: root in the VM sees nothing hidden and changes nothing read-only.
`lodka status` lists what is shared.

## ⚙️ How it works

- The VMM: Hypervisor.framework's vCPUs and its in-kernel GICv3; virtio over MMIO for the console,
  entropy, the two disks, the network, vsock, the Mac's folders and the balloon; PSCI for the vCPUs
  and power; the Linux `Image` booted directly with a device tree, no firmware.
- The Mac's folders: virtio-fs, served from macOS files on the vCPU's own thread. Edits on the Mac
  reach the guest's caches and inotify in containers.
- Memory: guest RAM in 2 MiB pieces, then 64 KiB once given back; the guest reports the memory it
  frees (free page reporting), and the VMM gives whole pieces back to macOS at once. Idle, the
  guest trims its page cache.
- The network: a vmnet shared network, so macOS does NAT, DHCP and DNS. Packets go between vmnet
  and guest memory with no copy.
- Docker's socket and containers' ports on the Mac: each connection goes over vsock into the
  guest, to dockerd's socket or the port on the guest's loopback.
- In the guest, `lodka-guest` is PID 1: it mounts the file systems, starts DHCP, sshd and dockerd
  and keeps them running, and tells lodka the guest's address and listening ports.

Files, by the XDG Base Directory spec: settings in `~/.config/lodka/lodka.conf`, the disk and SSH
key in `~/.local/share/lodka`, logs (`lodka.log`, `console.log`) and the Docker socket in
`~/.local/state/lodka`.

## 📝 License

Distributed under the [MIT License](LICENSE).
