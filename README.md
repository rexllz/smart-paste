<h1 align="center"><img src="docs/banner.svg" alt="smart-paste. One shortcut to paste text or screenshots into a terminal." width="100%"></h1>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-0b76b8" alt="License: MIT"></a>
  <a href="https://github.com/rexllz/smart-paste/releases/latest"><img src="https://img.shields.io/github/v/release/rexllz/smart-paste?label=release&amp;color=2f8f5b" alt="Latest release"></a>
  <a href="#install"><img src="https://img.shields.io/badge/platform-Linux%20%C2%B7%20Wayland-3d6f86" alt="Platform: Linux with Wayland"></a>
  <a href="Cargo.toml"><img src="https://img.shields.io/badge/language-Rust-c2562d" alt="Written in Rust"></a>
  <a href="https://github.com/rexllz/smart-paste/actions/workflows/checks.yml"><img src="https://img.shields.io/github/actions/workflow/status/rexllz/smart-paste/checks.yml?branch=main&amp;label=checks" alt="Automated checks"></a>
</p>

<p align="center">
  <a href="#install">Install</a> ·
  <a href="#bind-a-shortcut">Shortcuts</a> ·
  <a href="#take-the-screenshot">Screenshots</a> ·
  <a href="SECURITY.md">Privacy</a>
</p>

## What is smart-paste?

