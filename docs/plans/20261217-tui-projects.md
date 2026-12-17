# Compose projects in the terminal UI

A row above its containers on the Containers tab, as Docker Desktop and OrbStack show them: what users of a project ask for first is to start, stop, restart or delete all of it at once. A tab of its own came first and was dropped: it showed the same containers again, and a page of a project's logs together was not wanted. Sorted by another column, the list is flat, each container with its project in a column.

A project is what its containers' labels say: `com.docker.compose.project`, its folder from `…project.working_dir`, its services from `…service`, the order to start them from `…depends_on`. A project with no container left is not seen: that needs its compose file and the compose CLI.

## Tasks

- [x] A project's row above its containers while they go by project: how many of them run, their CPU and memory together; `Enter` folds them, `i` shows its folder, services and networks
- [x] Its keys on all its containers, in Compose's order: `Space` starts or stops, `r` restarts, `d` deletes them with the project's network, its volumes kept; `e` its folder in Finder, `c` copies the name
- [x] A delete, of a project or a container, can take its volumes: a second button, `With volumes`, names those no other container uses and their size
- [x] Merge Cleanup into the VM tab: its state, then what takes its disk and what can go
