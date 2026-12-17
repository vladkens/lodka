Done: 2026-12-18

# Image layers in the terminal UI

What an image is made of: the steps Docker keeps in its history (`GET /images/{name}/history`), each with its size, and what its inspect says. Docker Desktop's new image page and OrbStack show no layers; dive and lazydocker do, and their users ask to sort by size, to read a long step whole and to copy it. Of the three mockups the person picked a page for an image like the container's: numbered parts, the long step in the logs' view.

A step as Docker keeps it carries noise: `/bin/sh -c`, `# buildkit`, `|N ARG=…`, the classic builder's `#(nop)`, Go's `map[…]` and a health check's empty fields. BuildKit keeps where a Dockerfile broke a step's lines as runs of spaces, the next line's indent plus one, so the step reads again as it was written.

## Tasks

- [x] Enter on the Images tab opens the image's page: `1 Layers  2 Env  3 Info`, the image and its size on the top line, as the container page; Esc or q goes back with the selection kept
- [x] Layers: a step a row, oldest first as built; the age where a build starts, the size or a dash, the step without its noise cut to the screen; `s` sorts by size, `S` turns the order; `c` copies the step
- [x] Enter on a step shows it in the logs' view, its lines as its Dockerfile broke them: `w` wraps, lines are selected and copied as in the logs, Esc goes back to the layers
- [x] Env as the container's; Info: who uses it, tags, command, working dir, user, ports, volumes, health check, platform, created, labels, id
- [x] The Images help says what Enter does; the readme's line on the UI names layers
- [x] Tests: a step's cleaning and lines, the ages, the orders, the page opened and closed; live on this Mac's images

## Result

Enter on an image opens its page, as a container's: `1 Layers  2 Env  3 Info`, the image and its size on top. Layers lists the steps oldest first with the age where a build starts, the size or a dash and the step as its Dockerfile wrote it; `s` orders by size, `S` turns it, `c` copies a step. Enter shows a step whole in the logs' view, its lines where the Dockerfile broke them. Info names who uses the image, its command, ports, health check, platform and labels. Live, on this Mac's images, BuildKit also wrote an EXPOSE as `[8080/tcp]`. The Engine API lodka asks (1.44) says nothing of where an image was pulled from, so Info doesn't either.
