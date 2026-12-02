Done: 2026-12-02

# The repo by the first-release checklist

lodka was released before the first-release checklist existed, and a check against it (2026-12-02) found the readme off its shape, done items still open in the roadmap and no test of the help's width. Done when the readme has the checklist's shape, the roadmap lists only what is left, and a test keeps the help within 80 columns. The repo's settings (a green `test` required on main) and its About (a description of 159 characters, 20 topics) are set outside this PR, with `gh-repo-setup.py --apply` and `gh repo edit`.

## Decisions

- The first paragraph says what the About says: Docker on an Apple silicon Mac, why it takes a VM, free and open, up in about a second, fast folders, light idle, and the three it stands in for.
- Features: four phrases in bold (the start, the home in the VM, what's hidden, light when idle), the most useful bullets first; the idle cost moves there from Usage.
- Usage: the code block and one line pointing at `lodka help`, with the Docker context, which `lodka start` also prints.
- "Speed" becomes "Compared to Docker Desktop, OrbStack and Colima": how they differ in a line, then the same table.
- "How it works" moves word for word to `docs/how-it-works.md`, linked from the comparison: the checklist keeps such a section out of the readme. The files' paths go with it. `agents.md` lists it among the docs and as the source of how lodka works inside.
- The fixed Contributing section, word for word as the siblings'.
- The roadmap keeps Rosetta, the one item not done; done items are deleted, as the checklist says.
- The help's test strips the colors' codes before measuring, as the help is colored in a terminal.

## Tasks

- [x] 1. The readme; `docs/how-it-works.md`.
- [x] 2. The roadmap.
- [x] 3. A test of the help's width.

## Checks

- `make check`, `make test`; the help's test also under a terminal, with colors.
- The readme's lines within 100 columns, the features' within one line on GitHub.

## Result

The readme opens with the About's sentence, has four bold features, a two-line Usage note, the comparison and Contributing; the roadmap has Rosetta only; `help_fits_80_columns` passes with and without colors.
