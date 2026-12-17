Done: 2026-12-17

# Compose projects in the terminal UI

What users of a project ask for first is to start, stop, restart or delete all of it at once, and to see what it is made of: its containers, volumes and networks. A project's containers can have any names (`container_name`), so a flat, sorted list of containers cannot show a project together: projects have a tab of their own, and a page each. The list of containers stays flat, by name, the project a column. A tab of projects, rows of projects above their containers and a filter of its own for a project came first and were dropped: they showed the same containers again, and the logs of a project together were not wanted.

A project is what its containers' labels say: `com.docker.compose.project`, its folder from `…project.working_dir`, its services from `…service`, the order to start them from `…depends_on`. A project with no container left is not seen: that needs its compose file and the compose CLI.

## Tasks

- [x] `/` finds rows as it is typed: containers by name, project or image, images and volumes by name; `Enter` keeps it, `Esc` shows all
- [x] The name first on the Containers tab and its order; the project gives way first on a narrow screen
- [x] ~~`a` on a container: a window to start or stop, restart or delete all of its project, in Compose's order; Delete asks again, with the project's network~~: the Projects tab does it
- [x] A delete, of a project or a container, can take its volumes: a second button, `With volumes`, names those no other container uses and their size
- [x] Merge Cleanup into the VM tab: its state, then what takes its disk and what can go
- [x] A line over each list: its sums, and what `/` finds in their place, so the rows never move
- [x] The line starts with `/ search`, the sums on its right; what runs takes on the bottom line
- [x] A Projects tab: a project a row; space, r and d act on all its containers; Enter opens its page: its containers, volumes and networks
- [x] No folder in the project's row or page: a long path that says little; its volumes and networks are rows of the page

## Result

Projects have a tab of their own: a row each with how many of its containers run, what they take and its volumes' size. Space, `r` and `d` act on all its containers in Compose's order, the delete with its network and, on its second button, the volumes no other container uses. Enter opens a project's page: its containers in the order they start, as the Containers tab shows them, then its volumes and networks, rows of the same list with their own keys. Every list has a line on top, `/ search` and its sums, where `/` types what it finds without moving the rows; the bottom line has what the running containers take. Cleanup is a part of the VM tab. A project's folder is not shown, only opened with `e`: its path says little.
