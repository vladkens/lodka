Done: 2026-12-18

# The terminal UI's choices kept between runs

What the person chose in the UI stays chosen on the next `lodka`: the logs' wrap (`w`) and times (`t`), and each tab's sorted column and order (`s`, `S`, a click on a header). Kept in `~/.config/lodka/ui.conf`, beside lodka.conf, as macmon keeps its choices in `~/.config`: one folder for what lodka is set to, a file of its own because the UI writes it and lodka.conf is the person's. Transient things start anew: the tab, the selection, what `/` finds, the open page and its part, the info panel (`i`), which `q` closes before it quits as it closes the help.

The file has `key = value` lines as lodka.conf, only those that differ from the defaults, so a default a new lodka changes reaches what the person never chose: `logs.wrap = true`, `logs.time = true`, `sort.images = name turned`. A missing or unreadable file is the defaults; an unknown key, a bad value or a column the tab has no more counts for nothing. It is written right after the key or click that changed a choice, whole through a rename from a file of the process's own (two UIs may write it at once), so `q`, Ctrl-C or a closed terminal all keep it; a folder that can't be written leaves the UI as it is.

## Tasks

- [x] `Choices`: parse, the file's text, load and save; tests
- [x] The App starts with the kept choices and saves a change; the logs open wrapped and timed as chosen; tests
- [x] A live check: wrap, time and sort kept across a quit, defaults without the file

## Result

The UI keeps the logs' wrap and times and each tab's order in `~/.config/lodka/ui.conf`, written as a choice is made and read at the start; the logs keep them from one container to the next too. Tried on this Mac with the config folder in a scratch folder: `t`, `w`, `s` `S` on Containers and `s` on Images were in the file at once, and after `q` and a new start the tables were sorted so and the logs opened with their times, wrapped; without the file the defaults came back and no file was made.
