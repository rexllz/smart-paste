//! The Wayland side: let the user drag a rectangle over a frozen picture of the screen,
//! offer the long picture on a small bar of buttons, copy a rectangle from the live screen,
//! and move the pointer and turn the wheel.
use super::stitch::Frame;
use crate::Res;
use rustix::{
    fs::{MemfdFlags, ftruncate, memfd_create},
    mm::{MapFlags, ProtFlags, mmap, munmap},
    time::{ClockId, clock_gettime},
};
use std::{
    os::fd::AsFd,
    ptr::null_mut,
    slice,
    thread::sleep,
    time::{Duration, Instant},
};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{
        wl_buffer::WlBuffer,
        wl_callback::{self, WlCallback},
        wl_compositor::WlCompositor,
        wl_keyboard::{self, KeyState, WlKeyboard},
        wl_output::{self, WlOutput},
        wl_pointer::{self, Axis, AxisSource, ButtonState, WlPointer},
        wl_region::WlRegion,
        wl_registry,
        wl_seat::{self, Capability, WlSeat},
        wl_shm::{Format, WlShm},
        wl_shm_pool::WlShmPool,
        wl_surface::WlSurface,
    },
};
use wayland_protocols::wp::cursor_shape::v1::client::{
    wp_cursor_shape_device_v1::{Shape, WpCursorShapeDeviceV1},
    wp_cursor_shape_manager_v1::WpCursorShapeManagerV1,
};
use wayland_protocols::wp::viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter};
use wayland_protocols_wlr::{
    layer_shell::v1::client::{
        zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
        zwlr_layer_surface_v1::{self, Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1},
    },
    screencopy::v1::client::{
        zwlr_screencopy_frame_v1::{self, Flags, ZwlrScreencopyFrameV1},
        zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
    },
    virtual_pointer::v1::client::{
        zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1, zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
    },
};

// Linux input event codes, as wl_pointer and wl_keyboard send them.
pub(crate) const BTN_LEFT: u32 = 0x110;
const KEY_ESC: u32 = 1;
/// A drag smaller than this on either side is a stray click, not a selection.
const MIN_SIDE: i32 = 16;
/// The frozen screen is darkened to this share outside the rectangle.
const DIM: u32 = 60;
/// White outline of the rectangle, ARGB.
const EDGE: u32 = 0xffff_ffff;
/// Black that darkens the live screen behind it as much as `DIM` darkens the frozen one.
const LIVE_DIM: u32 = ((100 - DIM) * 255 / 100) << 24;
/// Width of the rectangle's outline, in logical pixels.
const OUTLINE: f64 = 1.5;
/// The bar of buttons, in logical pixels: size of one button, and the space kept between
/// the bar and the rectangle.
const BUTTON: (i32, i32) = (44, 36);
const BAR_GAP: i32 = 8;
// Bar colors, as red, green and blue with an opacity.
const BAR_BACK: ([f32; 3], f32) = ([0.11, 0.11, 0.12], 0.92);
const BAR_HOVER: ([f32; 3], f32) = ([1.0, 1.0, 1.0], 0.16);
const BAR_ICON: ([f32; 3], f32) = ([1.0, 1.0, 1.0], 1.0);

// Layer surfaces are told apart by a number: the overlays use their index.
const BAR: usize = usize::MAX;
const VEIL: usize = usize::MAX - 1;
const PANEL: usize = usize::MAX - 2;

/// The preview of the long picture, in logical pixels: its widest and narrowest useful
/// width, and the dark margin around the picture.
const PANEL_WIDTH: (i32, i32) = (220, 90);
const PANEL_PAD: i32 = 3;
/// Dark backdrop of the preview, ARGB with the colors already scaled by the opacity.
const PANEL_BACK: u32 = 0xeb1a_1a1c;

/// What a button on the bar does.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Button {
    /// Scroll down and join one long picture.
    Down,
    /// The same to the right.
    Right,
    /// The screenshot is all that was wanted: put the bar away.
    Done,
}

/// Shared memory that the compositor can read (the overlay) or fill (a screen copy).
pub(crate) struct Shm {
    ptr: *mut u8,
    len: usize,
    pool: WlShmPool,
    pub(crate) buffer: WlBuffer,
}

impl Shm {
    pub(crate) fn new<D>(shm: &WlShm, qh: &QueueHandle<D>, w: u32, h: u32, stride: u32, format: Format) -> Res<Self>
    where
        D: Dispatch<WlShmPool, ()> + Dispatch<WlBuffer, ()> + 'static,
    {
        let len = stride as usize * h as usize;
        let fd = memfd_create(c"smart-paste", MemfdFlags::CLOEXEC)?;
        ftruncate(&fd, len as u64)?;
        // SAFETY: a new shared mapping of our own file, unmapped in `drop`.
        let ptr = unsafe {
            mmap(
                null_mut(),
                len,
                ProtFlags::READ | ProtFlags::WRITE,
                MapFlags::SHARED,
                &fd,
                0,
            )?
        };
        let pool = shm.create_pool(fd.as_fd(), len as i32, qh, ());
        let buffer = pool.create_buffer(0, w as i32, h as i32, stride as i32, format, qh, ());
        Ok(Self {
            ptr: ptr.cast(),
            len,
            pool,
            buffer,
        })
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: `ptr` maps `len` bytes for as long as `self` lives.
        unsafe { slice::from_raw_parts(self.ptr, self.len) }
    }

    pub(crate) fn pixels(&mut self) -> &mut [u32] {
        // SAFETY: as above; the mapping is page aligned and `len` is a multiple of four.
        unsafe { slice::from_raw_parts_mut(self.ptr.cast(), self.len / 4) }
    }
}

impl Drop for Shm {
    fn drop(&mut self) {
        self.buffer.destroy();
        self.pool.destroy();
        // SAFETY: the mapping from `new`, not used after this.
        let _ = unsafe { munmap(self.ptr.cast(), self.len) };
    }
}

/// The layer that covers one monitor while the user drags. It shows the screen as it was
/// when the tool started, so menus that close when focus moves can still be captured.
struct Overlay {
    output: WlOutput,
    surface: WlSurface,
    layer: ZwlrLayerSurfaceV1,
    viewport: WpViewport,
    /// Size in logical pixels, as the pointer reports positions.
    size: (u32, u32),
    /// The frozen screen in real pixels, as ARGB, plain and darkened.
    frozen: (u32, u32),
    plain: Vec<u32>,
    dark: Vec<u32>,
    shm: Option<Shm>,
    /// The buffer holds the darkened screen, plus this rectangle if any.
    painted: bool,
    drawn: Option<[usize; 4]>,
}

