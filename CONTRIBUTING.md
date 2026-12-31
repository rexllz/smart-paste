# Contributing to smart-paste

Start with `smart-paste --print` on a blank image and a short piece of
invented text. For a bug report, include the compositor, keyboard layout,
binding, expected shortcut and actual result. Use [private reporting](SECURITY.md)
for security issues. Do not attach clipboard contents or a Wayland trace.

## Make and check a change

The decision lives in `only_image` in [src/main.rs](src/main.rs). Describe a
new case using the offered MIME types. Keep clipboard payloads private and
avoid application-specific rules. Add a test for both the new case and a
nearby case that should keep its existing shortcut.

Use stable Rust on Linux. These checks run without a Wayland session.

```sh
cargo fmt --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
```

For key or protocol changes, also test on a compatible Wayland session.
Use a disposable terminal with harmless clipboard contents. Verify that
help, version checks and invalid arguments send no keys. Record the
compositor and whether you tested more than one keyboard layout.

Keep the README's format table in sync with the behavior. Write the
change description, documentation and user-facing text in English.

## Screenshots

`smart-paste shot` lives in `src/shot.rs` and `src/shot/`. Joining two
copies of the area is in `src/shot/stitch.rs` and is tested with invented
pictures; a new case belongs there with a test. It must keep looking only at
pixels: no rules for single applications.

Anything that draws or sends input needs a try on a Wayland session with the
layer shell, screencopy and virtual pointer protocols. Use a window with
harmless content, and say in the change description what was tried and what
was not. Keep the README true when behavior changes.
