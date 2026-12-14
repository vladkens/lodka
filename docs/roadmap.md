# Roadmap

The maintainer's backlog, in order: each item is done as a plan in `docs/plans/` and one PR. Agents change it only when the person asks.

- [ ] **Writes to the Mac's folders as fast as OrbStack's.** `npm ci` on a shared folder: lodka 1.44 s, OrbStack 1.23 s.
- [ ] **The Mac's system proxy**, taken by itself as on Docker Desktop and OrbStack.
- [ ] **Starting at login**, as Docker Desktop, OrbStack, Colima and Kiri can.
- [x] **Swarm, WireGuard, NFS and CIFS** in the guest's kernel (#66).
- [ ] **Speed measured again** against Docker Desktop, OrbStack, Colima and Kiri once the items above are merged, lodka beside each of them checked, and the readme's numbers from it.
- [ ] **A TUI**, once the person has settled what it shows.

Not planned: x86 Macs, Intel guests emulated, Kubernetes (kind and k3d too), a GUI, `/var/run/docker.sock` on the Mac (it needs root).