impl Overlay {
    /// Logical rectangle to real pixels.
    fn real(&self, rect: [i32; 4]) -> [usize; 4] {
        let scale = |v: i32, logical: u32, real: u32| {
            (f64::from(v) * f64::from(real) / f64::from(logical.max(1))).round() as usize
        };
        let [left, top, right, bottom] = rect;
        [
            scale(left, self.size.0, self.frozen.0),
            scale(top, self.size.1, self.frozen.1),
            scale(right, self.size.0, self.frozen.0).min(self.frozen.0 as usize),
            scale(bottom, self.size.1, self.frozen.1).min(self.frozen.1 as usize),
        ]
    }

    /// Cut the rectangle out of the frozen screen.
    fn crop(&self, rect: [i32; 4]) -> Frame {
        let [left, top, right, bottom] = self.real(rect);
        let mut px = Vec::with_capacity((right - left) * (bottom - top) * 3);
        for y in top..bottom {
            for &pixel in &self.plain[y * self.frozen.0 as usize..][left..right] {
                px.extend_from_slice(&[(pixel >> 16) as u8, (pixel >> 8) as u8, pixel as u8]);
            }
        }
        Frame {
            w: right - left,
            h: bottom - top,
            px,
        }
    }
}

/// The small bar of buttons next to the rectangle.
struct Bar {
    surface: WlSurface,
    layer: ZwlrLayerSurfaceV1,
    viewport: WpViewport,
    shm: Option<Shm>,
    /// Real pixels per logical pixel.
    scale: f64,
    /// Where the bar sits on the monitor, in logical pixels.
    origin: (i32, i32),
    buttons: Vec<Button>,
    /// Position of the pointer on the bar, while it is there.
    pointer: Option<(f64, f64)>,
    /// The button that was pressed, and where on the monitor.
    clicked: Option<(Button, (f64, f64))>,
    /// The mouse button was let go again, or pressed a second time.
    released: bool,
    /// Drawn as nothing: it sits inside the area that is being copied, where it would end
    /// up in the picture, but it still has to be there to see the mouse button come up.
    ghost: bool,
}

impl Bar {
    fn size(&self) -> (i32, i32) {
        (BUTTON.0 * self.buttons.len() as i32, BUTTON.1)
    }

    fn hovered(&self) -> Option<usize> {
        let (x, _) = self.pointer?;
        Some(((x / f64::from(BUTTON.0)) as usize).min(self.buttons.len().saturating_sub(1)))
    }

    fn draw(&mut self) {
        let (w, h) = self.size();
        let (hovered, scale) = (self.hovered(), self.scale as f32);
        let (width, height) = (
            (f64::from(w) * self.scale).round() as usize,
            (f64::from(h) * self.scale).round() as usize,
        );
        let Some(shm) = &mut self.shm else { return };
        let pixels = shm.pixels();
        let (bw, bh) = (BUTTON.0 as f32, BUTTON.1 as f32);
        for (i, pixel) in pixels.iter_mut().enumerate().take(width * height) {
            // Four by four samples per pixel smooth the edges of the shapes.
            let mut sum = [0.0f32; 4];
            for sample in 0..16 {
                let x = ((i % width) as f32 + (sample % 4) as f32 / 4.0 + 0.125) / scale;
                let y = ((i / width) as f32 + (sample / 4) as f32 / 4.0 + 0.125) / scale;
                // Red, green, blue and opacity of this sample, each shape laid over the last.
                let mut color = [0.0f32; 4];
                let mut over = |inside: bool, (rgb, alpha): ([f32; 3], f32)| {
                    if inside {
                        for c in 0..3 {
                            color[c] = rgb[c] * alpha + color[c] * (1.0 - alpha);
                        }
                        color[3] = alpha + color[3] * (1.0 - alpha);
                    }
                };
                let on_bar = rounded(x, y, 0.0, 0.0, w as f32, h as f32, h as f32 / 2.0);
                over(on_bar, BAR_BACK);
                let k = ((x / bw) as usize).min(self.buttons.len() - 1);
                let left = k as f32 * bw;
                let lit = hovered == Some(k) && rounded(x, y, left + 3.0, 3.0, bw - 6.0, bh - 6.0, bh / 2.0 - 3.0);
                over(lit, BAR_HOVER);
                // The icon is drawn around the middle of its button, 16 units across. It
                // only shows on the bar, never past its rounded ends.
                let (u, v) = (x - left - bw / 2.0, y - bh / 2.0);
                over(on_bar && icon(self.buttons[k], u, v), BAR_ICON);
                for c in 0..4 {
                    sum[c] += color[c];
                }
            }
            let color = sum;
            let byte = |c: f32| (c / 16.0 * 255.0).round() as u8;
            *pixel = u32::from_be_bytes([byte(color[3]), byte(color[0]), byte(color[1]), byte(color[2])]);
        }
        if self.ghost {
            shm.pixels().fill(0);
        }
        self.surface.attach(Some(&shm.buffer), 0, 0);
        self.surface.damage_buffer(0, 0, width as i32, height as i32);
        self.surface.commit();
    }
}

/// Is the point inside the rectangle with rounded corners?
pub(crate) fn rounded(x: f32, y: f32, left: f32, top: f32, w: f32, h: f32, radius: f32) -> bool {
    let (dx, dy) = (
        (x - left - w / 2.0).abs() - (w / 2.0 - radius),
        (y - top - h / 2.0).abs() - (h / 2.0 - radius),
    );
    dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) <= radius
}

