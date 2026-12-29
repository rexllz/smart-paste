# smart-paste

Use one shortcut for text and screenshots in a Wayland terminal.

A terminal usually pastes text with **Ctrl+Shift+V**. A program running inside
it may listen for **Ctrl+V** to read a screenshot directly. Bind a different
shortcut to `smart-paste` and it picks the appropriate chord each time.

| Clipboard offers | Keys sent |
| --- | --- |
| An image without plain text, including an image with HTML | Ctrl+V |
| Plain text, even if an image is also offered (for example spreadsheet cells) | Ctrl+Shift+V |
| Other formats, no selection or no clipboard protocol | Ctrl+Shift+V |

The decision uses the advertised formats. No clipboard payload is requested,
saved, replaced or uploaded. There are no application rules or background services.

## Install

Use a recent stable Rust toolchain on Linux. The compositor must support
`zwp_virtual_keyboard_manager_v1` to send keys and `ext_data_control_manager_v1`
to distinguish images. Tested on niri. Other compositors may restrict either protocol.

```sh
cargo install --locked --git https://github.com/rexllz/smart-paste --tag v0.1.0
smart-paste --print
```

Copy some plain text and run `smart-paste --print`, then try a screenshot.
This prints the chosen chord without sending keys. It checks clipboard access,
not permission to create a virtual keyboard.

## Bind a shortcut

Example for niri, inside the existing `binds` block:

```kdl
Alt+V repeat=false { spawn-sh "exec \"$HOME/.cargo/bin/smart-paste\""; }
```

Use the actual installation path if your Cargo bin directory differs.
Choose a free shortcut. Binding either chord the tool sends can cause a loop.
A compositor binding is global, so use your terminal's command binding instead
if you only want it active there. Keep the intended window focused when using it.

The receiving application must already support pasting images. If you want
a file path instead, see [Clip2Path](https://github.com/rinadelph/smart-paste-wayland).
The virtual keyboard uses a US keymap and the last seat advertised during setup.
Multiple seats and non-US layouts need further testing. The program briefly
creates a keymap file in `XDG_RUNTIME_DIR` and removes it on normal exit.

## Development

Run `cargo fmt --check`, `cargo test --locked` and
`cargo clippy --all-targets --locked -- -D warnings`. When reporting a problem,
include the compositor, your binding and the two `--print` results. Keep clipboard
contents private. Remove the shortcut and run `cargo uninstall smart-paste` to uninstall.

[MIT license](LICENSE)
