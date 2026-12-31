//! The small picture of a new screenshot in the corner of the screen.
//!
//! It stays for a few seconds, longer while the pointer is on it. A click opens the file
//! in the program the desktop uses for pictures. Dragging it hands the file to the window
//! it is dropped on: as a file, as the picture itself, or as the path, whichever that
//! window asks for. Any other mouse button takes it down. A newer one replaces it.

use super::{
    kept_folder, notify, thumb_socket,
    wl::{BTN_LEFT, Button, Shm, icon},
};
use crate::Res;
use rustix::{
    event::{PollFd, PollFlags, poll},
    time::Timespec,
};
use std::{
    fs::{self, File},
    io::{BufReader, Write},
    os::unix::{
        ffi::OsStrExt,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread::{JoinHandle, spawn},
    time::{Duration, Instant},
};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop, event_created_child,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{
        wl_buffer::WlBuffer,
        wl_compositor::WlCompositor,
        wl_data_device::{self, WlDataDevice},
        wl_data_device_manager::{DndAction, WlDataDeviceManager},
        wl_data_offer::WlDataOffer,
        wl_data_source::{self, WlDataSource},
        wl_pointer::{self, ButtonState, WlPointer},
        wl_registry,
        wl_seat::{self, Capability, WlSeat},
        wl_shm::{Format, WlShm},
        wl_shm_pool::WlShmPool,
        wl_surface::{self, WlSurface},
    },
};
use wayland_protocols::wp::cursor_shape::v1::client::{
    wp_cursor_shape_device_v1::{Shape, WpCursorShapeDeviceV1},
    wp_cursor_shape_manager_v1::WpCursorShapeManagerV1,
};
use wayland_protocols::wp::viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, Anchor, ZwlrLayerSurfaceV1},
};

/// Largest size of the picture, its light frame and its distance from the corner of the
/// screen, all in logical pixels.
const BOX: (f64, f64) = (240.0, 300.0);
const FRAME: u32 = 3;
const GAP: i32 = 16;
const FRAME_COLOR: u32 = 0xfff0_f0f0;
/// A picture longer than this many times its other side shows only its beginning, or it
/// would be too thin to take hold of.
const SLIM: usize = 4;
/// How long it stays, and how long after the pointer left it or a drag came to nothing.
const LIFE: Duration = Duration::from_secs(6);
const LINGER: Duration = Duration::from_secs(2);
/// The pointer has to move this far with the button down before it counts as dragging.
const DRAG: f64 = 6.0;
/// The round save button in the corner of the picture: its radius and its distance from
/// the edges, in logical pixels, and its color as red, green, blue and opacity.
const SAVE: f32 = 13.0;
const SAVE_GAP: f32 = 5.0;
const SAVE_BACK: ([f32; 3], f32) = ([0.11, 0.11, 0.12], 0.92);
/// What a drop can ask for: the file, the picture, or the path as text.
const KINDS: [&str; 4] = ["text/uri-list", "image/png", "text/plain;charset=utf-8", "text/plain"];

struct Thumb {
    file: PathBuf,
    /// The picture: red, green, blue and opacity for every pixel, and its size.
    picture: (Vec<u8>, usize, usize),
    /// Size on the screen with the frame, in logical pixels.
    size: (u32, u32),
    shm_global: WlShm,
    compositor: WlCompositor,
    viewporter: WpViewporter,
    shapes: Option<WpCursorShapeManagerV1>,
    sources: WlDataDeviceManager,
    device: WlDataDevice,
    pointer: Option<WlPointer>,
    surface: WlSurface,
    layer: ZwlrLayerSurfaceV1,
    viewport: WpViewport,
    shm: Option<Shm>,
    /// Real pixels per logical pixel, as the compositor asked for.
    scale: u32,
    configured: bool,
    at: Option<(f64, f64)>,
    /// The left button went down here: serial of the event and position.
    press: Option<(u32, f64, f64)>,
    /// A drag in progress: what is offered and the picture under the pointer.
    drag: Option<(WlDataSource, WlSurface, WpViewport)>,
    writers: Vec<JoinHandle<()>>,
    until: Instant,
    open: bool,
    save: bool,
    done: bool,
}

