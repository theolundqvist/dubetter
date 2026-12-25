# DuBetter

See where your disk space went. The **native terminal** and **local browser** use the same Rust interface, keyboard shortcuts and disk map. One binary for Linux and macOS.

[Try DuBetter in your browser](https://theolundqvist.github.io/dubetter/) with a sample disk. Changes are simulated and reset when you reload.

Hover over a ring to see a file or folder’s size and share of its parent. Open any visible folder, even several rings out, and its slice expands into the full circle as its children take on their own colors. Click the center or press `Esc` to zoom back out, even mid-animation.

![DuBetter in a browser: exploring a project and collecting a range of folders](assets/zoom.gif)

## Run it

Upgrading from DuBurst or Diskbloom? The command is now `dubetter`. Your saved selections and cleanup receipts carry over. For Homebrew, run `brew update`, then `brew migrate --formula theolundqvist/tap/duburst` (use `diskbloom` instead of `duburst` for the older formula) and `brew upgrade theolundqvist/tap/dubetter`.

With [Homebrew](https://brew.sh/):

```sh
brew install theolundqvist/tap/dubetter
```

Or build from source with a current [Rust toolchain](https://rustup.rs/):

```sh
cargo install --locked --git https://github.com/theolundqvist/dubetter.git
```

```sh
dubetter ~/Downloads            # terminal
dubetter --web ~                # open the printed URL in a browser
dubetter --older-than 90 ~/Downloads  # last edited more than 90 days ago
```

Omit the directory to explore the current folder. The first visit scans it. Reopen to use the same in-memory index, including while it’s building. A timestamp marks the start of the scan, not a guarantee that the disk is unchanged. Press `R` to refresh or start with `--fresh`. The terminal keeps the last full map visible during a refresh and refreshes on open after 15 minutes. A selection keeps its original index until you clear it and load the update.

A private worker keeps the index in memory for an hour after the last client disconnects. `dubetter index DIRECTORY` keeps it available until you stop the command. No filename database is written. A subfolder can reuse a larger index; hard links remain attributed to their first name in that index. Use `--fresh` for an independent scan of just that folder.

## For scripts and agents

```sh
dubetter status .                      # never starts a scan
dubetter inspect . --limit 20           # largest direct children
dubetter search assets . --sort modified # recursive, most recently edited first
dubetter search .zip . --older-than 30  # combine a name with an age
dubetter inspect . --fresh --offset 50  # rebuild and wait for page two
```

Each command prints one JSON object. Inspect and search wait for a finished pass; check `errors` for unreadable entries. `complete` means the pass ended, not that it was error-free. `started_at` and `modified` are Unix seconds. Folder modification times include descendants. `indexed_from` identifies the scan root. `bytes` measures allocated space. Page with `--limit` (1–500) and `--offset`; `total` counts matching entries. Sort by `size`, `name`, `modified` or `files`; prefix with `-` to reverse. Errors go to stderr as JSON with a nonzero exit code.

`--older-than DAYS` looks below the current folder for items last modified **more than** that many 24-hour days ago. A matching folder includes its contents once. Inside a folder with newer edits, older items still appear individually. The map and `matched_bytes` count only matches; `current` still describes the whole folder. `modified_before` is the exclusive cutoff in Unix seconds. During a scan, files appear first; whole folders qualify only after the scan finishes without read errors in that branch. Filtering doesn't select, remove or protect anything. Review the entire collector before deleting.

## In the terminal and browser

![Native DuBetter running in Kitty, inspecting a second-ring folder with its parent highlighted in the ranked list](assets/terminal.png)

Use the mouse or press `Tab` to move from the list onto the rings. Up and down travel around a ring; left and right move between levels. `Enter` opens the highlighted folder or shows a file’s details.

Press **`f`** in the terminal or browser to preview older files. The timeline runs from today on the left to a year or more on the right. Drag the cutoff, type a day count, use `↑` `↓` for presets or `←` `→` for one day at a time. The map, matching space and results change together. `Enter` applies the filter, `Esc` cancels the preview and `x` clears the age. You can combine it with `/` to narrow by name.

`Esc` goes up, even past the folder you launched from. Opening a parent for the first time may start a scan. Each scan folder keeps its own collector. The web server and JSON commands stay inside the folder you chose.

| Action | Keys |
| --- | --- |
| Move | `↑` `↓` or `k` `j` |
| Open / go up | `Enter` or `l` / `Esc` or `h` |
| First / last result | `gg` / `G` |
| Half page down / up | `Ctrl+D` / `Ctrl+U` |
| Full page down / up | `Ctrl+F` / `Ctrl+B` or `PageDown` / `PageUp` |
| Copy path / all collected paths | `y` / `Y` |
| Reveal in Finder or a local file manager | `o` |
| Show the containing folder inside DuBetter | `p` |
| Select a range | `v` then move, or `Shift` + `↑` `↓` |
| Cancel selection | `Esc` or `v` |
| Back / forward / scan root | `[` / `]` / `~` |
| Switch between list and rings | `Tab` |
| Show more / fewer rings | `+` / `-` |
| Cycle split, list and map | `V` |
| Toggle pixel and text graphics where supported | `t` |
| Search by name / filter by last edit | `/` / `f` |
| Sort / reverse | `s` / `r` |
| Inspect selection / current folder | `i` / `I` |
| Refresh | `R` |
| Collect / uncollect | `Backspace` |
| Review / clear the list in review (keep files) | `c` / `x` |
| Review permanent deletion / last outcome | `d` / `e` |
| Help / quit | `?` / `q` |

`o` reveals the item without opening it. This uses Finder on macOS and a desktop supporting `FileManager1` on Linux. It works on the machine running DuBetter, not across an SSH connection to a headless server. `y` uses the browser clipboard in the browser, or the local Mac clipboard, tmux paste buffer or OSC 52 in a terminal.

The browser and direct Kitty and Ghostty sessions draw high-resolution rings. During cleanup the wave breaks into colored terminal cells, then sharpens as the map settles. In tmux, Mosh and other text terminals, DuBetter fits colored fractional blocks to each cell. A taller pane gives the map more detail.

In the browser, focus the explorer first. If your browser reserves a shortcut, use the alternative keys above. `q` exits the view, not the server. Press `Ctrl+C` in the serving terminal to stop it. On a phone, tap **V View** to switch between the map and list.

## Collect and review

<img src="assets/mobile.png" alt="Mobile browser showing the dev folder and the size of paseo" width="270" align="right">

The chart and ranked list stay linked. Follow a large slice, search recursively for a name, or tap a breadcrumb to return to an earlier folder. Right-click a sector or row to toggle it in the collector.

**Backspace collects, and pressing it again uncollects.** To collect several rows, press `v` and move, or start with Shift+↑ or Shift+↓. Move back toward the first row to shrink the range. Backspace adds the highlighted rows together, or removes them if all are already collected; Esc cancels. In review, Backspace removes the highlighted items and `x` clears the list. Neither touches the files.

Collecting a folder replaces its collected children. The signed change shows how much the total changed, not how much space was freed. Reopen the same scan folder in either interface to pick up your list. Only collected paths and their file identities are saved in your private state directory.

**Delete permanently.** Press `d` or choose Delete. Review the paths and the allocated size of the items that can be removed. Press Enter or choose **Delete in 3s** to confirm. Esc cancels during the countdown.

The review opens at once, using the sizes from the last scan. DuBetter checks each item just before removing it. It keeps protected locations, other users’ files and folders, special files such as sockets, and mount points, along with the folders leading to them. One item that can’t be removed never stops the rest. Anything kept returns to the collector, and the result says what stayed and why.

**At zero, the map closes the gap and permanent deletion continues in the background.** You can keep browsing, collect and delete more, or quit. The header shows progress. A second cleanup waits for the first. The map shows the expected result, not a promise of freed space. The free-space counter uses the disk’s actual reading, which can include unrelated changes.

If cleanup stops, DuBetter shows what happened without interrupting navigation. Reopen the same folder to see any unread result. Everything in a folder when you confirm is part of the approval, even if it arrived after the scan. Files created or moved in later are kept. Review what remains in the collector before trying again.

Set `DUBETTER_REDUCE_MOTION=1` to skip terminal animations. The browser follows the system’s reduced motion preference. Neither changes the cancellation window.

### Exploring over SSH

On the remote machine, run `dubetter --web --port 8080 .`. Forward that port from your own machine:

```sh
ssh -N -L 8080:127.0.0.1:8080 user@host
```

Open the full URL printed by DuBetter locally. Keep it private: its fragment enables deletion for that server session. The server binds to IPv4 loopback only. It embeds all assets, with no external scripts, analytics or cloud account. Other processes on the same host can access scan metadata, including paths, while the server is running. Use it on trusted machines.

<br clear="right">

## Reading the numbers

- **Allocated space, not file length.** A sparse file can occupy much less than its reported length. A hard-linked file’s blocks count under the first name encountered. Sizes use decimal units.
- **A gap is not free space.** Very small entries may appear only in the list. The chart keeps their space in the parent instead of stretching the remaining wedges.
- **Folder totals and volume usage differ.** The scanner stays on the starting filesystem, does not follow symlinks inside the tree and reports read errors. The top bar covers the entire volume. A live filesystem can change during the scan.
- **Allocated does not mean reclaimable.** Other hard links, shared blocks and snapshots can keep space in use after a file is removed.

All screenshots and the demo use a synthetic directory tree scanned by DuBetter.

## Building the browser interface

The binary embeds the browser assets, so installing DuBetter does not require a WebAssembly toolchain. After changing the shared terminal code, run `rustup target add wasm32-unknown-unknown` once, then `browser/build.sh` before building the binary. The script builds two modules: the in-memory sample for GitHub Pages and the local explorer for `--web`. Only the local build communicates with the disk scanner.