Paste text and screenshots into terminal applications with one Wayland
shortcut. `smart-paste` checks the formats offered by the clipboard and
sends the matching key combination. It can also capture a region or a
[long, scrolling window](#take-the-screenshot).

![Holding the scroll button under the marked area. The long picture grows beside it](docs/scrolling.png)

## Does it work on my desktop?

| Desktop | Paste with one shortcut | Region and scrolling capture |
| --- | --- | --- |
| niri | Tested | Tested |
| Hyprland, Sway, labwc, river, Wayfire | Should work | Should work |
| COSMIC | Should work | No |
| KDE Plasma, GNOME, Cinnamon | No | No |
| Any desktop on X11 | No | No |

"Should work" means the desktop [lists the interfaces](https://wayland.app/protocols/)
this tool needs. On Wayfire, images are not told apart from text, so they are pasted as text.
Screenshots need a screen that is not rotated or flipped.

## Install

Use a recent stable Rust toolchain on Linux.

```sh
cargo install --locked --git https://github.com/rexllz/smart-paste --tag v0.2.0
smart-paste --print
```

Copy plain text and run `smart-paste --print`. Expect `Ctrl+Shift+V`.
Copy an image without a text alternative and repeat. Expect `Ctrl+V`.
This check sends no keys. It cannot confirm permission to use a virtual keyboard.

### Arch Linux package

To let pacman manage smart-paste, build a package:

```sh
sudo pacman -S --needed git base-devel
git clone --depth 1 https://github.com/rexllz/smart-paste.git
cd smart-paste/packaging/arch
makepkg -si
```

[The recipe](packaging/arch/PKGBUILD) compiles the released version as your user, runs its tests and then asks for your password to install it.
The program is then `/usr/bin/smart-paste`, so use that path in your shortcuts. The [optional watcher](#the-picture-in-the-corner)
comes with it: run only the `systemctl` line there.

## Paste with one shortcut

A terminal usually pastes text with **Ctrl+Shift+V**. A program running inside
it may listen for **Ctrl+V** to read a screenshot directly. Bind a different
shortcut to `smart-paste` and it picks the appropriate chord each time.

| Clipboard offers | Keys sent |
| --- | --- |
| An image without plain text, including an image with HTML | Ctrl+V |
| Plain text, even if an image is also offered (for example spreadsheet cells) | Ctrl+Shift+V |
| Other formats, no selection or no clipboard protocol | Ctrl+Shift+V |

For pasting, smart-paste reads only the advertised formats. It never requests
the clipboard contents. You can also [capture a region or a scrolling window](#take-the-screenshot)
with the separate `smart-paste shot` command.

## Bind a shortcut

Example for niri, inside the existing `binds` block:

```kdl
Alt+V repeat=false { spawn-sh "exec \"$HOME/.cargo/bin/smart-paste\""; }
```

Use the actual installation path if your Cargo bin directory differs.
Choose a free shortcut. Binding either chord the tool sends can cause a loop.
A compositor binding is global, so use your terminal's command binding instead
if you only want it active there. Keep the intended window focused when using it.

Pasting needs `zwp_virtual_keyboard_manager_v1` to send keys and
`ext_data_control_manager_v1` to tell images from text. Screenshots need
`zwlr_layer_shell_v1`, `zwlr_screencopy_manager_v1` and
`zwlr_virtual_pointer_manager_v1`. A desktop may also restrict them.

The receiving application must already support pasting images. If you want
a file path instead, see [Clip2Path](https://github.com/rinadelph/smart-paste-wayland).
The virtual keyboard uses a US keymap and the last seat advertised during setup.
The program briefly creates a keymap file in `XDG_RUNTIME_DIR` and removes it on
normal exit.

## Take the screenshot

Install `wl-copy` from wl-clipboard to copy captures to the clipboard.
For the corner preview, enable the [optional watcher](#the-picture-in-the-corner).

1. Run `smart-paste shot` and drag a rectangle. The picture is on the
   clipboard as soon as the mouse button comes up.
2. The rectangle stays marked and a small bar next to it shows three buttons
   for five seconds. **Hold** one to scroll the window in the rectangle down,
   or the other to scroll it to the right. A column beside the rectangle
   shows the long picture as it grows. Let go when it is long enough.
   If the screenshot is all you wanted, click the check mark or press Enter
   or Escape and the bar and the marking are gone at once. Any other key does
   the same, so typing is never held up.
3. With the watcher running, the picture appears in the bottom right
   corner for six seconds. Click its round button to save it, click the
   picture to open it, or drag it into another window.

It looks only at pixels and sends only wheel events, so it works with any
window that scrolls: browsers, terminals, document viewers, chat windows.

Example for niri:

```kdl
Alt+Shift+4 repeat=false { spawn-sh "exec \"$HOME/.cargo/bin/smart-paste\" shot"; }
```

Pressing the shortcut again while a long picture is being made stops it and
saves what there is.

These programs are used when present:

| Program | For |
| --- | --- |
| `wl-copy` (wl-clipboard) | putting the picture on the clipboard |
| `xdg-open` | opening a picture from the corner |
| `xdg-user-dir` | finding the pictures folder |
| `notify-send` | saying why a long picture ended, or that one was saved |

### Nothing piles up

Screenshots go to `screenshots` under the cache directory, usually
`~/.cache/screenshots`. The save button moves the selected file to
`Screenshots` in your pictures folder. Without the watcher, cached files
remain until you clean them up.

### The picture in the corner

The optional `smart-paste shot --watch` service shows new pictures in the
cache folder. **It removes all files older than one hour in that folder**
on startup and when files arrive. Keep unrelated files elsewhere.

From a source checkout, check that [the service](smart-paste-shot.service)
points to your installed binary, then enable it for your user.

```sh
install -Dm644 smart-paste-shot.service ~/.config/systemd/user/smart-paste-shot.service
systemctl --user enable --now smart-paste-shot.service
```

To give the compositor's own screenshots the same treatment, send them to
that folder. In niri:

```kdl
screenshot-path "~/.cache/screenshots/%Y-%m-%d %H-%M-%S.png"
```

| Action on the small picture | Result |
| --- | --- |
| Click the round button | Move the file to the pictures folder |
| Click anywhere else | Open it in the default image program |
| Drag it into a window | Hand over the file, the picture or the path, whichever the window asks for |
| Any other mouse button | Take it down |

A newer screenshot replaces it.

### Other ways to run it

```sh
smart-paste shot --no-copy                          # leave the clipboard alone
smart-paste shot --area "100,200 800x600"           # scroll a known area to its end, no dragging
smart-paste shot --area "100,200 800x600" --output DP-1 --sideways
smart-paste shot --thumb FILE                       # show this picture in the corner
SMART_PASTE_LOG=1 smart-paste shot                  # print what every copy of the area did
```

### How the long picture is made

While the button is held, the tool turns the wheel for the window in the
rectangle and copies the rectangle about thirty times a second. Two copies
are lined up by the brightness of their rows: the distance at which the rows
that changed fit best is how far the content moved, and only the new rows
are added. Rows that never move, such as a fixed header or footer, are kept
once.

The wheel goes to the window under the pointer, while the pointer has to
stay on the held button. So for every turn of the wheel the pointer jumps
into the rectangle and back.

### Limits

- Content that loads or animates while scrolling can leave a seam.
- Behind a translucent window the wallpaper repeats in the long picture.
- If the mouse button comes up during one of the pointer's jumps, the tool
  does not see it. Press the button once more to stop.
- A rectangle as wide as the screen leaves no room for the growing column,
  and scrolling to the right has none.
- A long picture stops at 768 MB of pixels.
- For a whole web page, the browser's own full-page screenshot is cleaner.

## Remove

Remove your shortcuts. If you enabled the watcher, run
`systemctl --user disable --now smart-paste-shot.service` and remove the
unit you installed. Then run `cargo uninstall smart-paste`. For the Arch Linux
package, run `sudo pacman -R smart-paste` instead.

## Development

Run `cargo fmt --check`, `cargo test --locked` and
`cargo clippy --all-targets --locked -- -D warnings`. When reporting a problem,
include the compositor, your binding and the two `--print` results. Keep clipboard
contents private.

[Contributing](CONTRIBUTING.md) · [Security and privacy](SECURITY.md) · [MIT license](LICENSE)

Copyright (c) 2026 rexllz. Keep the license notice when you redistribute the code.
If you build on it, please credit it with a link:

```md
Based on [smart-paste](https://github.com/rexllz/smart-paste) by rexllz
```
