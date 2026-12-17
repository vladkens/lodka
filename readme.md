<div align="center">

<img src="docs/brand/header.png" alt="lodka" width="600" />

**A fast, open Docker Desktop alternative for Apple silicon Macs**

[<img src="https://badges.ws/github/release/vladkens/lodka" alt="version" />](https://github.com/vladkens/lodka/releases)
[<img src="https://badges.ws/github/license/vladkens/lodka" alt="license" />](https://github.com/vladkens/lodka/blob/main/LICENSE)
[<img src="https://badges.ws/badge/-/buy%20me%20a%20coffee/ff813f?icon=buymeacoffee&label" alt="donate" />](https://buymeacoffee.com/vladkens)

</div>

lodka runs Docker on your Apple silicon Mac. Containers need Linux, so every Docker for Mac runs
a small Linux VM; lodka is a free, open one, up in about a second from the terminal, with fast
shared folders and light when idle: an alternative to Docker Desktop, OrbStack and Colima.

```sh
brew install vladkens/tap/lodka docker docker-compose docker-buildx
lodka start                   # Docker is up in about a second
docker run --rm hello-world   # then the docker commands you know
```

## 🌟 Features

- ⚡ **Up in about a second**; `git status` in your folders 5× faster than in OrbStack
- 🔁 **Live reload just works**: dev servers in containers see your saves on the Mac at once
- 📂 **Your home in the VM** at the same path: `docker run -v "$PWD:/app"` just works
- 🔒 **No `~/Library` or `~/.*` in the VM**; read-only folders even its root can't change
- 🧠 **Light when idle**: about 1% of one core and 0.4 GB; freed memory goes back to the Mac
- 🔌 Containers' ports on `localhost`; the VM's own address (new each start) reachable too
- 🏠 `host.docker.internal` in containers and builds is the Mac's `localhost`, every port
- 🌐 Pulls and pushes through the Mac's proxy and its bypass list, with no hand edits
- 🧬 x86-64 images (`--platform linux/amd64`) run through the Mac's own Rosetta
- 🧩 Swarm services on published ports, WireGuard in containers, NFS and SMB volumes
- 💾 Docker's data on a sparse disk that gives freed space back to the Mac
- 🪶 A small guest: a kernel with only what Docker needs and a read-only erofs root
- 🦀 One Rust binary with its own VMM on Hypervisor.framework, no QEMU
- 🔑 `lodka ssh` into the VM as root, with a key lodka makes
- 🖥️ A terminal UI on `lodka` alone: containers and their logs, images, volumes, cleanup

Requires a Mac with Apple silicon on macOS 26 or later.

## 📥 Installation

```sh
brew install vladkens/tap/lodka
# the Docker CLI, if you have none yet, with compose and buildx
brew install docker docker-compose docker-buildx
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
lodka start                        # 2 CPUs, 4 GiB memory, 64 GiB disk
lodka start --cpus 6 --memory 8    # more for big builds; sizes are kept for the next start
docker run --rm -p 8080:80 nginx   # http://localhost:8080
lodka ssh                          # a root shell in the VM, in this folder if it's shared
lodka ssh -- uname -a              # a command there
lodka status
lodka stop
lodka delete                       # the disk with all images, containers and volumes; sizes too
lodka                              # the terminal UI
```

`lodka help` lists the commands. `lodka start` makes `lodka` Docker's current context, so
`docker` in every shell talks to the VM.

`lodka start` also fixes what Docker Desktop or a Homebrew install leaves in `~/.docker/config.json`, and says what it changed: Docker Desktop's credentials helper, gone with it, becomes the Keychain's (`osxkeychain`, from `docker-credential-helper`), where Docker Desktop kept your logins, and Homebrew's `docker compose` and `docker buildx` get their folder in `cliPluginsExtraDirs`. What it can't fix, it names with the `brew install` that does.

A tool that reads no Docker context and looks for `/var/run/docker.sock` (an IDE, dive, AWS SAM) finds lodka by `export DOCKER_HOST=unix://$HOME/.local/state/lodka/docker.sock` in the shell's profile, or by that path in its own Docker settings; `lodka status` shows it as `socket`.

After a minute with nothing running (no container, `docker` command or `lodka ssh` session), the VM sleeps: a few MB on the Mac until the next `docker` command or `lodka ssh` wakes it, in about a second. `sleep = 5m` or `sleep = off` in `~/.config/lodka/lodka.conf` changes that, from the next `lodka start`.

The VM's disk, `~/.local/share/lodka/data.img`, stays out of Time Machine, as Docker Desktop's does: `tmutil removeexclusion ~/.local/share/lodka/data.img` takes it into backups for good.

## 🖥️ The terminal UI

`lodka` alone on a terminal opens a small UI for what one does in Docker Desktop's or OrbStack's window, with five tabs:

- **Containers**: a table, a container a row: name, state, CPU, memory, compose project, image, ports
- **Projects**: a compose project a row: how many of its containers run, what they take, its volumes' size. `Space`, `r` and `d` start or stop, restart or delete all its containers, in the order compose does, the delete with the project's network, `e` shows its folder in Finder. `Enter` opens its page: its containers, as the Containers tab shows them, then its volumes and its networks, each a row with its own keys
- **Images** and **Volumes**: age, size, the containers that use them, where a volume is mounted
- **VM**: what `lodka status` shows, with its folders and files a key away in Finder; under it what stopped containers, unused images, anonymous volumes and the build cache take of the disk, and what a clean frees

`Enter` opens a container's page, its parts numbered as the tabs are: `1` its logs at their end, following them (going up reads the older lines, `t` shows Docker's time of each line, `w` wraps the long lines the screen cuts, the mouse or the arrows select whole lines, Shift with the arrows several, and `c` copies them), `2` its environment (`c` copies a value, `n` a name), `3` its processes, `4` the rest of what Docker says of it, a label a row (`c` copies one). `Space` starts or stops a container, `r` restarts, `d` deletes, asking whether the volumes no other container uses go too, `Enter` on a row of the disk cleans; what stops, deletes or cleans asks first. `x` opens a shell in a container or in a volume, `o` the published port in the browser, `e` the folder in Finder, `i` the details. `s` sorts a table by its next column, `S` turns the order. A line over each list starts with `/ search` and sums the list up on its right: how many containers are in each state, how many images or volumes, how big, and how many no container uses. The bottom line says what the running containers take of the VM's CPU and memory. `/` finds rows in that line, by name, containers by project or image too, as it is typed; `Enter` keeps it, `Esc` shows the sums again. The bottom line shows the main keys of the selected row, `?` all of the screen's; `q` closes what is open and, on the tabs, quits.

The UI doesn't keep the VM awake: with no container running it lets go of Docker a minute after the last key, so the VM sleeps as it would without it, and the next key wakes it.

## 🔑 The SSH agent in containers

Containers get the Mac's SSH agent as on Docker Desktop, by mounting it, for any user in the container:

```sh
docker run --rm -v /run/host-services/ssh-auth.sock:/run/host-services/ssh-auth.sock \
  -e SSH_AUTH_SOCK=/run/host-services/ssh-auth.sock alpine sh -c 'apk add -q openssh && ssh-add -l'
```

It is the agent of the shell that ran `lodka start`, its `SSH_AUTH_SOCK`: 1Password's or Secretive's if your shell sets it so. `lodka start` again, while the VM runs, gives the VM this shell's; `lodka status` shows which.

## 📂 Folders

The VM has your home at the same path, read-write, but not `~/Library` (keychains, browsers'
cookies, mail) or the dot names in `~` (`~/.ssh`, `~/.aws`, `~/.zshrc`), and the Mac's `/tmp`
and your `$TMPDIR`, as Docker Desktop does. A path outside them fails in `docker run -v`, rather
than mounting an empty folder, but in `/tmp`, which is the VM's own when the Mac's isn't shared.
`share` lines in `~/.config/lodka/lodka.conf` share exactly what they list instead, from the next
`lodka start`:

```conf
# the default
share = ~
share = /tmp
share = $TMPDIR
# read-only, though under a hidden name
share = ~/.config/gh:ro
# only folders under /Users, /Volumes, /tmp and /var/folders
share = /Volumes/Data
# or nothing: share = none
```

A folder inside another one shared is a rule of it: seen even where it would be hidden, with its
own mode, and the folders on the way to it list only it and are read-only. lodka's file server
holds to this, not the guest: root in the VM sees nothing hidden and changes nothing read-only.
`lodka status` lists what is shared.

## ⚙️ Docker's settings and certificates

dockerd's settings go in `~/.config/lodka/daemon.json`, in the format of Linux's `/etc/docker/daemon.json`: Docker Desktop's Docker Engine settings, Colima's `docker:` key and OrbStack's `docker.json` work as they are. Root CAs, such as a corporate proxy's, are PEM `.crt` files in `~/.docker/certs.d`, and a registry's own certificates a folder of its name there, as Docker Desktop and Colima read them. Both reach the VM at each `lodka start`:

```sh
mkdir -p ~/.config/lodka ~/.docker/certs.d
echo '{"registry-mirrors": ["https://mirror.gcr.io"], "insecure-registries": ["myreg.local:5000"]}' \
  > ~/.config/lodka/daemon.json
# a root CA from the Mac's keychain
security find-certificate -c "Zscaler Root CA" -p /Library/Keychains/System.keychain \
  > ~/.docker/certs.d/zscaler.crt
# a registry's own CA; client.cert and client.key for its client certificate
mkdir -p ~/.docker/certs.d/myreg.local:5000 && cp ca.crt ~/.docker/certs.d/myreg.local:5000/
lodka stop && lodka start
```

The VM trusts the root CAs: dockerd's pulls and pushes, `docker build`'s `FROM` and `ADD`, `lodka ssh`. A container trusts its image's own, as on Linux, unless given the VM's: `docker run -v /etc/ssl/certs/ca-certificates.crt:/etc/ssl/certs/ca-certificates.crt:ro`. A daemon.json that isn't JSON fails `lodka start` with its line; one dockerd refuses (a value of the wrong type, `hosts`, which is lodka's) or can't start with (a storage driver the VM lacks) leaves Docker running with lodka's defaults, and `lodka start` and `lodka status` say why.

## 🌐 The Mac's proxy

dockerd's pulls, pushes and builds' image fetches go through the Mac's web proxy, the HTTP and HTTPS ones in System Settings › Network › Proxies, with no hand edits; hosts its bypass list names, the LAN and `.local` names go straight. A proxy turned on or off there counts from the next pull. `proxies` in `~/.config/lodka/daemon.json` takes its place, and `proxy = false` in `~/.config/lodka/lodka.conf` turns it off, from the next `lodka start`; `lodka status` shows which. A PAC file, a SOCKS proxy or one that asks for a password isn't followed.

Containers' own traffic doesn't go through it: the Docker CLI gives them a proxy from `proxies` in `~/.docker/config.json`, as on Linux:

```json
{ "proxies": { "default": { "httpProxy": "http://host.docker.internal:3128", "httpsProxy": "http://host.docker.internal:3128" } } }
```

## 🗄️ NFS and SMB volumes

Docker's `local` driver mounts NFS and SMB shares as volumes, as on Linux. dockerd mounts them itself, with no `mount.nfs`, so the server goes in `addr` and the NFS version in `nfsvers`: none means 3, `4` means 4.0, and `4.1` or `4.2` ask for those.

```sh
docker volume create --driver local --opt type=nfs --opt device=:/export \
  --opt o=addr=192.168.1.10,rw,nfsvers=4.1 nfs-data
docker volume create --driver local --opt type=cifs --opt device=//192.168.1.10/share \
  --opt o=username=me,password=secret smb-data
docker run --rm -v nfs-data:/data alpine ls /data
```

NFS 3 needs `nolock` among the options: the VM runs no rpcbind, which NFS 3's locks need, so its locks stay in the VM. The server sees the VM's connections come from ports above 1023, as the Mac's NAT gives them: a Linux export needs `insecure`, the Mac's own NFS server `nfs.server.mount.require_resv_port = 0` in `/etc/nfs.conf`.

## ⚖️ Compared to Docker Desktop, OrbStack, Colima and Kiri

[Docker Desktop](https://www.docker.com/products/docker-desktop/) and [OrbStack](https://orbstack.dev) are apps with a window, paid for work in a company (Docker Desktop in bigger ones); [Colima](https://github.com/abiosoft/colima) is free and open, run from the terminal, on Lima's VMs; [Kiri](https://github.com/libracoder/kiri) is free and open too, with an engine of its own in place of Docker's. lodka is free and open as Colima and Kiri are; it reads your folders faster than any of the four, and writes into them within 15% of the fastest.

How fast each VM does a developer's daily work, and what it costs idle. Every VM gets 4 CPUs and 8 GiB, no containers of its own, and runs alone on the Mac, with the same images.

| VM | `git status` | `npm ci` | `git clone` | `docker build` | `docker run` | Start | Idle memory |
|---|---:|---:|---:|---:|---:|---:|---:|
| **lodka** | **47ms** | 1.34s | 37.3s | **7.2s** | 146ms | 0.7s | **2MB** |
| [OrbStack](https://orbstack.dev) | 243ms | **1.19s** | **32.9s** | 7.8s | 217ms | 0.8s | 472MB |
| [Colima](https://github.com/abiosoft/colima) | 1069ms | 2.43s | 82.1s | 7.3s | 138ms | 9.0s | 1182MB |
| [Docker Desktop](https://www.docker.com/products/docker-desktop/) | 75ms | 1.61s | 39.2s | 7.3s | 130ms | 2.0s | 1177MB |
| [Kiri](https://github.com/libracoder/kiri) | 739ms | 2.64s | 77.9s | 7.3s | **48ms** | **0.7s** | 14MB |
| lodka against the best other | 1.6× faster | 13% slower | 13% slower | the same | 3.1× slower | the same | 7.0× less |

*`git status`* runs in kubernetes (32 thousand files) in a folder of the Mac that a container mounts; *`npm ci`* installs 489 packages from a local cache into such a folder, and *`git clone`* writes llvm-project's 195 thousand files into one. *`docker build`* builds a small TypeScript app with no cache. *`docker run`* is a warm `docker run --rm`. *Start* is the time until Docker answers. *Idle memory* is what the VM's processes take on the Mac after 5 min with no containers, when lodka and Kiri have put their VM to sleep; with one container running lodka takes 404 MB and Kiri 374 MB. The numbers are medians of 3 rounds, on a MacBook Pro with an Apple M2 and 24 GB, macOS 27.

Live reload was measured too: dev servers in containers (FastAPI under uvicorn, vite), their code edited on the Mac. In lodka they missed no save and reloaded as fast as in OrbStack, Docker Desktop and [Kiri](https://github.com/libracoder/kiri), and after a `git checkout` about twice as fast as in OrbStack. In Colima they reloaded on no save.

The first `git status` after a start, `find`, Mac edits seen through inotify, a tarball unpacked and `npm ci` of 90 thousand files in a Mac folder, every kind of save under live reload, `npm ci` and 1 GiB written inside a container, the stop, idle CPU, idle with a container running, the spread between rounds, the versions and the method are in [docs/benchmarks.md](docs/benchmarks.md); how lodka works inside, in [docs/how-it-works.md](docs/how-it-works.md).

## 🤝 Contributing

Pull requests are welcome, including ones made with agents: point yours at [AGENTS.md](AGENTS.md).

## 📝 License

Distributed under the [MIT License](LICENSE).
