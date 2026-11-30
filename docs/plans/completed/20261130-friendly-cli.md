Done: 2026-11-30

# A friendlier command line

`lodka start` adds a `lodka` Docker context but leaves Docker on the one it had, so right after the start `docker ps` fails on `/var/run/docker.sock` until a person runs the `docker context use lodka` printed as the last line, which reads like a report, not a command. Colima switches the context itself. lodka's output is plain `lodka: …` lines, the help a block of prose, `lodka ps` an unknown command with no hint. Done when `lodka start` leaves `docker ps` working in a new shell, and the commands' output and help read at a glance, with colors in a terminal.

## Decisions

- `lodka start` makes `lodka` the current context through the Docker CLI, `docker context use lodka`, as Colima does: the CLI rewrites its own `config.json`, whose other keys (credentials, plugins) lodka doesn't know. A start of a running VM does it too. No Docker CLI: a warning with `brew install docker`. `DOCKER_HOST`, or `DOCKER_CONTEXT` naming another context, wins over the current context in that shell: a warning names it.
- `stop` and `delete` leave the context alone, as Colima's stop does: Docker's errors then name lodka's socket.
- Colors and marks (✓, !, error:) only when the stream is a terminal and `NO_COLOR` is not set (no-color.org); no dependency, ANSI codes by hand.
- `status` as aligned fields, with the uptime from the pid file's time and the current context; the share lines as the VM wrote them, the home shown as `~`.
- `codesign`'s own "replacing existing signature" line is kept out of the output, shown only when it fails.
- An unknown command that is Docker's (`ps`, `run`, `images`, …) says to run it with `docker`.

## Tasks

- [x] 1. `ui`: colors and marks; `main` prints errors through it.
- [x] 2. The context made current at start; warnings for no Docker CLI and the environment; unit tests.
- [x] 3. The output of `start`, `stop`, `status`, `delete`; the help; the unknown command's hint; unit tests.
- [x] 4. readme's Usage; a run on this Mac with a temporary Docker config.

## Checks

- `make check`, `make test`; unit tests for the environment's override, the uptime and the hint.
- A VM started from the branch with temporary XDG folders and `DOCKER_CONFIG`: `docker ps` with no context given, `status`, `stop`, `start` of a running VM, `delete`; with `DOCKER_HOST` set; with no `docker` on `PATH`; output to a pipe has no escape codes; `NO_COLOR=1`.

## Result

On this Mac (M5) with temporary XDG folders and `DOCKER_CONFIG`, the guest of v0.1.0: after `lodka start`, `docker ps` and `docker run` with no context given go to the VM (`currentContext: lodka` written by the Docker CLI); a start of a running VM sets it again. `DOCKER_HOST` at another socket and `DOCKER_CONTEXT=orbstack` each get a warning naming the variable; with no `docker` on `PATH`, `brew install docker`. `status` shows the uptime, the shares with the home as `~`, Docker up, the socket, the address and whether the context is current. `stop`, the stopped `status`, `delete`'s question answered no and yes, `delete` of no VM ("No VM to delete" instead of "deleted"), `ssh` with no VM, `lodka ps -a` (run `docker ps -a`). In a pseudo-terminal: colors and marks; in a pipe and with `NO_COLOR=1`: none. codesign's line is gone from the first start.
