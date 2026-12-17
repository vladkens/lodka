# Compose projects in the terminal UI

What users of a project ask for first is to start, stop, restart or delete all of it at once: `a` on a container asks what to do to all of its project. The list of containers stays flat, by name, the project a column; `/` finds one project's containers as it finds anything else. A tab of projects, rows of projects above their containers and a filter of its own for a project came first and were dropped: they showed the same containers again, and the logs of a project together were not wanted.

A project is what its containers' labels say: `com.docker.compose.project`, its folder from `…project.working_dir`, its services from `…service`, the order to start them from `…depends_on`. A project with no container left is not seen: that needs its compose file and the compose CLI.

## Tasks

- [x] `/` finds rows as it is typed: containers by name, project or image, images and volumes by name; `Enter` keeps it, `Esc` shows all
- [x] The name first on the Containers tab and its order; the project gives way first on a narrow screen
- [x] `a` on a container: a window to start or stop, restart or delete all of its project, in Compose's order; Delete asks again, with the project's network
- [x] A delete, of a project or a container, can take its volumes: a second button, `With volumes`, names those no other container uses and their size
- [x] Merge Cleanup into the VM tab: its state, then what takes its disk and what can go
- [x] A line over each list: its sums, and what `/` finds in their place, so the rows never move
- [x] The line starts with `/ search`, the sums on its right; what runs takes on the bottom line
