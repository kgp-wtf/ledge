# Ledge

A lightweight, modern file explorer for Windows 11 and Linux, written in Rust.
One small program with no runtime. It draws its own frosted-glass interface and
follows the dark or light theme of the system.

![Ledge showing a folder of pictures](assets/screenshot.png)

## Download

### Windows

Get either file from the [latest release](https://github.com/kgp-wtf/ledge/releases/latest). Both are for 64-bit Windows 11.

- **Ledge-…-Setup.exe** installs Ledge for you alone, with a Start menu entry
  and an uninstaller. It doesn't need administrator rights.
- **Ledge-…-Portable.exe** just runs, with nothing to install. You can give it
  a folder to open: `Ledge-1.6.0-Portable.exe "D:\some\folder"`.

The files aren't signed, so Windows may say it protected your PC. If you trust
this project, choose More info, then Run anyway. You can also build it yourself.

### Arch Linux

Ledge needs a Wayland desktop. On KDE Plasma the glass blurs what is behind the
window. Get `ledge-…-x86_64.pkg.tar.zst` from the [latest release](https://github.com/kgp-wtf/ledge/releases/latest)
and install it with `sudo pacman -U` and its name, or build it yourself:

    git clone https://github.com/kgp-wtf/ledge
    cd ledge/packaging/arch
    makepkg -si

**Open folders with Ledge** in the `...` menu makes other apps open folders in it.
Settings are kept in `~/.config/ledge/settings.txt`.

## Good to know

- **File name extensions are hidden by default.** Show or hide them from the
  `...` menu or with Ctrl+Shift+E. Unknown types always show theirs.
- Typing in the search box filters the open folder. Press Enter to search the
  folders inside it as well.
- Drag files to a folder, sidebar place, tab or path step. Dragging moves within
  a drive and copies between drives; hold Ctrl to copy or Shift to move.
- **Open folders with Ledge** in the `...` menu makes Windows use Ledge for folders,
  drives and Win+E. It changes settings for your account only, and turning it off
  or uninstalling puts them back. Some apps still open Windows Explorer directly.
- Folders open as a list with details. Switch one to a grid with Ctrl+2 and Ledge
  remembers it for that folder only.
- **Music folders show their songs' details.** Where most files are sound files, the list
  has the track number, title, artist, album and length. Click a heading to sort by it;
  other folders keep their own order.
- **Choose your columns:** right-click the headings, or use **Columns** in the `...` menu.
  Ledge remembers them for each folder. In a narrow window it shows those that fit.
- **Group by** in the `...` menu puts files under headings by date, type, size or name.
  Click a heading to collapse it. Ledge remembers this for each folder; Downloads starts
  grouped by date.
- A window holds up to 8 tabs. Change that, or choose no limit, under **Tab limit** in
  the `...` menu. If tabs don't fit, the mouse wheel scrolls them. Right-click a tab to
  close all the others.
- **Ledge updates itself.** About once a day it asks GitHub for the newest release,
  checks the download's SHA-256 and replaces its own file. Open windows carry on, and
  new ones use the new version. Turn off **Update automatically** in the `...` menu if
  you'd rather not. A portable file keeps its name, whatever version it is.
- The sidebar shows the free space on each drive, and the way to the open folder
  below the place it is in. Click the arrow to hide or show that.
- **Favorites:** press Ctrl+D to add the selected files or folders, or the open folder,
  to the sidebar. Press it again to remove them.
- **Quick access** shows the five folders you use most, counting those open for a few
  seconds. The list stays on your PC in `%LOCALAPPDATA%\Ledge\quick-access.txt`.
  Turning it off in the `...` menu deletes it.
- **ZIP files:** right-click files or folders and choose **Compress to ZIP file**, or a ZIP
  file and choose **Extract all**. The result appears in the same place under a free name.
  ZIP files with a password can't be opened yet, and links are left out.
- "Show Windows menu" opens the full classic menu with entries from other programs.
- Undo remembers the last 50 actions until you close the window. It never replaces
  a file, and copies it takes back go to the Recycle Bin. Permanent deletes,
  replaced or merged files, and actions from the Windows menu or other programs
  can't be undone.
- Animations follow Windows' "Animation effects" setting.
- While open, the taskbar icon is light on a dark taskbar and dark on a light one.
- Settings are kept in `%LOCALAPPDATA%\Ledge\settings.txt`.

## Known limits

- Screen readers can't read the window, because Ledge draws everything itself.
- There is no redo.
- Only tried on Windows 11, and on Arch Linux with KWin and Sway.
- On Linux there is no X11 version, and disks that aren't mounted don't show.

## Keys

| Keys | Action |
| --- | --- |
| Enter / Ctrl+Enter / Backspace | Open / open in new tab / go up |
| Alt+Left, Right, Up | Back, forward, up (mouse side buttons work too) |
| Ctrl+T, W, Tab | New tab, close tab, next tab |
| Ctrl+L / Ctrl+F | Address bar / search |
| Ctrl+C, X, V | Copy, cut, paste (works with Windows Explorer) |
| Ctrl+Z | Undo the last delete, move, copy, rename, new item or ZIP action |
| F2 / Del / Shift+Del | Rename / Recycle Bin / delete permanently |
| Ctrl+Shift+N / Ctrl+Shift+C | New folder / copy path |
| Ctrl+Shift+E / Ctrl+H | File name extensions / hidden files |
| Ctrl+1, Ctrl+2, Ctrl+wheel | List, grid, thumbnail size |
| Ctrl+D | Add to or remove from favorites |
| Alt+P / Alt+Enter / F5 | Preview pane / properties / refresh |

## Building

    cargo build --release
    cargo test

`release.ps1` makes the two downloads, and the `update.txt` that must be released with them. It needs [Inno Setup](https://jrsoftware.org/isinfo.php).

If `cargo test` says it can't find a path, the project folder's path is too long
for Windows. Move it somewhere shorter, or set `CARGO_TARGET_DIR`.

- `app.rs` state, input and commands; `view.rs` draws each frame
- `gfx.rs`, `glass.rs`, `theme.rs`, `anim.rs` drawing, colours and motion
- `model.rs`, `settings.rs`, `quick.rs`, `group.rs`, `input.rs` plain data and logic
- `shell.rs`, `com.rs`, `images.rs`, `undo.rs`, `folders.rs`, `update.rs` everything that talks to Windows

- `window.rs`, `events.rs` the window and what it reports
- `src/linux/` the same for Linux, where a file replaces the one with its name

## Licence

[MIT](LICENSE)

Built with [windows-rs](https://github.com/microsoft/windows-rs) by Microsoft and
[embed-manifest](https://crates.io/crates/embed-manifest), under their own licences.
What the Linux version contains is listed in [licenses/linux.txt](licenses/linux.txt).

The glass of menus is based on [rust-glass](https://github.com/MasterKPG/rust-glass) by Mohammad Amara, [MIT](licenses/rust-glass.txt).
