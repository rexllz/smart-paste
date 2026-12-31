# Security and privacy

Report a security issue in the latest release through
[GitHub's private report form](https://github.com/rexllz/smart-paste/security/advisories/new).
Include the compositor, the version of smart-paste and a way to reproduce
the issue with a blank image or invented text. Omit real clipboard contents,
compositor traces and screenshots of your desktop.

## Clipboard and keyboard access

The client inspects offered MIME types. It does not request clipboard bytes,
save copied material or transmit anything over the network. The temporary
keymap contains a fixed keyboard layout. It contains no clipboard data.

Running without arguments sends a shortcut to the focused window. The
receiving program can then read the clipboard and act on the pasted data.
Check focus first, especially around shells and remote sessions. Bind a
different shortcut from the two keys the tool emits to avoid a loop.

Use `smart-paste --print` for diagnostics. It connects to Wayland to inspect
the selection but sends no keys. Help and version checks work without a
display.

## Screenshots

`smart-paste shot` is the part that sees the screen.

### What it can see and do

The tool copies the pixels of the monitor it is used on, as any screenshot
tool does. A long picture holds everything that scrolled through the
rectangle, which can be more than was on the screen when it started. Look at
a long picture before sharing it.

It creates a virtual pointer to turn the wheel, to move the pointer into the
rectangle and back, and to release the held mouse button once. It sends no
keys and no clicks. The wheel goes to whatever window is in the rectangle.

### Where pictures go

- The clipboard, through `wl-copy`, unless `--no-copy` is given.
- `screenshots` in the cache folder. `smart-paste shot --watch` deletes every file
  in that folder that is older than an hour, so keep nothing else there.
- `Screenshots` in the pictures folder, only when the save button is clicked.
- The window a small picture is dropped on, which receives the file's
  address, its contents or its path.

Nothing is sent over the network. `SMART_PASTE_LOG=1` prints distances and
timings, never pixels.

Two sockets in `$XDG_RUNTIME_DIR` carry no data: connecting to
`smart-paste-shot.sock` stops a long picture, and connecting to
`smart-paste-thumb.sock` takes the small picture down.