/// Read a PNG file as red, green, blue and opacity.
fn load(file: &Path) -> Res<(Vec<u8>, usize, usize)> {
    let mut decoder = png::Decoder::new(BufReader::new(File::open(file)?));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info()?;
    let mut data = vec![0; reader.output_buffer_size().ok_or("the picture is too large")?];
    let info = reader.next_frame(&mut data)?;
    let (w, h, n) = (info.width as usize, info.height as usize, info.color_type.samples());
    let px = data[..w * h * n]
        .chunks_exact(n)
        .flat_map(|p| match n {
            1 => [p[0], p[0], p[0], 255],
            2 => [p[0], p[0], p[0], p[1]],
            3 => [p[0], p[1], p[2], 255],
            _ => [p[0], p[1], p[2], p[3]],
        })
        .collect();
    Ok((px, w, h))
}

/// The part of a picture that is shown, and how large on the screen in logical pixels.
fn fit(w: usize, h: usize) -> ((usize, usize), (u32, u32)) {
    let (w, h) = (w.min(h * SLIM), h.min(w * SLIM));
    let shrink = (BOX.0 / w as f64).min(BOX.1 / h as f64).min(1.0);
    let side = |n: usize| ((n as f64 * shrink).round() as u32).max(1);
    ((w, h), (side(w), side(h)))
}

/// The path as a `file://` address.
fn address(file: &Path) -> String {
    let bytes = file.as_os_str().as_bytes().iter();
    let escaped = bytes.map(|&b| match b {
        b'/' | b'-' | b'.' | b'_' | b'~' => (b as char).to_string(),
        b if b.is_ascii_alphanumeric() => (b as char).to_string(),
        b => format!("%{b:02X}"),
    });
    format!("file://{}\r\n", escaped.collect::<String>())
}

impl Thumb {
    /// Middle of the save button on the small picture, in logical pixels.
    fn save_at(&self) -> (f32, f32) {
        let inset = FRAME as f32 + SAVE_GAP + SAVE;
        (self.size.0 as f32 - inset, self.size.1 as f32 - inset)
    }

    fn draw(&mut self, qh: &QueueHandle<Self>) {
        let (width, height) = ((self.size.0 * self.scale) as usize, (self.size.1 * self.scale) as usize);
        let Ok(mut shm) = Shm::new(
            &self.shm_global,
            qh,
            width as u32,
            height as u32,
            width as u32 * 4,
            Format::Argb8888,
        ) else {
            return;
        };
        let frame = (FRAME * self.scale) as usize;
        let (px, pw, _) = &self.picture;
        let ((cw, ch), _) = fit(self.picture.1, self.picture.2);
        let (iw, ih) = (width - 2 * frame, height - 2 * frame);
        let pixels = shm.pixels();
        pixels.fill(FRAME_COLOR);
        for y in 0..ih {
            for x in 0..iw {
                // The mean of up to four by four points of the block this pixel stands for.
                let (x0, x1) = (x * cw / iw, ((x + 1) * cw / iw).max(x * cw / iw + 1));
                let (y0, y1) = (y * ch / ih, ((y + 1) * ch / ih).max(y * ch / ih + 1));
                let (mut sum, mut count) = ([0u32; 4], 0u32);
                for sy in (y0..y1).step_by((y1 - y0).div_ceil(4)) {
                    for sx in (x0..x1).step_by((x1 - x0).div_ceil(4)) {
                        let p = &px[(sy * pw + sx) * 4..][..4];
                        // Colors count by their opacity, which is also how the buffer wants them.
                        let a = u32::from(p[3]);
                        sum = [
                            sum[0] + a,
                            sum[1] + u32::from(p[0]) * a / 255,
                            sum[2] + u32::from(p[1]) * a / 255,
                            sum[3] + u32::from(p[2]) * a / 255,
                        ];
                        count += 1;
                    }
                }
                let byte = |c: u32| (c / count) as u8;
                pixels[(y + frame) * width + x + frame] =
                    u32::from_be_bytes([byte(sum[0]), byte(sum[1]), byte(sum[2]), byte(sum[3])]);
            }
        }
        // The save button, over the picture: a dark disc with a white arrow, each pixel the
        // mean of three by three points.
        let (cx, cy) = self.save_at();
        let scale = self.scale as f32;
        let reach = ((SAVE + 1.0) * scale) as usize;
        let (mx, my) = ((cx * scale) as usize, (cy * scale) as usize);
        for y in my.saturating_sub(reach)..(my + reach).min(height) {
            for x in mx.saturating_sub(reach)..(mx + reach).min(width) {
                let (mut disc, mut arrow) = (0.0f32, 0.0f32);
                for point in 0..9 {
                    let u = (x as f32 + (point % 3) as f32 / 3.0 + 1.0 / 6.0) / scale - cx;
                    let v = (y as f32 + (point / 3) as f32 / 3.0 + 1.0 / 6.0) / scale - cy;
                    if u.hypot(v) <= SAVE {
                        disc += 1.0 / 9.0;
                        if icon(Button::Down, u, v) {
                            arrow += 1.0 / 9.0;
                        }
                    }
                }
                let pixel = &mut pixels[y * width + x];
                let [_, r, g, b] = pixel.to_be_bytes();
                let cover = disc * SAVE_BACK.1;
                let mix = |under: u8, c: f32| {
                    let dark = f32::from(under) * (1.0 - cover) + c * 255.0 * cover;
                    (dark * (1.0 - arrow) + 255.0 * arrow).round() as u8
                };
                *pixel = u32::from_be_bytes([
                    255,
                    mix(r, SAVE_BACK.0[0]),
                    mix(g, SAVE_BACK.0[1]),
                    mix(b, SAVE_BACK.0[2]),
                ]);
            }
        }
        self.viewport.set_destination(self.size.0 as i32, self.size.1 as i32);
        self.surface.attach(Some(&shm.buffer), 0, 0);
        self.surface.damage_buffer(0, 0, width as i32, height as i32);
        self.surface.commit();
        self.shm = Some(shm);
    }

