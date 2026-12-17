# Compose projects in the terminal UI

A tab of their own, as the owner agreed after the research of how Docker Desktop, OrbStack, Podman Desktop, Rancher Desktop, Portainer, Dockge, lazydocker and dry show them: all group projects, and the first thing their users ask for is to start, stop or restart a whole project at once, then its logs together. The flat list of containers stays as it is: lazydocker's users complained when a project view took its place.

A project is what its containers' labels say: `com.docker.compose.project`, its folder from `…project.working_dir`, its services from `…service`, the order to start them from `…depends_on`. A project with no container left is not seen: that needs its compose file and the compose CLI.

## Tasks

- [x] The tab, first, above Containers, which the UI still opens on: a project a row with how many of its containers run, their CPU and memory together, its services and folder; sorted by name, CPU or memory
- [x] Its keys on all its containers, in Compose's order: `Space` starts or stops, `r` restarts, `d` deletes them with the project's network, its volumes kept; `e` its folder in Finder, `c` copies the name
- [x] A delete, of a project or a container, can take its volumes: a second button, `With volumes`, names those no other container uses and their size
- [x] Merge Cleanup into the VM tab: its state, then what takes its disk and what can go
- [x] Enter opens the project's page as a container's: the logs of all its services together, by time, a line each with its service, and its containers, Enter on one opening its page and Esc coming back
- [ ] From a container's page to its project's containers, once the filter is there
