Done: 2026-12-15

# Swarm, WireGuard, NFS and SMB in the guest's kernel

The roadmap's item: in the guest's kernel, Swarm's routing mesh (IPVS), WireGuard, NFS and CIFS volumes. The full compat run on 2026-12-15 has them `missing`: G2 (a swarm service's published port answers 000, no IPVS), G3 (`ip link add wg0 type wireguard`: not supported), G4 (no nfs, nfs4, cifs or smb3 in `/proc/filesystems`). OrbStack has Swarm and IPVS since 0.8.0 and NFS and SMB shares (fixed freezes on them in 2.2.2); Docker Desktop has NFS, which hangs on files over about 200 KB (docker/for-mac#6544); Colima's Ubuntu kernel has them, but its swarm ports don't reach the Mac (abiosoft/colima#135); Kiri has no Swarm (libracoder/kiri#603). G1 (kube-proxy's statistic match, nft numgen) stays out: no Kubernetes, the person's word. Done when G2, G3 and G4 pass on M2, each works for real (a swarm service on the Mac's published port, a WireGuard tunnel between two containers, NFS v3, v4 and SMB3 volumes from servers in containers of the same VM), and what it costs (the kernel's size, the VM's start, its idle memory, `docker run`) is measured against main.

## Decisions (the agent's)

- IPVS with TCP, UDP, round robin and its conntrack, and the `-m ipvs` match: what dockerd's swarm mode uses (round robin only; it writes `net/ipv4/vs/conntrack` in the ingress sandbox and SNATs by `-m ipvs`). No IPv6, SCTP or other schedulers.
- NFS 3 and 4.0 to 4.2: dockerd passes the options to mount(2), where `nfsvers=4` is 4.0 and only `4.1` or `4.2` asks for more (no mount.nfs to negotiate); Azure Files speaks only 4.1. 4.1 and 4.2 cost 130 KB of the kernel.
- NFS 3 needs `nolock`: without it the kernel's lockd registers with a local rpcbind and the mount fails with `connection refused` (lockd's versions aren't `vs_rpcb_optnl`). An rpcbind and rpc.statd in the guest would lift that, at the cost of two daemons and port 111 forwarded to the Mac: left for the person.
- SMB 2.1 and later, no SMB1 (`CIFS_ALLOW_INSECURE_LEGACY` off). File names in UTF-8 by default (`NLS_DEFAULT`), as Debian and Ubuntu: with the kernel's default iso8859-1, which LinuxKit keeps, a name outside Latin-1 would come out as `?`.
- The generic AES: SMB3 signing and encryption, which are off unless the server asks, run without the ARMv8 crypto extensions.
- compat's G4 still checks the file systems only: a real mount needs an NFS server image built in the VM.

## Tasks

- [x] 1. The options each needs, resolved with `make allnoconfig` on the kernel's sources.
- [x] 2. `guest/kernel.config`; the guest built by CI.
- [x] 3. On M2: compat G2, G3 and G4; the real checks; `docker run`, `lodka ssh`, `lodka stop`.
- [x] 4. The cost against main on M2: the kernel's size, the start, idle memory, `docker run`.
- [x] 5. The readme.

## Checks

- `make check`, `make test`; CI's kernel build (it fails on an option not applied).
- On M2 with the branch's guest: `uv run --script scripts/compat.py run --cases G2,G3,G4`; a swarm service on the Mac's `localhost`; two containers pinging over WireGuard; `docker volume create --driver local --opt type=nfs` (v3 and v4) and `--opt type=cifs`, each mounted in a container, read and written; the start, idle memory and `docker run` against main's kernel, several runs, medians.

## Result

Checked on M2 (macOS 27.2.1) with the branch's build from CI (lodka, kernel and root from run 49419527371). compat G2, G3 and G4 pass. A swarm service of two tasks on a published port answers on the Mac's `localhost`, 4 and 4 of 8 connections to each task, and from a container at the VM's address; another's virtual IP on an attachable overlay, 4 and 4 of 8; after `lodka stop` and `lodka start`, with the guest's address changed, a plain `docker swarm init`'s service answers again in 7 s. Two containers on a bridge make a WireGuard tunnel and ping each other over it. From NFS Ganesha 6.5 and Samba in containers of the same VM, volumes made by `docker volume create --driver local`: NFS 3 with `nolock`, 4 (4.0), 4.1 and 4.2, SMB 3.1.1, each written and read in one container, a 64 MB file's checksum the same in another, a POSIX lock taken; an SMB file name in UTF-8 (`café-日本.txt`) the same on the server. NFS 3 without `nolock` fails with `input/output error`, the guest's kernel saying `svc: failed to register lockdv1 RPC service`.

What it costs, main's kernel (v0.4.0's, the same inputs) against the branch's, the same lodka and root, 2 CPUs and 4 GiB, 5 rounds each, medians: the kernel 10.79 → 12.45 MB (4.71 → 5.47 MB gzipped): NFS 0.71 MB of it (4.1 and 4.2 0.13), SMB 0.59, IPVS 0.07, WireGuard 0.06. The start 549 → 503 ms (spread 480 to 712), `lodka _vm`'s footprint after 2 min 309.8 → 309.7 MB (spread 304 to 313), `docker run --rm alpine true` 138 → 139 ms, the stop 1.47 → 1.48 s; in the guest 2 MiB less RAM (the kernel) and 1 MiB more slab. Worth it: nothing measurable but the download, 0.8 MB of 74.