    /// Hand the picture to the compositor as something being dragged.
    fn start_drag(&mut self, serial: u32, qh: &QueueHandle<Self>) {
        let source = self.sources.create_data_source(qh, ());
        for kind in KINDS {
            source.offer(kind.into());
        }
        source.set_actions(DndAction::Copy);
        let icon = self.compositor.create_surface(qh, ());
        let viewport = self.viewporter.get_viewport(&icon, qh, ());
        self.device
            .start_drag(Some(&source), &self.surface, Some(&icon), serial);
        // The same small picture follows the pointer, held at its middle.
        if let Some(shm) = &self.shm {
            let (w, h) = (self.size.0 as i32, self.size.1 as i32);
            icon.attach(Some(&shm.buffer), 0, 0);
            if icon.version() >= 5 {
                icon.offset(-w / 2, -h / 2);
            }
            viewport.set_destination(w, h);
            icon.damage_buffer(0, 0, i32::MAX, i32::MAX);
            icon.commit();
        }
        self.drag = Some((source, icon, viewport));
    }

    fn end_drag(&mut self) {
        if let Some((source, icon, viewport)) = self.drag.take() {
            source.destroy();
            viewport.destroy();
            icon.destroy();
        }
        self.press = None;
    }
}

/// Show the picture in the corner until it has been used or its time is up.
pub fn show(file: &Path) -> Res<()> {
    // Not a picture, or not finished yet: nothing to show.
    let Ok(picture) = load(file) else {
        return Ok(());
    };
    let (_, inner) = fit(picture.1, picture.2);
    let size = (inner.0 + 2 * FRAME, inner.1 + 2 * FRAME);

    // Only one at a time: the one that is up leaves when somebody connects.
    let socket = thumb_socket()?;
    let _ = UnixStream::connect(&socket);
    let _ = fs::remove_file(&socket);
    let replaced = UnixListener::bind(&socket)?;
    replaced.set_nonblocking(true)?;

    let conn = Connection::connect_to_env()?;
    let (globals, mut queue) = registry_queue_init::<Thumb>(&conn)?;
    let qh = queue.handle();
    let compositor: WlCompositor = globals.bind(&qh, 4..=6, ())?;
    let layers: ZwlrLayerShellV1 = globals.bind(&qh, 1..=4, ())?;
    let viewporter: WpViewporter = globals.bind(&qh, 1..=1, ())?;
    let sources: WlDataDeviceManager = globals.bind(&qh, 3..=3, ())?;
    let seat: WlSeat = globals.bind(&qh, 5..=8, ())?;
    let surface = compositor.create_surface(&qh, ());
    let viewport = viewporter.get_viewport(&surface, &qh, ());
    // No monitor named: the compositor puts it where the user is working.
    let layer = layers.get_layer_surface(&surface, None, Layer::Overlay, "screenshot-thumbnail".into(), &qh, ());
    layer.set_anchor(Anchor::Bottom | Anchor::Right);
    layer.set_size(size.0, size.1);
    layer.set_margin(0, GAP, GAP, 0);
    // -1: counted from the edge of the monitor, not from what bars leave free.
    layer.set_exclusive_zone(-1);
    surface.commit();
    let mut thumb = Thumb {
        file: file.to_path_buf(),
        picture,
        size,
        shm_global: globals.bind(&qh, 1..=1, ())?,
        shapes: globals.bind(&qh, 1..=1, ()).ok(),
        device: sources.get_data_device(&seat, &qh, ()),
        compositor,
        viewporter,
        sources,
        pointer: None,
        surface,
        layer,
        viewport,
        shm: None,
        scale: 1,
        configured: false,
        at: None,
        press: None,
        drag: None,
        writers: Vec::new(),
        until: Instant::now() + LIFE,
        open: false,
        save: false,
        done: false,
    };
    loop {
        queue.dispatch_pending(&mut thumb)?;
        let idle = thumb.at.is_none() && thumb.drag.is_none();
        let left = thumb.until.saturating_duration_since(Instant::now());
        if thumb.done || replaced.accept().is_ok() || (idle && left.is_zero()) {
            break;
        }
        queue.flush()?;
        // Sleep until the compositor or a newer picture has something to say, or until the
        // time is up.
        let Some(reading) = queue.prepare_read() else {
            continue;
        };
        let wait = if idle { left } else { LIFE };
        let wait = Timespec {
            tv_sec: wait.as_secs() as i64,
            tv_nsec: wait.subsec_nanos().into(),
        };
        let backend = conn.backend();
        let display = backend.poll_fd();
        let mut fds = [
            PollFd::new(&display, PollFlags::IN),
            PollFd::new(&replaced, PollFlags::IN),
        ];
        let _ = poll(&mut fds, Some(&wait));
        if fds[0].revents().contains(PollFlags::IN) {
            reading.read()?;
        }
    }
    thumb.layer.destroy();
    thumb.surface.destroy();
    let _ = queue.flush();
    // Whoever took the drop may still be reading the picture.
    for writer in thumb.writers.drain(..) {
        let _ = writer.join();
    }
    if thumb.save {
        let dir = kept_folder()?;
        fs::create_dir_all(&dir)?;
        let kept = dir.join(file.file_name().ok_or("the picture has no name")?);
        // Moving fails between two disks; copying works everywhere.
        if fs::rename(file, &kept).is_err() {
            fs::copy(file, &kept)?;
            let _ = fs::remove_file(file);
        }
        notify("Screenshot saved", &kept.display().to_string());
    }
    if thumb.open {
        Command::new("xdg-open")
            .arg(file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
    }
    Ok(())
}

impl Dispatch<WlSurface, ()> for Thumb {
    fn event(
        state: &mut Self,
        _: &WlSurface,
        event: wl_surface::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_surface::Event::PreferredBufferScale { factor } = event
            && factor as u32 != state.scale
            && factor > 0
        {
            state.scale = factor as u32;
            if state.configured {
                state.draw(qh);
            }
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, ()> for Thumb {
    fn event(
        state: &mut Self,
        layer: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure { serial, .. } => {
                layer.ack_configure(serial);
                state.configured = true;
                state.draw(qh);
            }
            zwlr_layer_surface_v1::Event::Closed => state.done = true,
            _ => {}
        }
    }
}

impl Dispatch<WlSeat, ()> for Thumb {
    fn event(state: &mut Self, seat: &WlSeat, event: wl_seat::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(has),
        } = event
            && has.contains(Capability::Pointer)
            && state.pointer.is_none()
        {
            state.pointer = Some(seat.get_pointer(qh, ()));
        }
    }
}

impl Dispatch<WlPointer, ()> for Thumb {
    fn event(
        state: &mut Self,
        pointer: &WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                serial,
                surface_x,
                surface_y,
                ..
            } => {
                state.at = Some((surface_x, surface_y));
                if let Some(shapes) = &state.shapes {
                    let device = shapes.get_pointer(pointer, qh, ());
                    device.set_shape(serial, Shape::Grab);
                    device.destroy();
                }
            }
            wl_pointer::Event::Leave { .. } => {
                state.at = None;
                if state.drag.is_none() {
                    state.press = None;
                }
                state.until = state.until.max(Instant::now() + LINGER);
            }
            wl_pointer::Event::Motion {
                surface_x, surface_y, ..
            } => {
                state.at = Some((surface_x, surface_y));
                if let Some((serial, x, y)) = state.press
                    && state.drag.is_none()
                    && (surface_x - x).hypot(surface_y - y) > DRAG
                {
                    state.start_drag(serial, qh);
                }
            }
            wl_pointer::Event::Button {
                serial,
                button,
                state: WEnum::Value(pressed),
                ..
            } => match (button, pressed) {
                (BTN_LEFT, ButtonState::Pressed) => {
                    state.press = state.at.map(|(x, y)| (serial, x, y));
                }
                (BTN_LEFT, ButtonState::Released) => {
                    if let Some((_, x, y)) = state.press.take()
                        && state.drag.is_none()
                    {
                        // On the round button it is kept, anywhere else it is opened.
                        let (cx, cy) = state.save_at();
                        let on_save = (x as f32 - cx).hypot(y as f32 - cy) <= SAVE + 2.0;
                        (state.save, state.open, state.done) = (on_save, !on_save, true);
                    }
                }
                (_, ButtonState::Pressed) => state.done = true,
                _ => {}
            },
            _ => {}
        }
    }
}

