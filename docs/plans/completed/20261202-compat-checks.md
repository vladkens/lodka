Done: 2026-12-02

# Compatibility checks from other VMs' bug reports

A port published as `-p 127.0.0.1:5432:5432` never reached the Mac (#18): a bug at the seam between the Mac and the VM, which no unit test sees and which Docker VMs before lodka had too. Their issue trackers hold years of such reports. Done when the reports that can apply to lodka are a script that starts lodka in folders of its own, runs each as a case and prints a verdict per case, and a run on the test Mac says which are lodka's bugs, which features it lacks and which pass.

## Decisions

- The cases are what users of Colima, Lima, OrbStack, Docker for Mac, Podman and Rancher Desktop reported most, at the seam: ports, the network, DNS, the engine's settings, folders, Docker's socket, time, the disk, memory, the VM's life, builds and the guest's kernel. Docker's own flags aren't fuzzed: dockerd in the guest is Docker's, unchanged.
- A verdict per case: pass, fail (lodka's bug), missing (a feature the other VMs have), design (lodka's own choice, unlike Docker Desktop), error (the case couldn't run), skip (not on this Mac), manual (needs a person or hardware: a VPN, sleep, a proxy, a second VM). A case says which of fail, missing or design its failure means.
- `scripts/compat.py`, in `scripts/bench.py`'s manner: one VM at a time, lodka's and Docker's folders under `/private/tmp`, images from mirror.gcr.io, Mac-side files in `~/lodka-compat.noindex`, everything removed at the end. `lodka start` gets a Terminal's 256 descriptors, so a VM process that doesn't raise its own shows it. A start refused because the stopped VM still holds its disk is retried and counted.
- The cases that stop the VM (settings that should survive, restart policies, stop timeouts, binfmt, `share = none`, a killed VM) run after the others, and the full disk in a VM with a disk of its own, last.
- No fixes here: the bugs found are their own PRs.

## Tasks

- [x] 1. The script: the cases, the verdicts, `run` and `list`.
- [ ] 2. A run on M2 against main; the verdicts with their evidence.

## Checks

- `make check`, `make test`; ruff on the script.
- `scripts/compat.py list`; `scripts/compat.py run --json …` on M2.

## Result
