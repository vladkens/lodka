Done: 2026-12-02

# A short help

`lodka help` printed 30 lines: the commands with their flags, then how Docker reaches the VM, how folders are shared with `share` examples, and lodka's files, wrapping in a narrow terminal. Vlad (2026-12-02): too much; the help should list the commands. Done when `lodka help` is the commands, a line each, fitting 80 columns, and the rest is a link away.

## Decisions

- The commands with one line each; the only flags shown are `start`'s sizes, the one way to change them. `stop --force`, `delete --force` and `ssh -- <command>` keep working, unlisted.
- Docker's context, the folders and the files go: the readme has them (Usage, Folders, How it works), `lodka.conf` says how to write `share` in its own comments, and `lodka start` and `lodka status` show the context and the folders. The help's last line is the readme's link.
- No man page and no long-help flag: one more place to keep in step with the readme, for what the readme already says.

## Tasks

- [x] 1. The help: the commands and the link.

## Checks

- `make check`, `make test`.
- `lodka help` in a terminal (colors) and in a pipe: 13 lines, the widest 68 columns.

## Result

`lodka help`, `lodka --help` and a bare `lodka` print the version line, the usage, six commands and the readme's link: 13 lines, the widest 68 columns.
