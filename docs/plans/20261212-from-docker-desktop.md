# Moving from Docker Desktop needs no hand edits

Two things break the Docker CLI for people who move to lodka from Docker Desktop, or install the
CLI with Homebrew, and every one of them fixes `~/.docker/config.json` by hand today, under Colima
and OrbStack too:

- S6: Docker Desktop leaves `"credsStore": "desktop"` (and `credHelpers` entries naming
  `desktop`) behind; without Docker Desktop its helper `docker-credential-desktop` is gone, and
  every `docker pull` fails with "executable file not found in $PATH" (docker/for-mac#3785,
  colima#52). A missing helper also made old CLIs send credentials to Docker Hub
  (CVE-2021-41092).
- S5: Homebrew's `docker` finds no `compose` or `buildx`: Homebrew puts the plugins in
  `/opt/homebrew/lib/docker/cli-plugins`, which the CLI looks in only when `cliPluginsExtraDirs`
  names it (Colima's FAQ tells users to add it; Docker Desktop and OrbStack ship their own).

`lodka start` makes lodka the current context through the CLI already; after it, it fixes these
in config.json, keeping every other key and byte as they are, and says what it changed, once.

- [ ] A credsStore or credHelpers entry naming `desktop`, whose helper isn't on the PATH, becomes
      `osxkeychain` when `docker-credential-osxkeychain` is there: Docker Desktop's helper keeps
      logins in the Mac's Keychain as internet passwords, and osxkeychain's `get` finds them by
      registry, not by label. Not checked against a real Docker Desktop: neither Mac has one.
- [ ] Without it, and for any other helper that is gone, a warning names what to install; lodka
      never drops the helper, which would put the next `docker login` in config.json as plain
      text.
- [ ] Homebrew's plugin folder is added to cliPluginsExtraDirs when compose or buildx is there
      and in none of the folders the CLI looks in; a warning names what to install when they
      aren't anywhere.
- [ ] The readme's install line installs `docker-compose`, `docker-buildx` and
      `docker-credential-helper`.
- [ ] Unit tests: keys and their order kept, other helpers untouched, a second run changes
      nothing.
- [ ] M2: a Docker config with credsStore desktop and one with Homebrew's plugins not set up,
      `lodka start` twice, `docker pull`, `docker compose version`, `docker buildx version`, a
      cache-mount build; compat S5 and S6.
