# Compose projects in the terminal UI

What users of a project ask for first is to start, stop, restart or delete all of it at once. The list of containers stays flat, each with its project in a column: `p` shows one project's alone, `a` asks what to do to all of it. A tab of its own and rows of projects above their containers came first and were dropped: they showed the same containers again, and the logs of a project together were not wanted.

A project is what its containers' labels say: `com.docker.compose.project`, its folder from `…project.working_dir`, its services from `…service`, the order to start them from `…depends_on`. A project with no container left is not seen: that needs its compose file and the compose CLI.

## Tasks

- [x] `p` on a container: its project's containers alone, the project named on the top line; `Esc` or `p` all again
- [x] `a` on a container: a window to start or stop, restart or delete all of its project, in Compose's order; Delete asks again, with the project's network
- [x] A delete, of a project or a container, can take its volumes: a second button, `With volumes`, names those no other container uses and their size
- [x] Merge Cleanup into the VM tab: its state, then what takes its disk and what can go