/// Is the point, counted from the middle of the button, part of the icon?
pub(crate) fn icon(button: Button, u: f32, v: f32) -> bool {
    // An arrow pointing down: a stem, a head, and the line it leaves behind.
    let arrow = |u: f32, v: f32| {
        let stem = u.abs() <= 1.0 && (-4.5..=3.0).contains(&v);
        let head = (1.0..=6.5).contains(&v) && u.abs() <= 6.5 - v;
        let line = u.abs() <= 6.0 && (-8.0..=-6.5).contains(&v);
        stem || head || line
    };
    match button {
        Button::Down => arrow(u, v),
        Button::Right => arrow(v, u),
        // A check mark: two strokes that meet at the bottom.
        Button::Done => {
            let stroke = |(ax, ay): (f32, f32), (bx, by): (f32, f32)| {
                let (dx, dy) = (bx - ax, by - ay);
                let along = (((u - ax) * dx + (v - ay) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
                (u - ax - along * dx).hypot(v - ay - along * dy) <= 1.1
            };
            stroke((-5.5, -0.5), (-2.0, 3.0)) || stroke((-2.0, 3.0), (5.0, -4.0))
        }
    }
}

/// Where to put a bar of this size: outside the rectangle, so that it is not in the picture.
/// Below it first, then above, right and left. `None` if the rectangle leaves no room.
fn beside([left, top, right, bottom]: [i32; 4], (w, h): (i32, i32), screen: (i32, i32)) -> Option<(i32, i32)> {
    let across = (right - w).clamp(0, (screen.0 - w).max(0));
    let down = (bottom - h).clamp(0, (screen.1 - h).max(0));
    if bottom + BAR_GAP + h <= screen.1 {
        Some((across, bottom + BAR_GAP))
    } else if top - BAR_GAP - h >= 0 {
        Some((across, top - BAR_GAP - h))
    } else if right + BAR_GAP + w <= screen.0 {
        Some((right + BAR_GAP, down))
    } else if left - BAR_GAP - w >= 0 {
        Some((left - BAR_GAP - w, down))
    } else {
        None
    }
}

/// Shown while a long picture scrolls: darkens the screen around the rectangle and
/// outlines it, and lets every pointer event through.
struct Veil {
    surface: WlSurface,
    layer: ZwlrLayerSurfaceV1,
    viewport: WpViewport,
    shm: Option<Shm>,
    /// Size of the monitor in real pixels.
    real: (u32, u32),
    /// The see-through rectangle in real pixels, and the width of its outline.
    hole: [usize; 4],
    line: usize,
}

/// Shows the long picture as it grows, beside the rectangle, so it is clear what has been
/// captured. Lets every pointer event through.
struct Panel {
    surface: WlSurface,
    layer: ZwlrLayerSurfaceV1,
    viewport: WpViewport,
    shm: Option<Shm>,
    /// Real pixels per logical pixel, and the size in real pixels.
    scale: f64,
    real: (usize, usize),
}

/// Where the preview goes: a column beside the rectangle, right of it first, as left,
/// top, width and height. It ends above the bar, given as left, top and width, if that
/// sits in the same column. `None` if neither side has room.
fn column([left, _, right, _]: [i32; 4], bar: Option<[i32; 3]>, screen: (i32, i32)) -> Option<[i32; 4]> {
    let fit = |room: i32| (room - 2 * BAR_GAP).min(PANEL_WIDTH.0);
    let (after, before) = (fit(screen.0 - right), fit(left));
    let (x, w) = if after >= PANEL_WIDTH.1 {
        (right + BAR_GAP, after)
    } else if before >= PANEL_WIDTH.1 {
        (left - BAR_GAP - before, before)
    } else {
        return None;
    };
    let bottom = match bar {
        Some([bar_x, bar_y, bar_w]) if bar_x < x + w && bar_x + bar_w > x => bar_y - BAR_GAP,
        _ => screen.1 - BAR_GAP,
    };
    (bottom - BAR_GAP >= PANEL_WIDTH.1).then_some([x, BAR_GAP, w, bottom - BAR_GAP])
}

/// A rectangle on one monitor, in that monitor's logical pixels.
#[derive(Clone)]
pub struct Area {
    pub output: WlOutput,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// The result of a drag.
pub struct Picked {
    pub area: Area,
    /// The area as it looked when the tool started.
    pub still: Frame,
    /// Size of the monitor in logical and in real pixels.
    screen: (u32, u32),
    real: (u32, u32),
    hole: [usize; 4],
}

#[derive(Default)]
struct Shot {
    layout: Option<(Format, u32, u32, u32)>,
    shm: Option<Shm>,
    upside_down: bool,
    done: bool,
    error: Option<String>,
}

struct State {
    shm: WlShm,
    cursor_shapes: Option<WpCursorShapeManagerV1>,
    pointer: Option<WlPointer>,
    keyboard: Option<WlKeyboard>,
    outputs: Vec<(WlOutput, String)>,
    overlays: Vec<Overlay>,
    /// Overlay under the pointer and the position on it.
    at: Option<(usize, f64, f64)>,
    /// Where the drag started.
    from: Option<(usize, f64, f64)>,
    dirty: bool,
    /// A drawing was sent and the compositor has not shown it yet.
    waiting: bool,
    /// `Some(None)` once the user cancelled, `Some(overlay, rectangle)` once they let go.
    picked: Option<Option<(usize, [i32; 4])>>,
    bar: Option<Bar>,
    /// A key was pressed while the bar was on offer.
    closed: bool,
    /// Time stamp of the button release that we sent ourselves.
    ours: Option<u32>,
    veil: Option<Veil>,
    panel: Option<Panel>,
    shot: Shot,
}

pub struct Screen {
    queue: EventQueue<State>,
    state: State,
    compositor: WlCompositor,
    layers: ZwlrLayerShellV1,
    viewporter: WpViewporter,
    copier: ZwlrScreencopyManagerV1,
    wheel: ZwlrVirtualPointerV1,
    /// Middle of the area that is scrolled, where the wheel has to be turned, and where
    /// the pointer rests meanwhile. Both on the monitor, in logical pixels.
    middle: (f64, f64),
    rest: Option<(f64, f64)>,
}

impl Screen {
    pub fn connect() -> Res<Self> {
        let connection = Connection::connect_to_env()?;
        let (globals, mut queue) = registry_queue_init::<State>(&connection)?;
        let qh = queue.handle();
        let outputs = globals.contents().with_list(|list| {
            let outputs = list
                .iter()
                .filter(|global| global.interface == WlOutput::interface().name);
            // Version 4 adds the name; older compositors leave it empty.
            outputs
                .map(|g| {
                    (
                        globals.registry().bind(g.name, g.version.min(4), &qh, ()),
                        String::new(),
                    )
                })
                .collect()
        });
        let _: WlSeat = globals.bind(&qh, 5..=8, ())?;
        let mut state = State {
            shm: globals.bind(&qh, 1..=1, ())?,
            cursor_shapes: globals.bind(&qh, 1..=1, ()).ok(),
            pointer: None,
            keyboard: None,
            outputs,
            overlays: Vec::new(),
            at: None,
            from: None,
            dirty: false,
            waiting: false,
            picked: None,
            bar: None,
            ours: None,
            closed: false,
            veil: None,
            panel: None,
            shot: Shot::default(),
        };
        let wheels: ZwlrVirtualPointerManagerV1 = globals.bind(&qh, 1..=2, ())?;
        let screen = Self {
            compositor: globals.bind(&qh, 4..=6, ())?,
            layers: globals.bind(&qh, 1..=4, ())?,
            viewporter: globals.bind(&qh, 1..=1, ())?,
            copier: globals.bind(&qh, 1..=3, ())?,
            wheel: wheels.create_virtual_pointer(None, &qh, ()),
            middle: (0.0, 0.0),
            rest: None,
            queue: {
                queue.roundtrip(&mut state)?;
                queue
            },
            state,
        };
        Ok(screen)
    }

    /// The monitor, if there is only one.
    pub fn only_output(&self) -> Option<WlOutput> {
        match &self.state.outputs[..] {
            [(output, _)] => Some(output.clone()),
            _ => None,
        }
    }

    /// The monitor with this connector name, such as `DP-1`.
    pub fn output(&self, name: &str) -> Option<WlOutput> {
        self.state
            .outputs
            .iter()
            .find(|(_, known)| known == name)
            .map(|(output, _)| output.clone())
    }

    /// Freeze every monitor and let the user drag a rectangle. `None` if they cancel with
    /// Escape, another mouse button, or a plain click.
    pub fn pick(&mut self) -> Res<Option<Picked>> {
        let qh = self.queue.handle();
        let outputs: Vec<WlOutput> = self.state.outputs.iter().map(|(output, _)| output.clone()).collect();
        for (i, output) in outputs.into_iter().enumerate() {
            let frame = self.capture(&output, None)?;
            let plain: Vec<u32> = frame
                .px
                .as_chunks::<3>()
                .0
                .iter()
                .map(|&[r, g, b]| u32::from_be_bytes([0xff, r, g, b]))
                .collect();
            let dark = plain
                .iter()
                .map(|pixel| {
                    let [_, r, g, b] = pixel.to_be_bytes().map(|c| (u32::from(c) * DIM / 100) as u8);
                    u32::from_be_bytes([0xff, r, g, b])
                })
                .collect();
            let surface = self.compositor.create_surface(&qh, ());
            let viewport = self.viewporter.get_viewport(&surface, &qh, ());
            let layer =
                self.layers
                    .get_layer_surface(&surface, Some(&output), Layer::Overlay, "selection".into(), &qh, i);
            layer.set_anchor(Anchor::all());
            // -1: also cover the bar, so the rectangle can reach every edge.
            layer.set_exclusive_zone(-1);
            layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
            surface.commit();
            self.state.overlays.push(Overlay {
                output,
                surface,
                layer,
                viewport,
                size: (0, 0),
                frozen: (frame.w as u32, frame.h as u32),
                plain,
                dark,
                shm: None,
                painted: false,
                drawn: None,
            });
        }
        while self.state.picked.is_none() {
            self.queue.blocking_dispatch(&mut self.state)?;
        }
        let picked = self.state.picked.take().flatten().map(|(i, rect)| {
            let overlay = &self.state.overlays[i];
            let [left, top, right, bottom] = rect;
            Picked {
                area: Area {
                    output: overlay.output.clone(),
                    x: left,
                    y: top,
                    w: right - left,
                    h: bottom - top,
                },
                still: overlay.crop(rect),
                screen: overlay.size,
                real: overlay.frozen,
                hole: overlay.real(rect),
            }
        });
        for overlay in self.state.overlays.drain(..) {
            overlay.viewport.destroy();
            overlay.layer.destroy();
            overlay.surface.destroy();
        }
        (self.state.at, self.state.from) = (None, None);
        self.queue.roundtrip(&mut self.state)?;
        Ok(picked)
    }

    /// Show a bar with these buttons next to the rectangle and wait for a click. `None`
    /// when `wait` passes without the pointer on the bar, when `ended` says so, or when the
    /// rectangle leaves no room and the bar may not cover it.
    pub fn choose(&mut self, picked: &Picked, buttons: &[Button], wait: Duration) -> Res<Option<(Button, (f64, f64))>> {
        self.hide_bar()?;
        let qh = self.queue.handle();
        let area = &picked.area;
        let rect = [area.x, area.y, area.x + area.w, area.y + area.h];
        let size = (BUTTON.0 * buttons.len() as i32, BUTTON.1);
        let screen = (picked.screen.0 as i32, picked.screen.1 as i32);
        // With no room beside it, the bar goes into the corner of the rectangle.
        let inside = (rect[2] - size.0 - BAR_GAP, rect[3] - size.1 - BAR_GAP);
        let origin = beside(rect, size, screen).unwrap_or(inside);
        let surface = self.compositor.create_surface(&qh, ());
        let viewport = self.viewporter.get_viewport(&surface, &qh, ());
        let layer = self.layers.get_layer_surface(
            &surface,
            Some(&area.output),
            Layer::Overlay,
            "selection".into(),
            &qh,
            BAR,
        );
        layer.set_anchor(Anchor::Top | Anchor::Left);
        layer.set_size(size.0 as u32, size.1 as u32);
        layer.set_margin(origin.1, 0, 0, origin.0);
        // -1: place it on the monitor as a whole, not on what the bar leaves free.
        layer.set_exclusive_zone(-1);
        // The keyboard comes here, so that a key can put the bar away.
        layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
        surface.commit();
        self.state.closed = false;
        self.state.bar = Some(Bar {
            surface,
            layer,
            viewport,
            shm: None,
            scale: f64::from(picked.real.0) / f64::from(picked.screen.0.max(1)),
            origin,
            buttons: buttons.to_vec(),
            pointer: None,
            clicked: None,
            released: false,
            ghost: false,
        });
        let start = Instant::now();
        loop {
            self.queue.roundtrip(&mut self.state)?;
            let Some(bar) = &self.state.bar else {
                return Ok(None);
            };
            if bar.clicked.is_some() {
                return Ok(bar.clicked);
            }
            if self.state.closed || (bar.pointer.is_none() && start.elapsed() > wait) {
                return Ok(None);
            }
            sleep(Duration::from_millis(15));
        }
    }

    /// Was a button on the bar clicked? For a bar that `choose` did not wait for.
    /// Has the mouse button that started the long picture come up again?
    pub fn released(&mut self) -> Res<bool> {
        self.queue.roundtrip(&mut self.state)?;
        Ok(self.state.bar.as_ref().is_some_and(|bar| bar.released))
    }

    fn hide_bar(&mut self) -> Res<()> {
        if let Some(bar) = self.state.bar.take() {
            bar.viewport.destroy();
            bar.layer.destroy();
            bar.surface.destroy();
            self.queue.roundtrip(&mut self.state)?;
        }
        Ok(())
    }

    /// Darken the screen around the rectangle and keep its outline, so that it stays clear
    /// what was captured. Pointer and wheel pass through it.
    pub fn highlight(&mut self, picked: &Picked) -> Res<()> {
        let qh = self.queue.handle();
        let area = &picked.area;
        let surface = self.compositor.create_surface(&qh, ());
        let viewport = self.viewporter.get_viewport(&surface, &qh, ());
        let layer = self.layers.get_layer_surface(
            &surface,
            Some(&area.output),
            Layer::Overlay,
            "selection".into(),
            &qh,
            VEIL,
        );
        layer.set_anchor(Anchor::all());
        layer.set_exclusive_zone(-1);
        // An empty input region: the pointer and the wheel go to the windows below.
        let region = self.compositor.create_region(&qh, ());
        surface.set_input_region(Some(&region));
        region.destroy();
        surface.commit();
        let line = (OUTLINE * f64::from(picked.real.0) / f64::from(picked.screen.0.max(1))).ceil() as usize;
        self.state.veil = Some(Veil {
            surface,
            layer,
            viewport,
            shm: None,
            real: picked.real,
            hole: picked.hole,
            line,
        });
        // Wait until the veil is on the screen, so that it does not appear mid-picture.
        self.state.waiting = true;
        let start = Instant::now();
        while self.state.waiting && start.elapsed() < Duration::from_millis(500) {
            self.queue.roundtrip(&mut self.state)?;
            sleep(Duration::from_millis(5));
        }
        Ok(())
    }

    /// Start the long picture. The pointer, which is at `from` on the monitor, stays on the
    /// held button; the wheel is turned in the middle of the rectangle.
    pub fn begin(&mut self, picked: &Picked, from: (f64, f64)) -> Res<()> {
        let area = &picked.area;
        let middle = (
            f64::from(area.x) + f64::from(area.w) / 2.0,
            f64::from(area.y) + f64::from(area.h) / 2.0,
        );
        (self.middle, self.rest) = (middle, Some(from));
        // The pressed mouse button ties the pointer to the bar, wheel included. Letting it
        // go on the user's behalf frees the wheel; the bar then still sees the real button
        // come up, which ends the long picture. The time stamp tells the two apart.
        let mark = now().wrapping_add(OURS);
        self.state.ours = Some(mark);
        self.wheel.button(mark, BTN_LEFT, ButtonState::Released);
        self.wheel.frame();
        if let Some(bar) = &mut self.state.bar {
            let (w, h) = bar.size();
            // The window in the rectangle gets the keyboard back while it is scrolled.
            bar.layer.set_keyboard_interactivity(KeyboardInteractivity::None);
            bar.ghost = bar.origin.0 < area.x + area.w
                && bar.origin.0 + w > area.x
                && bar.origin.1 < area.y + area.h
                && bar.origin.1 + h > area.y;
            bar.draw();
        }
        self.queue.roundtrip(&mut self.state)?;
        Ok(())
    }

    /// Open the preview of the long picture beside the rectangle, if there is room. It
    /// keeps clear of the bar.
    pub fn open_preview(&mut self, picked: &Picked) -> Res<()> {
        let qh = self.queue.handle();
        let area = &picked.area;
        let rect = [area.x, area.y, area.x + area.w, area.y + area.h];
        let screen = (picked.screen.0 as i32, picked.screen.1 as i32);
        let bar = self
            .state
            .bar
            .as_ref()
            .map(|bar| [bar.origin.0, bar.origin.1, bar.size().0]);
        let Some([x, y, w, h]) = column(rect, bar, screen) else {
            return Ok(());
        };
        let surface = self.compositor.create_surface(&qh, ());
        let viewport = self.viewporter.get_viewport(&surface, &qh, ());
        let layer = self.layers.get_layer_surface(
            &surface,
            Some(&area.output),
            Layer::Overlay,
            "selection".into(),
            &qh,
            PANEL,
        );
        layer.set_anchor(Anchor::Top | Anchor::Left);
        layer.set_size(w as u32, h as u32);
        layer.set_margin(y, 0, 0, x);
        layer.set_exclusive_zone(-1);
        let region = self.compositor.create_region(&qh, ());
        surface.set_input_region(Some(&region));
        region.destroy();
        surface.commit();
        let scale = f64::from(picked.real.0) / f64::from(picked.screen.0.max(1));
        self.state.panel = Some(Panel {
            surface,
            layer,
            viewport,
            shm: None,
            scale,
            real: (0, 0),
        });
        self.queue.roundtrip(&mut self.state)?;
        Ok(())
    }

    /// Show this picture (RGB, `w` wide) in the preview, scaled to its width. Once it is
    /// taller than the preview, the newest part stays in view.
    pub fn preview(&mut self, px: &[u8], w: usize, h: usize) -> Res<()> {
        let Some(panel) = &mut self.state.panel else {
            return Ok(());
        };
        let ((width, height), pad) = (panel.real, (f64::from(PANEL_PAD) * panel.scale).round() as usize);
        let Some(shm) = panel
            .shm
            .as_mut()
            .filter(|_| width > 2 * pad && height > 2 * pad && w > 0)
        else {
            return Ok(());
        };
        let shrink = w as f64 / (width - 2 * pad) as f64;
        let whole = (h as f64 / shrink) as usize;
        let shown = whole.min(height - 2 * pad);
        let columns: Vec<usize> = (0..width - 2 * pad)
            .map(|x| ((x as f64 * shrink) as usize).min(w - 1) * 3)
            .collect();
        let pixels = shm.pixels();
        pixels.fill(0);
        pixels[..(shown + 2 * pad) * width].fill(PANEL_BACK);
        for y in 0..shown {
            let from = ((((y + whole - shown) as f64 + 0.5) * shrink) as usize).min(h - 1) * w * 3;
            let row = &mut pixels[(y + pad) * width + pad..][..width - 2 * pad];
            for (pixel, &at) in row.iter_mut().zip(&columns) {
                *pixel = u32::from_be_bytes([0xff, px[from + at], px[from + at + 1], px[from + at + 2]]);
            }
        }
        panel.surface.attach(Some(&shm.buffer), 0, 0);
        panel.surface.damage_buffer(0, 0, width as i32, height as i32);
        panel.surface.commit();
        self.queue.roundtrip(&mut self.state)?;
        Ok(())
    }

    /// Stop darkening the screen, when the long picture is done.
    pub fn lift_veil(&mut self) -> Res<()> {
        if let Some(veil) = self.state.veil.take() {
            veil.viewport.destroy();
            veil.layer.destroy();
            veil.surface.destroy();
        }
        self.queue.roundtrip(&mut self.state)?;
        Ok(())
    }

    /// Take everything down.
    pub fn close(&mut self) -> Res<()> {
        self.hide_bar()?;
        if let Some(panel) = self.state.panel.take() {
            panel.viewport.destroy();
            panel.layer.destroy();
            panel.surface.destroy();
        }
        if let Some(veil) = self.state.veil.take() {
            veil.viewport.destroy();
            veil.layer.destroy();
            veil.surface.destroy();
        }
        self.queue.roundtrip(&mut self.state)?;
        Ok(())
    }

    /// Copy an area of the live screen, in the monitor's real pixels.
    pub fn capture_area(&mut self, area: &Area) -> Res<Frame> {
        self.capture(&area.output, Some([area.x, area.y, area.w, area.h]))
    }

    /// Copy a monitor, or a rectangle of it given in logical pixels.
    fn capture(&mut self, output: &WlOutput, rect: Option<[i32; 4]>) -> Res<Frame> {
        let qh = self.queue.handle();
        self.state.shot = Shot::default();
        let frame = match rect {
            Some([x, y, w, h]) => self.copier.capture_output_region(0, output, x, y, w, h, &qh, ()),
            None => self.copier.capture_output(0, output, &qh, ()),
        };
        while !self.state.shot.done {
            self.queue.blocking_dispatch(&mut self.state)?;
        }
        frame.destroy();
        let shot = std::mem::take(&mut self.state.shot);
        if let Some(error) = shot.error {
            return Err(error.into());
        }
        let (Some((format, w, h, stride)), Some(shm)) = (shot.layout, shot.shm) else {
            return Err("the compositor sent no picture".into());
        };
        // In memory both layouts are four bytes per pixel; only the order differs.
        let red = if matches!(format, Format::Xbgr8888 | Format::Abgr8888) {
            0
        } else {
            2
        };
        let mut px = Vec::with_capacity(w as usize * h as usize * 3);
        for y in 0..h {
            let y = if shot.upside_down { h - 1 - y } else { y } as usize;
            let row = &shm.bytes()[y * stride as usize..][..w as usize * 4];
            for pixel in row.as_chunks::<4>().0 {
                px.extend_from_slice(&[pixel[red], pixel[1], pixel[2 - red]]);
            }
        }
        Ok(Frame {
            w: w as usize,
            h: h as usize,
            px,
        })
    }

    /// Turn the wheel by whole notches for the window under the pointer. Positive is down
    /// or right.
    pub fn scroll(&mut self, notches: i32, sideways: bool) -> Res<()> {
        // The wheel goes to the window under the pointer, and the pointer rests on the bar:
        // jump into the area, turn the wheel, jump back. Every step waits for the
        // compositor, or apps drop the wheel event.
        if let Some(bar) = &self.state.bar
            && let Some((x, y)) = bar.pointer
        {
            self.rest = Some((f64::from(bar.origin.0) + x, f64::from(bar.origin.1) + y));
        }
        let jump = self.rest.map(|rest| (self.middle.0 - rest.0, self.middle.1 - rest.1));
        if let Some((dx, dy)) = jump {
            self.wheel.motion(now(), dx, dy);
            self.wheel.frame();
            self.queue.roundtrip(&mut self.state)?;
        }
        let axis = if sideways {
            Axis::HorizontalScroll
        } else {
            Axis::VerticalScroll
        };
        self.wheel.axis_source(AxisSource::Wheel);
        // Wayland wheel events carry both a continuous distance and a notch count.
        self.wheel
            .axis_discrete(now(), axis, 15.0 * f64::from(notches), notches);
        self.wheel.frame();
        self.queue.roundtrip(&mut self.state)?;
        if let Some((dx, dy)) = jump {
            self.wheel.motion(now(), -dx, -dy);
            self.wheel.frame();
            self.queue.roundtrip(&mut self.state)?;
        }
        Ok(())
    }
}

/// The compositor clock as Wayland's wrapping millisecond timestamp.
/// Added to the clock for the button release we send ourselves, so that its time stamp
/// cannot be that of a real one.
const OURS: u32 = 0x4000_0000;

fn now() -> u32 {
    let now = clock_gettime(ClockId::Monotonic);
    (now.tv_sec * 1000 + now.tv_nsec / 1_000_000) as u32
}

impl State {
    /// The dragged rectangle on its overlay, as whole pixels: left, top, right, bottom.
    fn drag(&self) -> Option<(usize, [i32; 4])> {
        let ((i, x0, y0), (j, x1, y1)) = (self.from?, self.at?);
        // The pointer may have moved on to another monitor; the rectangle stays on the first.
        let (w, h) = self.overlays.get(i)?.size;
        let (x1, y1) = if i == j { (x1, y1) } else { (x0, y0) };
        let edge = |a: f64, b: f64, max: u32| {
            [
                a.min(b).floor().max(0.0) as i32,
                a.max(b).ceil().min(f64::from(max)) as i32,
            ]
        };
        let ([left, right], [top, bottom]) = (edge(x0, x1, w), edge(y0, y1, h));
        Some((i, [left, top, right, bottom]))
    }

    /// Bring the overlays up to date with the drag. Only the old and the new rectangle are
    /// redrawn and sent, and no faster than the screen shows them: a whole 4K buffer for
    /// every mouse event would stall the desktop.
    fn draw(&mut self, qh: &QueueHandle<Self>) {
        self.dirty = false;
        let drag = self.drag();
        for (i, overlay) in self.overlays.iter_mut().enumerate() {
            let rect = drag.filter(|&(on, _)| on == i).map(|(_, rect)| overlay.real(rect));
            let (width, height) = (overlay.frozen.0 as usize, overlay.frozen.1 as usize);
            let line = (OUTLINE * width as f64 / f64::from(overlay.size.0.max(1))).ceil() as usize;
            let Some(shm) = &mut overlay.shm else {
                continue;
            };
            let pixels = shm.pixels();
            let mut changed = Vec::new();
            if !overlay.painted {
                pixels.copy_from_slice(&overlay.dark);
                overlay.painted = true;
                changed.push([0, 0, width, height]);
            }
            if let Some(old) = overlay.drawn.take() {
                let [left, top, right, bottom] = old;
                for y in top..bottom {
                    let (from, to) = (y * width + left, y * width + right);
                    pixels[from..to].copy_from_slice(&overlay.dark[from..to]);
                }
                changed.push(old);
            }
            if let Some([left, top, right, bottom]) = rect {
                for y in top..bottom {
                    let (from, to) = (y * width + left, y * width + right);
                    pixels[from..to].copy_from_slice(&overlay.plain[from..to]);
                    if y < top + line || y + line >= bottom {
                        pixels[from..to].fill(EDGE);
                    } else {
                        pixels[from..(from + line).min(to)].fill(EDGE);
                        pixels[to.saturating_sub(line).max(from)..to].fill(EDGE);
                    }
                }
                overlay.drawn = Some([left, top, right, bottom]);
                changed.push([left, top, right, bottom]);
            }
            if changed.is_empty() {
                continue;
            }
            overlay.surface.attach(Some(&shm.buffer), 0, 0);
            for [left, top, right, bottom] in changed {
                overlay
                    .surface
                    .damage_buffer(left as i32, top as i32, (right - left) as i32, (bottom - top) as i32);
            }
            overlay.surface.frame(qh, ());
            overlay.surface.commit();
            self.waiting = true;
        }
    }
}

impl Dispatch<WlCallback, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            state.waiting = false;
            if state.dirty {
                state.draw(qh);
            }
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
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

impl Dispatch<WlOutput, ()> for State {
    fn event(
        state: &mut Self,
        output: &WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event
            && let Some(known) = state.outputs.iter_mut().find(|(known, _)| known == output)
        {
            known.1 = name;
        }
    }
}

impl Dispatch<WlSeat, ()> for State {
    fn event(state: &mut Self, seat: &WlSeat, event: wl_seat::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(has),
        } = event
        else {
            return;
        };
        if has.contains(Capability::Pointer) && state.pointer.is_none() {
            state.pointer = Some(seat.get_pointer(qh, ()));
        }
        if has.contains(Capability::Keyboard) && state.keyboard.is_none() {
            state.keyboard = Some(seat.get_keyboard(qh, ()));
        }
    }
}

impl Dispatch<WlPointer, ()> for State {
    fn event(
        state: &mut Self,
        pointer: &WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let shape = |serial: u32, shape: Shape| {
            if let Some(shapes) = &state.cursor_shapes {
                let device = shapes.get_pointer(pointer, qh, ());
                device.set_shape(serial, shape);
                device.destroy();
            }
        };
        // The bar of buttons, once the selection is over.
        let ours = state.ours;
        if let Some(bar) = &mut state.bar {
            let before = bar.hovered();
            match event {
                wl_pointer::Event::Enter {
                    serial,
                    surface,
                    surface_x,
                    surface_y,
                } if surface == bar.surface => {
                    bar.pointer = Some((surface_x, surface_y));
                    shape(serial, Shape::Pointer);
                }
                wl_pointer::Event::Leave { surface, .. } if surface == bar.surface => bar.pointer = None,
                wl_pointer::Event::Motion {
                    surface_x, surface_y, ..
                } if bar.pointer.is_some() => {
                    bar.pointer = Some((surface_x, surface_y));
                }
                wl_pointer::Event::Button {
                    button: BTN_LEFT,
                    state: WEnum::Value(ButtonState::Pressed),
                    ..
                } => {
                    if bar.clicked.is_some() {
                        // Pressed again: the release was missed, so this ends it too.
                        bar.released = true;
                    } else if let (Some(k), Some((x, y))) = (bar.hovered(), bar.pointer) {
                        let on_screen = (f64::from(bar.origin.0) + x, f64::from(bar.origin.1) + y);
                        bar.clicked = Some((bar.buttons[k], on_screen));
                    }
                }
                wl_pointer::Event::Button {
                    button: BTN_LEFT,
                    time,
                    state: WEnum::Value(ButtonState::Released),
                    ..
                } => {
                    // Our own release, sent to free the pointer, comes back here too.
                    if bar.clicked.is_some() && ours != Some(time) {
                        bar.released = true;
                    }
                }
                _ => {}
            }
            if bar.hovered() != before {
                bar.draw();
            }
            return;
        }
        match event {
            wl_pointer::Event::Enter {
                serial,
                surface,
                surface_x,
                surface_y,
            } => {
                let Some(i) = state.overlays.iter().position(|overlay| overlay.surface == surface) else {
                    return;
                };
                state.at = Some((i, surface_x, surface_y));
                shape(serial, Shape::Crosshair);
            }
            wl_pointer::Event::Motion {
                surface_x, surface_y, ..
            } => {
                if let Some(at) = &mut state.at {
                    (at.1, at.2) = (surface_x, surface_y);
                    state.dirty = state.from.is_some();
                }
            }
            wl_pointer::Event::Button {
                button,
                state: WEnum::Value(pressed),
                ..
            } => {
                if state.overlays.is_empty() {
                    // Nothing is being selected.
                } else if button != BTN_LEFT {
                    state.picked = Some(None);
                } else if pressed == ButtonState::Pressed {
                    state.from = state.at;
                } else if let Some((i, rect)) = state.drag() {
                    let [left, top, right, bottom] = rect;
                    let big = right - left >= MIN_SIDE && bottom - top >= MIN_SIDE;
                    state.picked = Some(big.then_some((i, rect)));
                }
            }
            wl_pointer::Event::Frame if state.dirty && !state.waiting => state.draw(qh),
            _ => {}
        }
    }
}

impl Dispatch<WlKeyboard, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let wl_keyboard::Event::Key {
            key,
            state: WEnum::Value(KeyState::Pressed),
            ..
        } = event
        else {
            return;
        };
        if state.bar.is_some() {
            // The screenshot is taken and the bar is on offer. It holds the keyboard, so any
            // key puts it away: Enter or Escape to be done, and whatever else is pressed
            // must not wait for the bar to leave by itself.
            state.closed = true;
        } else if key == KEY_ESC {
            state.picked = Some(None);
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, usize> for State {
    fn event(
        state: &mut Self,
        layer: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        &which: &usize,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let (serial, width, height) = match event {
            zwlr_layer_surface_v1::Event::Configure { serial, width, height } => (serial, width, height),
            zwlr_layer_surface_v1::Event::Closed => {
                // The monitor went away. Whatever was going on ends here.
                state.picked.get_or_insert(None);
                (state.bar, state.veil, state.panel) = (None, None, None);
                return;
            }
            _ => return,
        };
        layer.ack_configure(serial);
        if which == BAR {
            let Some(bar) = &mut state.bar else { return };
            let real = |logical: u32| (f64::from(logical) * bar.scale).round() as u32;
            bar.viewport.set_destination(width as i32, height as i32);
            bar.shm = Shm::new(
                &state.shm,
                qh,
                real(width),
                real(height),
                real(width) * 4,
                Format::Argb8888,
            )
            .ok();
            bar.draw();
        } else if which == PANEL {
            let Some(panel) = &mut state.panel else {
                return;
            };
            let real = |logical: u32| (f64::from(logical) * panel.scale).round() as u32;
            panel.viewport.set_destination(width as i32, height as i32);
            panel.real = (real(width) as usize, real(height) as usize);
            // New shared memory is all zeros: nothing shows until there is a picture.
            panel.shm = Shm::new(
                &state.shm,
                qh,
                real(width),
                real(height),
                real(width) * 4,
                Format::Argb8888,
            )
            .ok();
            if let Some(shm) = &panel.shm {
                panel.surface.attach(Some(&shm.buffer), 0, 0);
                panel.surface.commit();
            }
        } else if which == VEIL {
            let Some(veil) = &mut state.veil else { return };
            let (w, h) = veil.real;
            veil.viewport.set_destination(width as i32, height as i32);
            veil.shm = Shm::new(&state.shm, qh, w, h, w * 4, Format::Argb8888).ok();
            let Some(shm) = &mut veil.shm else { return };
            // See-through inside the rectangle, darkened outside, and the outline just
            // outside it, so that nothing of the veil gets into the picture.
            let ([left, top, right, bottom], line, width) = (veil.hole, veil.line, w as usize);
            let pixels = shm.pixels();
            pixels.fill(LIVE_DIM);
            for y in top.saturating_sub(line)..(bottom + line).min(h as usize) {
                let row = &mut pixels[y * width..][..width];
                row[left.saturating_sub(line)..(right + line).min(width)].fill(EDGE);
                if (top..bottom).contains(&y) {
                    row[left..right].fill(0);
                }
            }
            veil.surface.attach(Some(&shm.buffer), 0, 0);
            veil.surface.damage_buffer(0, 0, w as i32, h as i32);
            veil.surface.frame(qh, ());
            veil.surface.commit();
        } else if let Some(overlay) = state.overlays.get_mut(which) {
            if overlay.size != (width, height) || overlay.shm.is_none() {
                // The buffer holds the frozen screen in real pixels; the viewport says
                // how many logical pixels it covers, so it is shown one to one.
                overlay.size = (width, height);
                overlay.viewport.set_destination(width as i32, height as i32);
                let (w, h) = overlay.frozen;
                overlay.shm = Shm::new(&state.shm, qh, w, h, w * 4, Format::Argb8888).ok();
                (overlay.painted, overlay.drawn) = (false, None);
            }
            state.draw(qh);
        }
    }
}

impl Dispatch<ZwlrScreencopyFrameV1, ()> for State {
    fn event(
        state: &mut Self,
        frame: &ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        use zwlr_screencopy_frame_v1::Event;
        let shot = &mut state.shot;
        let mut copy = false;
        match event {
            Event::Buffer {
                format: WEnum::Value(format),
                width,
                height,
                stride,
            } => {
                if matches!(
                    format,
                    Format::Xrgb8888 | Format::Argb8888 | Format::Xbgr8888 | Format::Abgr8888
                ) {
                    shot.layout = Some((format, width, height, stride));
                }
                // From version 3 on, the list of buffer kinds ends with `BufferDone`.
                copy = frame.version() < 3;
            }
            Event::BufferDone => copy = true,
            Event::Flags {
                flags: WEnum::Value(flags),
            } => shot.upside_down = flags.contains(Flags::YInvert),
            Event::Ready { .. } => shot.done = true,
            Event::Failed => (shot.done, shot.error) = (true, Some("the compositor could not copy the screen".into())),
            _ => {}
        }
        if copy {
            let shm = shot
                .layout
                .ok_or("unsupported pixel format".into())
                .and_then(|(format, w, h, stride)| {
                    Shm::new(&state.shm, qh, w, h, stride, format).map_err(|e| e.to_string())
                });
            match shm {
                Ok(shm) => {
                    frame.copy(&shm.buffer);
                    shot.shm = Some(shm);
                }
                Err(error) => (shot.done, shot.error) = (true, Some(error)),
            }
        }
    }
}

delegate_noop!(State: WlCompositor);
delegate_noop!(State: WlRegion);
delegate_noop!(State: WpViewporter);
delegate_noop!(State: WpViewport);
delegate_noop!(State: WlShmPool);
delegate_noop!(State: ZwlrLayerShellV1);
delegate_noop!(State: ZwlrScreencopyManagerV1);
delegate_noop!(State: ZwlrVirtualPointerManagerV1);
delegate_noop!(State: ZwlrVirtualPointerV1);
delegate_noop!(State: WpCursorShapeManagerV1);
delegate_noop!(State: WpCursorShapeDeviceV1);
delegate_noop!(State: ignore WlShm);
delegate_noop!(State: ignore WlBuffer);
delegate_noop!(State: ignore WlSurface);

#[test]
fn the_bar_stays_out_of_the_picture() {
    let (bar, screen) = ((88, 36), (1920, 1080));
    // Room below: under the rectangle, lined up with its right side.
    assert_eq!(beside([100, 100, 900, 700], bar, screen), Some((812, 708)));
    // The rectangle reaches the bottom: above it.
    assert_eq!(beside([100, 300, 900, 1080], bar, screen), Some((812, 256)));
    // Full height: to the right, level with its bottom.
    assert_eq!(beside([100, 0, 900, 1080], bar, screen), Some((908, 1044)));
    // Full height against the right side: to the left.
    assert_eq!(beside([500, 0, 1920, 1080], bar, screen), Some((404, 1044)));
    // The whole monitor leaves no room.
    assert_eq!(beside([0, 0, 1920, 1080], bar, screen), None);
    // A narrow rectangle at the left side: the bar stays on the monitor.
    assert_eq!(beside([0, 100, 40, 300], bar, screen), Some((0, 308)));
}

#[test]
fn every_button_has_an_icon_inside_its_box() {
    for button in [Button::Down, Button::Right, Button::Done] {
        assert!(icon(button, 0.0, 0.0), "{button:?} is empty in the middle");
        assert!(
            !icon(button, 9.0, 9.0) && !icon(button, -9.0, -9.0),
            "{button:?} leaves its box"
        );
    }
    assert!(rounded(5.0, 5.0, 0.0, 0.0, 10.0, 10.0, 3.0) && !rounded(0.2, 0.2, 0.0, 0.0, 10.0, 10.0, 3.0));
}

#[test]
fn the_preview_stands_beside_the_rectangle() {
    let screen = (1920, 1080);
    // Room on the right: full width, full height.
    assert_eq!(
        column([100, 100, 900, 700], Some([812, 708, 88]), screen),
        Some([908, 8, 220, 1064])
    );
    // Only a little room on the right: as wide as fits.
    assert_eq!(column([300, 100, 1780, 700], None, screen), Some([1788, 8, 124, 1064]));
    // None on the right: on the left.
    assert_eq!(column([400, 100, 1900, 700], None, screen), Some([172, 8, 220, 1064]));
    // The rectangle is as wide as the monitor: no preview.
    assert_eq!(column([0, 100, 1920, 700], None, screen), None);
    // The bar sits in the same column: the preview ends above it.
    assert_eq!(
        column([100, 0, 900, 1080], Some([908, 1044, 88]), screen),
        Some([908, 8, 220, 1028])
    );
}
