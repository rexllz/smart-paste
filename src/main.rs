//! Paste into a terminal with one key, whatever the clipboard holds.
//!
//! A terminal pastes only text. Programs in it that take images, such as coding agents, read them from the
//! clipboard themselves when they get Ctrl+V. So this looks at the clipboard, not at which program is
//! running: Ctrl+V for an image, and the terminal's own Ctrl+Shift+V for everything else.
//! niri runs it on Alt+V. `smart-paste --print` only shows which keys it would press.
use std::{collections::HashMap, env, error::Error, fs, io::Write, os::fd::AsFd, path::PathBuf, process};

use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle,
    backend::ObjectId,
    delegate_noop, event_created_child,
    protocol::{wl_keyboard::KeymapFormat, wl_registry, wl_seat::WlSeat},
};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1::{self as device, ExtDataControlDeviceV1 as Device},
    ext_data_control_manager_v1::ExtDataControlManagerV1 as Clipboards,
    ext_data_control_offer_v1::{self as offer, ExtDataControlOfferV1 as Offer},
};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1 as Keyboards,
    zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1 as Keyboard,
};

const KEYMAP: &str = r#"xkb_keymap {
    xkb_keycodes { include "evdev+aliases(qwerty)" };
    xkb_types { include "complete" };
    xkb_compat { include "complete" };
    xkb_symbols { include "pc+us+inet(evdev)" };
};"#;
const KEY_V: u32 = 47;
const SHIFT: u32 = 1;
const CTRL: u32 = 4;

#[derive(Default)]
struct State {
    seat: Option<WlSeat>,
    clipboards: Option<Clipboards>,
    keyboards: Option<Keyboards>,
    /// The formats of each offer, and which offer is the clipboard.
    formats: HashMap<ObjectId, Vec<String>>,
    clipboard: Option<ObjectId>,
}

fn main() {
    if let Err(e) = run() {
        eprintln!("smart-paste: {e}");
        process::exit(1);
    }
}

const HELP: &str = "Usage: smart-paste [--print | --help | --version]

Send Ctrl+V for an image without plain text, otherwise Ctrl+Shift+V.
--print shows the shortcut without sending any keys.";

fn run() -> Result<(), Box<dyn Error>> {
    // Never emit a keystroke for help, version checks or a misspelled flag.
    let args: Vec<_> = env::args().skip(1).collect();
    let print = match args.as_slice() {
        [] => false,
        [arg] if arg == "--print" => true,
        [arg] if arg == "--help" || arg == "-h" => {
            println!("{HELP}");
            return Ok(());
        }
        [arg] if arg == "--version" || arg == "-V" => {
            println!("smart-paste {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        _ => return Err(HELP.into()),
    };
    let connection = Connection::connect_to_env()?;
    let mut queue = connection.new_event_queue();
    let handle = queue.handle();
    let mut state = State::default();
    connection.display().get_registry(&handle, ());
    queue.roundtrip(&mut state)?;
    let seat = state.seat.clone().ok_or("no seat")?;

    // Without access to the clipboard, still paste text.
    if let Some(clipboards) = &state.clipboards {
        clipboards.get_data_device(&seat, &handle, ());
        queue.roundtrip(&mut state)?;
    }
    let formats = state.clipboard.as_ref().and_then(|id| state.formats.get(id));
    let modifiers = if formats.is_some_and(|f| only_image(f)) {
        CTRL
    } else {
        CTRL | SHIFT
    };
    if print {
        println!("{}", if modifiers == CTRL { "Ctrl+V" } else { "Ctrl+Shift+V" });
        return Ok(());
    }

    let keyboards = state.keyboards.as_ref().ok_or("no virtual keyboard support")?;
    let keyboard = keyboards.create_virtual_keyboard(&seat, &handle, ());
    let keymap = Keymap::new()?;
    keyboard.keymap(KeymapFormat::XkbV1 as u32, keymap.file.as_fd(), KEYMAP.len() as u32 + 1);
    keyboard.modifiers(modifiers, 0, 0, 0);
    keyboard.key(0, KEY_V, 1);
    keyboard.key(0, KEY_V, 0);
    keyboard.modifiers(0, 0, 0, 0);
    queue.roundtrip(&mut state)?;
    keyboard.destroy();
    connection.flush()?;
    Ok(())
}

/// Whether the clipboard holds an image and no text. Copied table cells, for example, offer both,
/// and there the text is meant.
fn only_image(formats: &[String]) -> bool {
    let text = |f: &String| f.starts_with("text/plain") || f == "UTF8_STRING" || f == "STRING" || f == "TEXT";
    formats.iter().any(|f| f.starts_with("image/")) && !formats.iter().any(text)
}

/// The keymap in a file, which is how Wayland passes it on.
struct Keymap {
    file: fs::File,
    path: PathBuf,
}

impl Keymap {
    fn new() -> Result<Self, Box<dyn Error>> {
        let dir = env::var_os("XDG_RUNTIME_DIR").ok_or("XDG_RUNTIME_DIR is not set")?;
        let path = PathBuf::from(dir).join(format!("smart-paste-{}", process::id()));
        let file = fs::File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)?;
        let mut keymap = Self { file, path };
        keymap.file.write_all(KEYMAP.as_bytes())?;
        keymap.file.write_all(&[0])?;
        Ok(keymap)
    }
}

impl Drop for Keymap {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        (): &(),
        _: &Connection,
        handle: &QueueHandle<Self>,
    ) {
        let wl_registry::Event::Global { name, interface, .. } = event else {
            return;
        };
        if interface == WlSeat::interface().name {
            state.seat = Some(registry.bind(name, 1, handle, ()));
        } else if interface == Clipboards::interface().name {
            state.clipboards = Some(registry.bind(name, 1, handle, ()));
        } else if interface == Keyboards::interface().name {
            state.keyboards = Some(registry.bind(name, 1, handle, ()));
        }
    }
}

impl Dispatch<Device, ()> for State {
    fn event(state: &mut Self, _: &Device, event: device::Event, (): &(), _: &Connection, _: &QueueHandle<Self>) {
        if let device::Event::Selection { id } = event {
            state.clipboard = id.map(|offer| offer.id());
        }
    }

    event_created_child!(State, Device, [device::EVT_DATA_OFFER_OPCODE => (Offer, ())]);
}

impl Dispatch<Offer, ()> for State {
    fn event(state: &mut Self, offer: &Offer, event: offer::Event, (): &(), _: &Connection, _: &QueueHandle<Self>) {
        if let offer::Event::Offer { mime_type } = event {
            state.formats.entry(offer.id()).or_default().push(mime_type);
        }
    }
}

delegate_noop!(State: ignore WlSeat);
delegate_noop!(State: Clipboards);
delegate_noop!(State: Keyboards);
delegate_noop!(State: Keyboard);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_wins_over_an_image() {
        let image = |formats: &[&str]| only_image(&formats.iter().map(|f| f.to_string()).collect::<Vec<_>>());
        assert!(image(&["image/png"]));
        // An image copied in a browser.
        assert!(image(&["text/html", "image/png", "image/webp"]));
        assert!(!image(&["text/plain;charset=utf-8", "text/html"]));
        assert!(!image(&["image/png", "text/plain"]));
        assert!(!image(&["UTF8_STRING", "image/bmp"]));
        assert!(!image(&["text/uri-list"]));
        assert!(!image(&[]));
    }
}
