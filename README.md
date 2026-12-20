# gloomymanager

A small, fast TUI file manager for Linux, written in Rust.

![gloomymanager showing the parent folder, the current folder and a preview](docs/screenshot.png)

- Three panes (parent, current folder, preview) that adapt to the terminal width
- Image previews (Sixel or block characters), decoded in a sandbox
- Recursive file name search, and path completion to jump anywhere
- Never overwrites existing files; deleted files go to the desktop trash and can be restored
- Works well with network drives: slow servers don't freeze listing, completion or copying
- Light on resources: about 3–4 MB of memory in an ordinary folder, and memory used for huge folders or searches is given back afterwards

## Install

Requires a recent stable [Rust](https://rustup.rs/) toolchain (1.88 or later).

```sh
cargo install --git https://github.com/gloomydog/gloomymanager
gloomymanager [PATH]
```

Press `?` for the full list of keys.

Optional programs:

| Program | Used for |
|---|---|
| [`chafa`](https://hpjansson.org/chafa/) | image previews |
| [`bubblewrap`](https://github.com/containers/bubblewrap) (`bwrap`) | sandboxing the image decoder (recommended) |
| `xdg-utils` | opening files in their default application |
| `cifs-utils` | connecting to SMB shares |

## Keys

| Key | Action |
|---|---|
| `j` `k` / arrows, `g` `G`, `Ctrl-d` `Ctrl-u` | move the cursor |
| `h` / `l`, `Enter` | parent folder / open |
| `Space`, `v` | select / invert the selection |
| `y` `x` `p` | copy, cut, paste |
| `d`, `u` | move to trash, undo |
| `D` | delete permanently (asks first) |
| `r`, `a` | rename, create (end the name with `/` for a folder) |
| `m`, or `→` on a file | action menu (Open / Move to / Copy to / Remove) |
| `/` | filter this folder, or go to a path |
| `f` | find in subfolders |
| `b`, `~` | places, home |
| `s`, `S`, `.` | sort menu, reverse, show hidden files |
| `e`, `o`, `!` | editor, default application, shell |
| `Ctrl-c`, `R`, `q` | cancel the running operation, reload, quit |

**Go to a path.** Type a path such as `~/Downloads` or `/mnt` after `/`. `Tab` completes it; with several candidates, `Tab` / `Shift-Tab` cycles through them and `→` continues inside the chosen folder.

**Find.** `f` looks for names containing every word you type, in any order. Hidden files are included while they are shown (`.`). Other mounted drives below the starting folder are not searched, and a search stops after 500,000 items.

**Move and copy from the menu.** Browse to the destination, then press `Enter` to confirm.

## Change the shell's directory on exit

Add this to `~/.bashrc` or `~/.zshrc`, then start it with `f`:

```sh
f() {
    local t d
    t=$(mktemp) || return
    gloomymanager --cwd-file "$t" "$@"
    d=$(cat "$t"); rm -f "$t"
    [ -n "$d" ] && cd -- "$d"
}
```

## Configuration

Both files are optional and live in `~/.config/gloomymanager/` (or under `$XDG_CONFIG_HOME`).

### `places`

One `name = path` per line, shown in the `b` menu. The menu can also add the current folder or open this file.

```
Home = ~
nas = /mnt/nas
```

### `open`

Which application opens which extension, as `extensions... = gui|tui command`. Use `tui` for programs that run in the terminal and `gui` for those with their own window. The file is added to the end of the command; write `{dir}` to pass its folder instead.

```
pdf epub = gui zathura
mp3 flac = tui mpv --no-video
jpg png = gui imv {dir}
```

For anything not listed, text files open in `$VISUAL` / `$EDITOR` (or the first of nvim, vim, vi and nano that is installed), and HTML and everything else open with `xdg-open`.

### Image previews

Sixel support is detected automatically. Set `FM_IMAGES=sixel` or `FM_IMAGES=symbols` to force a mode.

## SMB shares (NAS)

Shares are mounted by the system. This script adds one to `/etc/fstab` (keeping a backup) so that it is mounted on first access. It needs systemd and `cifs-utils`. Run it again to change the user name or password.

```sh
sudo sh contrib/setup-cifs.sh //server/share /mnt/nas
```

The password is stored in `/etc/cifs-<name>.cred`, readable only by root.

## How it handles your files

- Copying, moving and renaming never overwrite. When pasting, a name that is already taken gets a suffix such as `_1`.
- Copies are written under a temporary name and renamed when complete. A failed or cancelled copy is cleaned up.
- When moving between drives, originals are removed only after everything has been copied, and files that changed in the meantime are kept.
- The trash follows the FreeDesktop.org specification (`~/.local/share/Trash`), so other applications can restore from it too.
- On network drives (CIFS, NFS, sshfs, rclone) there is no trash: `d` deletes permanently after asking. Automatic refresh is off there; press `R`.
- Folders that contain a mount point cannot be moved or deleted, so the contents of a mounted drive are not erased by accident.
- Permissions and modification times are kept when copying. Extended attributes, ACLs and ownership are not.

## Security

- Images are decoded by `chafa` inside `bubblewrap`, with no network and no access to your files other than the image itself. **Without `bwrap` there is no such isolation**, only limits on memory and CPU time.
- Control characters and text-direction overrides in file names and contents are neutralized before they reach the terminal.
- File names are passed to programs as arguments and are never interpreted by a shell.

## Source layout

| File | Role |
|---|---|
| `src/main.rs` | arguments, terminal setup, event loop |
| `src/app.rs` | state and key handling |
| `src/ui.rs` | differential rendering |
| `src/listing.rs` | directory listing, sorting, previews (worker threads) |
| `src/ops.rs` | copy, move, delete, trash (worker thread) |
| `src/find.rs` | recursive search |
| `src/complete.rs` | path input and completion |
| `src/open.rs` | applications by extension |
| `src/places.rs` | places, network drive detection |
| `src/sandbox.rs` | image decoder sandbox |

Run the tests with `cargo test`.

## License

[MIT](LICENSE)
