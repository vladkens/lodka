Done: 2026-12-12

# Bugs found in other Docker VMs for Mac

Three bugs reported against other Mac VMs may hit lodka too. arcbox#785 and onexay/msl#42: Hypervisor.framework maps guest memory with a 16 KiB stage-2 granule by default, and a guest with 4 KiB pages, as lodka's, sometimes reads whole pages back as zeros once macOS compresses the VM's memory under pressure (orbstack#2815 has the same symptom); `hv_vm_config_set_ipa_granule` (macOS 26) maps it at 4 KiB. Kiri#1313: Rosetta registered with binfmt_misc without `P` loses a program's argv[0], so `su -` in an amd64 container runs no login shell; lodka registers it with `CF`. Kiri#1305: an `allnoconfig` kernel without `CONFIG_CROSS_MEMORY_ATTACH` answers `process_vm_readv` and `process_vm_writev` with ENOSYS, which py-spy and other debuggers and profilers need; lodka's `guest/kernel.config` doesn't have it. Done when each is tried on M2 against v0.3.0, and those that reproduce are fixed and shown fixed there.

## Tasks

- [x] 1. IPA granule: a page checker in the guest under memory pressure on the Mac, v0.3.0's granule and 4 KiB.
- [x] 2. binfmt `P`: argv[0] in amd64 containers with `CF` and with `P`, and what else `P` changes with Rosetta.
- [x] 3. `CROSS_MEMORY_ATTACH` and what else debuggers need from the kernel.
- [x] 4. The fixes, a build of the branch from CI, the checks on M2.

## Checks

- `make check`, `make test`; the guest's unit tests in the VM.
- On M2, v0.3.0 and the branch's build: the checks of each bug; `docker run`, `lodka ssh`, `lodka stop` clean.

## Result

On M2 (macOS 27.2.1, 24 GiB), 0.3.0 against the branch's build from CI:

- binfmt `P`: reproduced. Under Rosetta without `P`, an amd64 program gets its own path as argv[0]: `su -` and `runuser -l` start no login shell and skip `.profile`, `exec -a` names are lost, and busybox runs no applet called by `exec -a`. With `PCF` all of these match arm64; `/proc/PID/exe` stays Rosetta, as before, and a setuid program still gets its file's owner.
- `CROSS_MEMORY_ATTACH`: reproduced. `process_vm_readv` and `process_vm_writev` answered ENOSYS in a container with Docker's default seccomp profile; with it they work. `py-spy dump` and gdb (attach, watchpoints, `gcore`) and strace worked on both: they fall back to `/proc/PID/mem` and ptrace.
- IPA granule: not reproduced, so lodka keeps Hypervisor.framework's default, 16 KiB (`HV_IPA_GRANULE_16KB`). Three runs of a page checker in a VM of 8 CPUs and 10 GiB, 7 minutes each, while the Mac took 6, 8 and 6 GiB in turn: the VM had up to 4.4 GB compressed and the Mac 7.3 GB in swap, and 165 million page checks a run found no page zeroed, stale or foreign.

`docker run`, `lodka ssh` and `lodka stop` work on the branch's build.
