Done: 2026-12-12

# /var/run/docker.sock and the SSH agent

`scripts/compat.py` reports two features missing on main bd20ce6 (v0.4.0). S1: tools that read no Docker context and expect `/var/run/docker.sock` on the Mac (IntelliJ's default, Testcontainers' fallback, older SDKs) find nothing: lodka's socket is `~/.local/state/lodka/docker.sock`, which only the `lodka` context names. S8: containers can't use the Mac's SSH agent: `/run/host-services/ssh-auth.sock`, which Docker Desktop, OrbStack and Colima's `--ssh-agent` give, isn't in the VM, and a container that mounts it gets a folder Docker made there. Done when, on this Mac, a container that mounts the agent's socket lists the agent's keys with `ssh-add -l`, across the agent going away and coming back and across a sleep and a wake; `/var/run/docker.sock` can lead to lodka's socket at each boot, set up with one command that asks for the password; and S2 still passes.

## Decisions

- S1: `lodka link`, run by the person, never as root, makes `/var/run/docker.sock` a link to lodka's socket: at once, and at each boot by a LaunchDaemon, `/Library/LaunchDaemons/me.vladkens.lodka.docker-sock.plist`, as macOS empties /var/run as it boots. It runs sudo, which asks for the password, after printing the two commands it runs: `install` of the daemon's file (root's, 644, as launchd wants it) and `ln -sfh` of the link. The daemon runs only Apple's `/bin/ln -sh` once at boot and exits: no lodka code runs as root (a binary the user can write, in Homebrew's prefix), nothing stays running. `lodka unlink` removes the daemon and the link if it is lodka's. Opt-in, as Kiri's `kiri setup --docker-socket` and Colima's docs: `lodka start` stays a command that never asks for a password, in a script too.
- The link leads to the socket in lodka's state folder, there while the VM runs, asleep too, which wakes it; with lodka stopped it leads nowhere and tools get "Cannot connect to the Docker daemon", as with Docker Desktop's link when it quits. The readme says so.
- Other VMs: at boot the daemon makes the link only where nothing is, no file and no link, dangling or not (`ln -sh` without `-f`), so a link another VM's helper made first stays, as Kiri's does. `lodka link` is the person's choice, so it replaces what is there, after saying what that was. When the daemon is installed and the link leads elsewhere (another VM took it, or it was set up for another state folder), `lodka start` warns and `lodka status` shows it in yellow, with `lodka link` as the fix. `lodka status` has a `link` line while the VM runs.
- Rejected for S1:
  - A privileged helper that stays (OrbStack, Docker Desktop's `com.docker.socket`): root all along; lodka runs without root (the low ports' plan).
  - Asking for the password at `lodka start` (Rancher Desktop's administrative access, OrbStack's first launch): a terminal tool's start would stop for a password, or fail in a script.
  - Docs only, `sudo ln -sf …` (Colima): gone at the next boot.
  - The daemon as `/bin/sh -c` with a test (Kiri's first one, which Login Items showed as `sh` from an unknown developer): `ln -sh` does the test itself, with no shell.
  - Pointing the link at a user-owned link that each `lodka start` re-points: a second state folder (compat.py's, a dev build's) would take the person's `/var/run/docker.sock` without asking.
- S8: the guest makes `/run/host-services/ssh-auth.sock` at boot, before dockerd, so a container dockerd restarts at boot that mounts it finds the socket, not a folder Docker makes. Mode 0777 in a folder of root's: any user of a container that mounts it can use it, root or not (a devcontainer's `vscode`), as Kiri's. A container gets it only by mounting it, as on Docker Desktop: `-v /run/host-services/ssh-auth.sock:/run/host-services/ssh-auth.sock -e SSH_AUTH_SOCK=/run/host-services/ssh-auth.sock`.
- Each connection to it is a vsock connection to the Mac (port 1027), where lodka connects to the agent anew: an agent that went away and came back at its path (launchd starts its own on demand, 1Password's keeps its path) answers again with no restart. While no agent answers, the container's connection closes; lodka.log says why once, until it changes.
- Which agent: the `SSH_AUTH_SOCK` of the shell that ran `lodka start`, as Colima's and Lima's `--ssh-agent`: it is the person's choice, 1Password's or Secretive's set in the shell's profile, where Docker Desktop, started by launchd, takes launchd's and ignores the shell's (docker/for-mac#4242, #6541). `lodka start` saves it in the state folder (`agent`), and the VM reads it at each connection: it holds across a sleep, a wake and a reboot, and `lodka start` again while the VM runs gives the VM that shell's agent, so an agent gone for good (an SSH session to the Mac closed, a terminal tab's agent link gone) needs no restart of the VM or its containers. None, or a relative path: no agent, and `lodka status` says so; status shows the agent's path, yellow when nothing is there.
- Rejected for S8:
  - launchd's agent, `launchctl getenv SSH_AUTH_SOCK` (Docker Desktop): ignores an agent set in the shell, Docker Desktop's most reported agent issue.
  - launchd's as a fallback when the shell's doesn't answer (Kiri tries a list): a different agent, with other keys, would answer without a word.
  - `IdentityAgent` from `~/.ssh/config` (OrbStack, as DDEV's PR 8861 reads it): it is per host, not one agent.
  - The agent in `lodka ssh` sessions: not asked for; `lodka ssh` keeps `AddKeysToAgent=no` and forwards no agent.
- compat.py: its VM gets a throwaway agent with a throwaway key, never the runner's; S8 lists it with `ssh-add -l` in a container that mounts the socket. S1 passes when the link leads to the run's own socket and skips when lodka's daemon is set up for another state folder, which takes the password to change.

## Tasks

- [x] 1. The guest: the agent's socket before dockerd, each connection to the Mac over vsock.
- [x] 2. The Mac: the agent `lodka start` saw, saved; a connection to it for each of the guest's; `lodka status`; unit tests.
- [x] 3. `lodka link` and `lodka unlink`, the daemon's file, `lodka start`'s warning, `lodka status`; unit tests of the file as launchd reads it and of both `ln` commands in a folder of the test's own.
- [x] 4. readme, how-it-works, `lodka help`; compat.py's S1 and S8.
- [x] 5. On this Mac, main's build and then the branch's: the checks below.

## Checks

- `make check`, `make test`; the guest's unit tests in the VM.
- On this Mac (an M5, the test Mac M2 being off), with folders under `/private/tmp/lodka-mac-sockets` and a throwaway agent and key, main's build and the branch's: S1, S2 and S8's steps by hand (compat.py refuses to run beside the person's own VM); `ssh-add -l` from a container that mounts the agent, as root and as a user; the agent killed (the container's error), then started again at its path, then at another path with `lodka start` again; `docker run`, `lodka ssh`, `lodka stop`; a sleep and a wake, then the agent again.
- `lodka link` and `lodka unlink` can't run here (no password): their commands run in a folder of the tests' own (unit tests), the daemon's file through `plutil`; `/var/run/docker.sock` stays absent. The person's check with their password: in the PR.

## Result

On this Mac (an Apple M5, macOS 27.2), folders under `/private/tmp/lodka-mac-sockets` and a throwaway agent and key; the person's lodka 0.2.0 VM and other branches' dev VMs ran alongside. Main bd20ce6 (v0.4.0): no `/var/run/docker.sock`; no `/run/host-services/ssh-auth.sock` in the VM, so a container that mounts it gets a folder Docker made and `ssh-add -l` says "Error connecting to agent: Connection refused"; S2 passes.

The branch: a container that mounts the socket lists the throwaway key with `ssh-add -l`, as root and as uid 1000, and the agent signs for it (`ssh-keygen -Y sign`); one without the mount has no `/run/host-services`. 100 `ssh-add -l` in a container take 0.12 s. With the agent killed, a running container's `ssh-add -l` says "error fetching identities: communication with agent failed" and lodka.log says why once; the agent started again at its path, the same container lists the key. `lodka start` from a shell with another agent, while the VM runs, gives that running container the other agent's key, and from one with none, none. Asleep, `docker run` with the mount woke the VM and listed the key in 0.38 s; a `--restart always` container that mounts the socket lists the key after `lodka stop` and `lodka start`. compat.py's updated S8 and S2 pass through its own code; S1 reports missing, as nothing could be installed here. `docker run`, `lodka ssh` (no agent in it) and `lodka stop` (1.3–1.4 s) work. The guest's 20 unit tests pass in the VM.

`lodka link` and `lodka unlink` ran with a stand-in `sudo` that only printed: the commands shown first, a failing sudo stops it, the temporary file goes. The daemon's file passes `plutil -lint`; both `ln` commands are unit tests in a folder of the tests' own. `/var/run/docker.sock` and the LaunchDaemon stayed absent. Not checked: `lodka link` with the password, and the link back after a reboot.