impl Dispatch<WlDataSource, ()> for Thumb {
    fn event(
        state: &mut Self,
        _: &WlDataSource,
        event: wl_data_source::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_source::Event::Send { mime_type, fd } => {
                let data = match mime_type.as_str() {
                    "text/uri-list" => address(&state.file).into_bytes(),
                    "image/png" => fs::read(&state.file).unwrap_or_default(),
                    _ => state.file.as_os_str().as_bytes().to_vec(),
                };
                // The reader takes its time; the picture must not freeze meanwhile.
                state.writers.push(spawn(move || {
                    let _ = File::from(fd).write_all(&data);
                }));
            }
            // Dropped where nothing wanted it: stay a little longer for another try.
            wl_data_source::Event::Cancelled => {
                state.end_drag();
                state.until = Instant::now() + LINGER;
            }
            wl_data_source::Event::DndFinished => {
                state.end_drag();
                state.done = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<WlDataDevice, ()> for Thumb {
    fn event(
        _: &mut Self,
        _: &WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // What other programs offer is of no interest here.
        if let wl_data_device::Event::DataOffer { id } = event {
            id.destroy();
        }
    }

    event_created_child!(Thumb, WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, ()),
    ]);
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Thumb {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(Thumb: WlCompositor);
delegate_noop!(Thumb: WpViewporter);
delegate_noop!(Thumb: WpViewport);
delegate_noop!(Thumb: WlShmPool);
delegate_noop!(Thumb: ZwlrLayerShellV1);
delegate_noop!(Thumb: WlDataDeviceManager);
delegate_noop!(Thumb: WpCursorShapeManagerV1);
delegate_noop!(Thumb: WpCursorShapeDeviceV1);
delegate_noop!(Thumb: ignore WlShm);
delegate_noop!(Thumb: ignore WlBuffer);
delegate_noop!(Thumb: ignore WlDataOffer);

#[test]
fn a_picture_keeps_its_shape_unless_it_is_very_slim() {
    assert_eq!(fit(100, 50), ((100, 50), (100, 50)));
    assert_eq!(fit(3840, 2160), ((3840, 2160), (240, 135)));
    assert_eq!(fit(1000, 600), ((1000, 600), (240, 144)));
    // A long screenshot shows its first four widths.
    assert_eq!(fit(1000, 9000), ((1000, 4000), (75, 300)));
    assert_eq!(fit(9000, 100), ((400, 100), (240, 60)));
}

#[test]
fn a_path_becomes_an_address() {
    assert_eq!(
        address(Path::new("/a b/2026-12-30 long.png")),
        "file:///a%20b/2026-12-30%20long.png\r\n"
    );
}
