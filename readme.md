<div align="center">

<img src="docs/brand/header.png" alt="lodka" width="600" />

**A fast, open Docker Desktop alternative for Apple silicon Macs**

[<img src="https://badges.ws/github/release/vladkens/lodka" alt="version" />](https://github.com/vladkens/lodka/releases)
[<img src="https://badges.ws/github/license/vladkens/lodka" alt="license" />](https://github.com/vladkens/lodka/blob/main/LICENSE)
[<img src="https://badges.ws/badge/-/buy%20me%20a%20coffee/ff813f?icon=buymeacoffee&label" alt="donate" />](https://buymeacoffee.com/vladkens)

</div>

lodka runs Docker on your Mac in a small Linux VM, as Colima, Docker Desktop and OrbStack do. It's free and open, starts in under a second and reads your folders faster than any of them. When nothing runs, the VM sleeps and gives its memory back to the Mac.

<div align="center">
  <img src="https://github.com/vladkens/lodka/blob/assets/lodka-v0.5.webp?raw=true" alt="lodka in a terminal: lodka start, then the terminal UI with containers, a compose project, live logs, an image's layers and the VM's disk" />
</div>

## 🌟 Features

- ⚡ **Up in under a second**; `git status` in your folders 20× faster than in Colima
- 🔁 **Live reload just works**: dev servers in containers see every save on the Mac; in Colima they don't
- 💤 **Sleeps when idle**: 2 MB on the Mac against Colima's 1.2 GB, woken by the next `docker` command
- 📂 Your home in the VM at the same path: `docker run -v "$PWD:/app"` just works
- 🔒 **No `~/Library` or `~/.ssh` in the VM**: keychains, cookies and keys stay on the Mac
- 🔌 Containers' ports on `localhost`; `host.docker.internal` is the Mac's `localhost`
- 🔑 The Mac's SSH agent in containers, for private git clones without copying keys
- 🧬 x86-64 images (`--platform linux/amd64`) through the Mac's own Rosetta
- 🌐 Pulls and pushes through the Mac's proxy, with no hand edits
- 🧩 Swarm, WireGuard in containers, NFS and SMB volumes
- 🖥️ A terminal UI on `lodka` alone: compose projects, logs, image layers, the disk
- 🦀 One Rust binary with its own VMM on Hypervisor.framework, no QEMU

Requires a Mac with Apple silicon on macOS 26 or later.

## 📥 Installation

Install with [Homebrew](https://brew.sh/), with the Docker CLI if you have none yet:

```sh
brew install vladkens/tap/lodka
brew install docker docker-compose docker-buildx
```

<details>
<summary>Build from the sources</summary>

The guest is built in a container, so OrbStack or Colima must be running:

```sh
git clone https://github.com/vladkens/lodka && cd lodka
make build images
cp target/release/lodka /usr/local/bin/ && mkdir -p /usr/local/share/lodka
cp guest/out/Image guest/out/rootfs.img /usr/local/share/lodka/
```

</details>

## 🚀 Usage

```sh
lodka start                        # 2 CPUs, 4 GiB memory, 64 GiB disk
lodka start --cpus 6 --memory 8    # more for big builds, kept for the next start
docker run --rm -p 8080:80 nginx   # http://localhost:8080
lodka ssh                          # a root shell in the VM, in this folder if it's shared
lodka status                       # the VM, its folders and Docker's socket
lodka stop
lodka                              # the terminal UI
```

`lodka start` makes `lodka` Docker's current context, so `docker` in every shell talks to the VM. `lodka help` lists the commands.

### Terminal UI

`lodka` alone opens your containers in the terminal, with no app to keep open. Start, stop or delete a compose project as one thing, follow and copy logs, see what each Dockerfile step adds to an image and what fills the disk. Left open, it doesn't keep the VM awake. Press `?` on any screen to see its keys.

## ⚙️ Settings

lodka reads its settings from `~/.config/lodka/lodka.conf`, a `key = value` per line. `lodka start --cpus`, `--memory` and `--disk` save the sizes there too. Restart the VM with `lodka stop && lodka start` to apply a change; `lodka status` shows what it runs with.

| Setting | Default | What it does |
|---|---|---|
| `cpus` | `2` | the VM's CPUs |
| `memory` | `4` | its memory, GiB |
| `disk` | `64` | the most its disk grows to, GiB |
| `share` | `~`, `/tmp`, `$TMPDIR` | a Mac folder in the VM at the same path, a line each; `PATH:ro` for read-only, `none` for none |
| `sleep` | `1m` | how long the VM idles before it sleeps: `30s`, `5m`, `1h` or `off` |
| `rosetta` | `true` | x86-64 images through the Mac's Rosetta |
| `proxy` | `true` | Docker's pulls and pushes through the Mac's proxy |

`share` lines list exactly what the VM sees, so keep the default ones when you add your own:

```conf
share = ~
share = /tmp
share = $TMPDIR
share = /Volumes/Data
# read-only, though under a hidden name
share = ~/.config/gh:ro
```

Only folders under `/Users`, `/Volumes`, `/tmp` and `/var/folders` can be shared. `~` comes without `~/Library` (keychains, cookies, mail) and the dot names (`~/.ssh`, `~/.aws`), unless a line names one. The Mac holds to this, not the VM: even root in the VM can't see a hidden folder or change a read-only one.

### Docker's settings and certificates

dockerd's settings go in `~/.config/lodka/daemon.json`, as in `/etc/docker/daemon.json` on Linux. Docker Desktop's Docker Engine settings, Colima's `docker:` key and OrbStack's `docker.json` work as they are. Root CAs, such as a corporate proxy's, go in `~/.docker/certs.d` as `.crt` files, as for Docker Desktop and Colima:

```sh
mkdir -p ~/.config/lodka ~/.docker/certs.d
echo '{"registry-mirrors": ["https://mirror.gcr.io"], "insecure-registries": ["myreg.local:5000"]}' \
  > ~/.config/lodka/daemon.json
# a root CA from the Mac's keychain
security find-certificate -c "Zscaler Root CA" -p /Library/Keychains/System.keychain \
  > ~/.docker/certs.d/zscaler.crt
lodka stop && lodka start
```

The VM trusts these CAs for pulls, pushes and builds. A container trusts its image's own, as on Linux, unless you give it the VM's: `-v /etc/ssl/certs/ca-certificates.crt:/etc/ssl/certs/ca-certificates.crt:ro`.

Docker's pulls and pushes use the proxy set in the Mac's System Settings, with its bypass list, unless daemon.json has `proxies`. A PAC file, a SOCKS proxy or one with a password isn't followed.

## 🚚 Moving from Docker Desktop

What you had on Docker Desktop works the same:

- `host.docker.internal` reaches servers on the Mac's `localhost`
- the Mac's SSH agent at `/run/host-services/ssh-auth.sock`
- root CAs in `~/.docker/certs.d`, the Docker Engine settings as `daemon.json`
- the VM's disk is kept out of Time Machine

`lodka start` fixes what Docker Desktop leaves in `~/.docker/config.json` and says what it changed, so your logins and Homebrew's `docker compose` keep working.

A tool that looks for `/var/run/docker.sock`, such as an IDE, dive or AWS SAM, finds lodka with this line in your shell's profile:

```sh
export DOCKER_HOST=unix://$HOME/.local/state/lodka/docker.sock
```

Containers get the Mac's SSH agent by mounting it:

```sh
docker run --rm -v /run/host-services/ssh-auth.sock:/run/host-services/ssh-auth.sock \
  -e SSH_AUTH_SOCK=/run/host-services/ssh-auth.sock alpine sh -c 'apk add -q openssh && ssh-add -l'
```

It's the agent of the shell that ran `lodka start`: 1Password's or Secretive's, if your shell uses it.

## ⚖️ Compared to Colima, Docker Desktop, OrbStack and Kiri

Colima is free and open, but slow in your folders, and dev servers in it miss your saves. Docker Desktop and OrbStack are apps with a window, paid for work in a company (Docker Desktop in bigger ones). Kiri is free too, with an engine of its own in place of Docker's.

Each VM with 4 CPUs and 8 GiB, alone on a MacBook Pro M2 with 24 GB, medians of 3 rounds:

| VM | `git status` | `npm ci` | `git clone` | `docker build` | `docker run` | Start | Idle memory |
|---|---:|---:|---:|---:|---:|---:|---:|
| **lodka** | **47ms** | 1.34s | 37.3s | **7.2s** | 146ms | 0.7s | **2MB** |
| [Colima](https://github.com/abiosoft/colima) | 1069ms | 2.43s | 82.1s | 7.3s | 138ms | 9.0s | 1182MB |
| [Docker Desktop](https://www.docker.com/products/docker-desktop/) | 75ms | 1.61s | 39.2s | 7.3s | 130ms | 2.0s | 1177MB |
| [OrbStack](https://orbstack.dev) | 243ms | **1.19s** | **32.9s** | 7.8s | 217ms | 0.8s | 472MB |
| [Kiri](https://github.com/libracoder/kiri) | 739ms | 2.64s | 77.9s | 7.3s | **48ms** | **0.7s** | 14MB |
| lodka against the best other | 1.6× faster | 13% slower | 13% slower | the same | 3.1× slower | the same | 7.0× less |

- The first three run in a Mac folder a container mounts: kubernetes (32 thousand files), 489 npm packages, llvm-project (195 thousand files)
- Idle memory is after 5 min with no containers, when lodka and Kiri have put the VM to sleep; with one container running, lodka takes 404 MB, Kiri 374 MB
- Live reload with FastAPI and vite in containers: Colima misses every save; lodka misses none and reloads as fast as Docker Desktop, OrbStack and Kiri, about twice as fast as OrbStack after a `git checkout`

Versions, the method and more measures: [docs/benchmarks.md](docs/benchmarks.md). How lodka works inside: [docs/how-it-works.md](docs/how-it-works.md).

## 🤝 Contributing

Pull requests are welcome, including ones made with agents: point yours at [AGENTS.md](AGENTS.md).

## 📝 License

Distributed under the [MIT License](LICENSE).
