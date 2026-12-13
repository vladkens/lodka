Done: 2026-12-12

# Moving from Docker Desktop needs no hand edits

Two things break the Docker CLI for people who move to lodka from Docker Desktop, or install the CLI with Homebrew, and they fix `~/.docker/config.json` by hand today, under Colima and OrbStack too. S6: Docker Desktop leaves `"credsStore": "desktop"` (and `credHelpers` entries naming `desktop`) behind; without Docker Desktop its helper `docker-credential-desktop` is gone, and every `docker pull` fails with "executable file not found in $PATH" (docker/for-mac#3785, colima#52); a missing helper also made old CLIs send credentials to Docker Hub (CVE-2021-41092). S5: Homebrew's `docker` finds no `compose` or `buildx`: Homebrew puts the plugins in `/opt/homebrew/lib/docker/cli-plugins`, which the CLI looks in only when `cliPluginsExtraDirs` names it (Colima's FAQ tells users to add it; Docker Desktop and OrbStack ship their own). Done when `lodka start` fixes both or says what to install, says what it changed once, and leaves config.json's other settings as they were.

## Decisions

- `lodka start` fixes config.json right after it makes `lodka` the current context, at a fresh start, a wake and when the VM runs already: the folder is the CLI's (`DOCKER_CONFIG` or `~/.docker`), the one the context went into. No Docker CLI, no fix.
- A credsStore or credHelpers entry naming `desktop`, whose helper isn't on the PATH, becomes `osxkeychain` when `docker-credential-osxkeychain` is there: Docker Desktop's helper keeps logins in the Mac's Keychain, and osxkeychain's `get` looks a login up by the registry's address, not by who stored it. Without it, a warning names `brew install docker-credential-helper`; any other helper that is gone gets a warning naming it. lodka never drops the helper, which would put the next `docker login` in config.json as plain text.
- Homebrew's plugin folder (`$HOMEBREW_PREFIX`, else `/opt/homebrew`) is added to cliPluginsExtraDirs when compose or buildx is there and in none of the folders the CLI looks in (cliPluginsExtraDirs, the config folder's `cli-plugins`, the CLI's system folders); a warning names `brew install docker-compose docker-buildx` when they aren't anywhere.
- config.json is read and written with serde_json, not lodka's own JSON code (the person's choice, 2026-12-13): written only when something changed, as the Docker CLI writes it (a tab a level, no newline at the end), its keys in serde_json's order; keeping the rest byte for byte was worth nothing, as `docker context use`, run by `lodka start` just before, rewrites the file in the CLI's own format and order and drops keys it doesn't know. Of a duplicated key the last counts, as Go's decoder reads it. The file is written through a rename past a link, with its mode, the temp file the owner's only until then. A file that isn't JSON is left as it is, with a warning.
- The readme's install line installs `docker-compose` and `docker-buildx` with `docker`; `docker-credential-helper` is named only in the warning, to those Docker Desktop left its helper to.

## Tasks

- [x] 1. config.json read and written with serde_json (it was `lodka_proto::json`'s slices until the person chose a library, 2026-12-13).
- [x] 2. The fix in `docker_config.rs`, called from `point_docker`; the readme; unit tests: other keys and helpers kept, the CLI's tabs, a second run changes nothing.
- [x] 3. On M2: the checks below, with v0.4.0 and with the branch.

## Checks

- `make check`, `make test`.
- On M2, folders and `DOCKER_CONFIG`s under `/private/tmp`, Homebrew's `docker` with its plugins, no credential helper on the PATH: compat S5's steps with a fresh `DOCKER_CONFIG`; S6's with `{"credsStore": "desktop"}`; one with credsStore and credHelpers `desktop` and osxkeychain on the PATH; `lodka start` twice each, `docker pull`, `docker run`, `lodka ssh`, `lodka stop`.

## Result

On M2 (macOS 27.2.1, Homebrew's docker 29.8.0, compose 5.5.1, buildx 0.37.0), 2 CPUs and 4 GiB, folders under `/private/tmp`. v0.4.0: with a fresh `DOCKER_CONFIG`, `docker compose version` and `docker buildx version` are unknown commands after `lodka start`, and a cache-mount build fails with "the buildx component is missing"; with credsStore `desktop`, `docker pull` fails with `docker-credential-desktop: executable file not found`, osxkeychain on the PATH or not, and `lodka start` says nothing.

The branch on serde_json, with main's guest (ff69b36), the last run on its final commit: `lodka start` adds Homebrew's folder to cliPluginsExtraDirs and says so; compose, buildx and the cache-mount build work. With credsStore `desktop` and no helper, it warns with the `brew install` and leaves the helper; the pull still fails, as said. With osxkeychain from docker-credential-helpers 0.9.13 on the PATH, credsStore and credHelpers' `gcr.io` become `osxkeychain`, `auths` kept, the file in tabs and still 0600, and `docker pull` works. A second `lodka start` leaves each file byte for byte the same and says nothing. What lodka reads is the CLI's own file: when `docker context use` changes the current context, the CLI writes config.json again in its own order and tabs, drops keys it doesn't know, and replaces a file that isn't JSON ("WARNING: Error parsing config file"), so lodka's own byte-for-byte edits kept nothing the CLI hadn't already rewritten. `docker run`, `lodka ssh` and `lodka stop` work. compat S5 and S6 pass with the branch and fail with v0.4.0, their steps run by hand.

pr-gate found that the temp file was readable by others until its mode was set, that a missing config.json with nothing to fix became `{}`, that a missing CLI also hid the `DOCKER_HOST` warning, that the first of a duplicated key was changed where Docker reads the last, and that two starts at once shared one temp file; each is fixed. Not checked: a Mac with Docker Desktop and logins in its Keychain (neither Mac has one), so that osxkeychain finds Docker Desktop's logins is from osxkeychain's lookup by address, not a test; where it doesn't, one `docker login` stores the login again.
