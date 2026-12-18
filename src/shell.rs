//! The drop-down host.
//!
//! OurEQ is not a floating window. The panel is a `zwlr_layer_shell_v1`
//! surface anchored to the top edge of the output its bar item lives on, on the
//! overlay layer with no exclusive zone. The bar owns the place it appears; the
//! compositor's tiling layout never sees it, no window is moved or resized when
//! it opens, and because the surface asks for keyboard interactivity
//! `OnDemand` it only takes the keyboard after the owner clicks inside it.
//!
//! Pixels go out through `wl_shm`, so the panel needs no GL stack and behaves
//! the same on the station (aarch64, Mesa) and under a headless test
//! compositor.

use crate::controller::Controller;
use crate::paint::{Canvas, Textures};
use crate::ui::{self, OurEq, Outcome};
use egui::{Event, Key, Modifiers, PointerButton, Pos2, Rect, Vec2, pos2, vec2};
use std::collections::VecDeque;
use std::ffi::CString;
use std::io;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_keyboard, wl_output, wl_pointer, wl_registry, wl_seat, wl_shm,
    wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1, wp_fractional_scale_v1,
};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};
use xkbcommon::xkb;

pub const PANEL_WIDTH: usize = ui::WIDTH as usize;
pub const PANEL_HEIGHT: usize = ui::HEIGHT as usize;
const GAP_BELOW_BAR: i32 = 6;
const FOLD_AFTER_LEAVING: Duration = Duration::from_millis(900);
/// Two toggles closer together than this are one click: a bar button can
/// report a press and a release, and a panel that folds on the second report
/// would never stay open.
const TOGGLE_FLOOR: Duration = Duration::from_millis(280);
/// 60 frames a second while the panel is open, for the analyzer and faders.
const FRAME_INTERVAL: Duration = Duration::from_micros(16_667);
/// The editor enters like the shell's own popups: an ease-out fade with a
/// short slide away from the bar. The compositor's motion stays off for it.
const REVEAL: Duration = Duration::from_millis(180);
const REVEAL_TRAVEL: f32 = 6.0;

/// Screen edge where the Omarchy bar is anchored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BarEdge {
    Top,
    Bottom,
    Left,
    Right,
}

impl BarEdge {
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "top" => Some(Self::Top),
            "bottom" => Some(Self::Bottom),
            "left" => Some(Self::Left),
            "right" => Some(Self::Right),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Top => "top",
            Self::Bottom => "bottom",
            Self::Left => "left",
            Self::Right => "right",
        }
    }
}

/// Where the bar item sits, in its monitor's coordinate space.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Anchor {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub screen: Option<String>,
    pub gap: i32,
    pub logical_size: Option<(i32, i32)>,
    pub position: Option<BarEdge>,
    pub bar_thickness: Option<i32>,
}

impl Anchor {
    /// Parse `x,y,w,h,screen[,gap,reserved,screenW,screenH[,position[,barThickness]]]` as sent by the bar widget.
    pub fn parse(text: &str) -> Option<Self> {
        let mut fields = text.split(',');
        let x = fields.next()?.trim().parse().ok()?;
        let y = fields.next()?.trim().parse().ok()?;
        let width = fields.next()?.trim().parse().ok()?;
        let height = fields.next()?.trim().parse().ok()?;
        let screen = fields
            .next()
            .map(|name| name.trim().to_string())
            .filter(|name| !name.is_empty());
        let gap = fields.next().and_then(|value| value.parse().ok()).unwrap_or(5).max(0);
        // The old motion slot stays reserved so --at geometry keeps its field order.
        let logical_size = fields.nth(1).and_then(|value| value.parse::<i32>().ok())
            .zip(fields.next().and_then(|value| value.parse::<i32>().ok()))
            .filter(|(width, height)| *width > 0 && *height > 0);
        let position = fields.next().and_then(BarEdge::parse);
        let bar_thickness = fields
            .next()
            .and_then(|value| value.trim().parse::<i32>().ok())
            .filter(|thickness| *thickness >= 0);
        Some(Self {
            x,
            y,
            width,
            height,
            screen,
            gap,
            logical_size,
            position,
            bar_thickness,
        })
    }
}

pub enum Command {
    Toggle(Option<Anchor>),
    Show(Option<Anchor>),
    Hide,
}

#[derive(Clone)]
pub struct Control {
    pending: Arc<Mutex<VecDeque<Command>>>,
    wake: Arc<OwnedFd>,
    pub open: Arc<AtomicBool>,
}

impl Control {
    pub fn new() -> io::Result<Self> {
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            pending: Arc::new(Mutex::new(VecDeque::new())),
            wake: Arc::new(unsafe { OwnedFd::from_raw_fd(fd) }),
            open: Arc::new(AtomicBool::new(false)),
        })
    }

    pub fn send(&self, command: Command) {
        if let Ok(mut pending) = self.pending.lock() {
            if pending.len() >= 16 {
                pending.pop_front();
            }
            pending.push_back(command);
        }
        let one = 1u64;
        unsafe { libc::write(self.wake_fd(), (&raw const one).cast(), size_of::<u64>()); }
    }

    pub fn take(&self) -> Option<Command> {
        self.pending.lock().ok()?.pop_front()
    }

    fn wake_fd(&self) -> RawFd {
        self.wake.as_raw_fd()
    }

    pub fn drain_wake(&self) {
        let mut count = 0u64;
        unsafe { libc::read(self.wake_fd(), (&raw mut count).cast(), size_of::<u64>()); }
    }

    pub fn wait(&self, timeout: Duration) {
        let mut descriptor = libc::pollfd { fd: self.wake_fd(), events: libc::POLLIN, revents: 0 };
        unsafe { libc::poll(&mut descriptor, 1, timeout.as_millis() as i32); }
    }
}

struct OutputInfo {
    output: wl_output::WlOutput,
    name: Option<String>,
    width: i32,
    height: i32,
    scale: i32,
}

struct ShmBuffer {
    buffer: wl_buffer::WlBuffer,
    map: *mut u8,
    length: usize,
    _file: OwnedFd,
    busy: Arc<AtomicBool>,
}

impl ShmBuffer {
    fn pixels(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.map, self.length) }
    }

    fn is_free(&self) -> bool {
        !self.busy.load(Ordering::Relaxed)
    }
}

impl Drop for ShmBuffer {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.map as *mut libc::c_void, self.length);
        }
    }
}

struct Panel {
    surface: wl_surface::WlSurface,
    layer: zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
    configured: bool,
    size: (usize, usize),
    /// Device pixels per surface unit: the output's own fractional scale when
    /// the compositor reports it, so 125% draws 1.25 pixels, not 2 squeezed.
    scale: f32,
    font_scale: f32,
    buffers: Vec<ShmBuffer>,
    viewport: Option<wp_viewport::WpViewport>,
    fractional: Option<wp_fractional_scale_v1::WpFractionalScaleV1>,
}

impl Panel {
    fn pixel_size(&self) -> (usize, usize) {
        ((self.size.0 as f32 * self.scale).round() as usize,
         (self.size.1 as f32 * self.scale).round() as usize)
    }
}

struct Sink {
    queue: QueueHandle<Sink>,
    compositor: wl_compositor::WlCompositor,
    layer_shell: zwlr_layer_shell_v1::ZwlrLayerShellV1,
    shm: wl_shm::WlShm,
    viewporter: Option<wp_viewporter::WpViewporter>,
    fractional_scale: Option<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1>,
    outputs: Vec<OutputInfo>,
    pointer: Option<wl_pointer::WlPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    keymap_state: Option<xkb::State>,
    keyboard_focus: bool,
    pointer_position: Option<Pos2>,
    pointer_left_at: Option<Instant>,
    pointer_entered: bool,
    interacted: bool,
    opened_at: Option<Instant>,
    /// Hyprland's animation switch, read on each open as the shell reads it.
    motion: bool,
    last_toggle: Option<Instant>,
    events: Vec<Event>,
    modifiers: Modifiers,
    panel: Option<Panel>,
    anchor: Option<Anchor>,
    target_output: Option<String>,
    control: Control,
    fold: bool,
    context: egui::Context,
    app: OurEq,
    textures: Textures,
    canvas: Canvas,
    started: Instant,
    last_frame: Instant,
    frames_drawn: u32,
    fps_window: Instant,
    fps: f32,
}

pub fn start(controller: Controller, control: Control, open: bool, anchor: Option<Anchor>, integrated: bool) {
    std::thread::spawn(move || {
        let mut start = Some((open, anchor));
        while !crate::audio::stop_requested() {
            if let Some((open, anchor)) = start.take() {
                let app = OurEq::new(Some(controller.clone()), Default::default(), None)
                    .with_integration(integrated);
                if let Err(error) = run(app, control.clone(), open, anchor) {
                    eprintln!("oureq: {error}");
                }
                control.open.store(false, Ordering::Relaxed);
            }
            control.wait(Duration::from_millis(200));
            control.drain_wake();
            while let Some(command) = control.take() {
                start = match command {
                    Command::Toggle(anchor) | Command::Show(anchor) => Some((true, anchor)),
                    Command::Hide => None,
                };
            }
        }
    });
}

fn run(app: OurEq, control: Control, open: bool, anchor: Option<Anchor>) -> Result<(), String> {
    let connection = Connection::connect_to_env()
        .map_err(|error| format!("no Wayland compositor: {error}"))?;
    let (globals, mut queue) =
        registry_queue_init::<Sink>(&connection).map_err(|error| error.to_string())?;
    let qh = queue.handle();

    let compositor: wl_compositor::WlCompositor = globals
        .bind(&qh, 4..=6, ())
        .map_err(|error| format!("wl_compositor: {error}"))?;
    let layer_shell: zwlr_layer_shell_v1::ZwlrLayerShellV1 = globals
        .bind(&qh, 1..=4, ())
        .map_err(|error| format!("this compositor has no wlr-layer-shell support: {error}"))?;
    let shm: wl_shm::WlShm = globals
        .bind(&qh, 1..=1, ())
        .map_err(|error| format!("wl_shm: {error}"))?;
    let _seat: Option<wl_seat::WlSeat> = globals.bind(&qh, 5..=9, ()).ok();
    let viewporter = globals.bind(&qh, 1..=1, ()).ok();
    let fractional_scale = globals.bind(&qh, 1..=1, ()).ok();

    let mut sink = Sink {
        queue: qh.clone(),
        compositor,
        layer_shell,
        shm,
        viewporter,
        fractional_scale,
        outputs: Vec::new(),
        pointer: None,
        keyboard: None,
        keymap_state: None,
        keyboard_focus: false,
        pointer_position: None,
        pointer_left_at: None,
        pointer_entered: false,
        interacted: false,
        opened_at: None,
        motion: true,
        last_toggle: None,
        events: Vec::new(),
        modifiers: Modifiers::default(),
        panel: None,
        anchor: None,
        target_output: None,
        control,
        fold: false,
        context: egui::Context::default(),
        app,
        textures: Textures::default(),
        canvas: Canvas::new(PANEL_WIDTH, PANEL_HEIGHT),
        started: Instant::now(),
        last_frame: Instant::now(),
        frames_drawn: 0,
        fps_window: Instant::now(),
        fps: 0.0,
    };

    for global in globals.contents().clone_list() {
        if global.interface != "wl_output" {
            continue;
        }
        let version = global.version.min(4);
        let output: wl_output::WlOutput =
            globals.registry().bind(global.name, version, &qh, ());
        sink.outputs.push(OutputInfo {
            output,
            name: None,
            width: 0,
            height: 0,
            scale: 1,
        });
    }

    ui::install_fonts(&sink.context);
    sink.app.apply_style(&sink.context);
    queue
        .roundtrip(&mut sink)
        .map_err(|error| error.to_string())?;

    let mut open = open;
    if open {
        apply_anchor(&mut sink, anchor);
        open_panel(&mut sink);
        queue
            .roundtrip(&mut sink)
            .map_err(|error| error.to_string())?;
        sink.control.open.store(true, Ordering::Relaxed);
        // The click that started the application can arrive twice (a press and
        // a release, or a second launch attempt); the panel that opened with it
        // must not fold on its own first click.
        sink.last_toggle = Some(Instant::now());
    }

    while !crate::audio::stop_requested() {
        sink.control.drain_wake();
        while let Some(command) = sink.control.take() {
            match command {
            Command::Toggle(anchor) => {
                let now = Instant::now();
                let repeat = toggle_repeats(sink.last_toggle, now);
                sink.last_toggle = Some(now);
                if repeat {
                    // The bar can deliver a press and a release for one click;
                    // a second toggle that close is the same gesture.
                } else if open {
                    close_panel(&mut sink);
                    open = false;
                } else {
                    apply_anchor(&mut sink, anchor);
                    open_panel(&mut sink);
                    let _ = queue.roundtrip(&mut sink);
                    sink.last_frame = Instant::now() - FRAME_INTERVAL;
                    open = true;
                }
                sink.control.open.store(open, Ordering::Relaxed);
            }
            Command::Show(anchor) => {
                if !open {
                    apply_anchor(&mut sink, anchor);
                    open_panel(&mut sink);
                    let _ = queue.roundtrip(&mut sink);
                    sink.last_frame = Instant::now() - FRAME_INTERVAL;
                    open = true;
                } else if anchor.is_some() {
                    let prev_output = sink.target_output.clone();
                    apply_anchor(&mut sink, anchor);
                    if sink.target_output != prev_output {
                        close_panel(&mut sink);
                        open_panel(&mut sink);
                    } else {
                        reposition_panel(&mut sink);
                    }
                    let _ = queue.roundtrip(&mut sink);
                    sink.last_frame = Instant::now() - FRAME_INTERVAL;
                }
                sink.control.open.store(open, Ordering::Relaxed);
            }
            Command::Hide => {
                if open {
                    close_panel(&mut sink);
                    open = false;
                }
                sink.control.open.store(false, Ordering::Relaxed);
            }
            }
        }

        if sink.fold {
            sink.fold = false;
            if open {
                close_panel(&mut sink);
                open = false;
                sink.control.open.store(false, Ordering::Relaxed);
            }
        }

        if sink.panel.is_some()
            && let Some(panel) = &sink.panel
            && panel.configured
            && panel.buffers.is_empty()
        {
            prepare_buffers(&mut sink);
        }

        if open
            && sink.pointer_entered
            && sink.pointer_left_at.is_some_and(|left| left.elapsed() > FOLD_AFTER_LEAVING)
            && !sink.keyboard_focus
            && sink
                .opened_at
                .is_some_and(|opened| opened.elapsed() > Duration::from_millis(300))
        {
            close_panel(&mut sink);
            open = false;
            sink.control.open.store(false, Ordering::Relaxed);
        }

        if sink.panel.is_some() && sink.last_frame.elapsed() >= FRAME_INTERVAL {
            sink.last_frame = Instant::now();
            frame(&mut sink);
            sink.frames_drawn += 1;
            let window = sink.fps_window.elapsed();
            if window >= Duration::from_secs(1) {
                sink.fps = sink.frames_drawn as f32 / window.as_secs_f32();
                sink.frames_drawn = 0;
                sink.fps_window = Instant::now();
                sink.app.publish_visual(sink.fps);
            }
        }

        let _ = queue.flush();
        let timeout = if sink.panel.is_some() {
            FRAME_INTERVAL.saturating_sub(sink.last_frame.elapsed())
        } else {
            Duration::from_millis(200)
        };
        if let Some(guard) = queue.prepare_read() {
            let fd = guard.connection_fd();
            let mut descriptors = [
                libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 },
                libc::pollfd { fd: sink.control.wake_fd(), events: libc::POLLIN, revents: 0 },
            ];
            let ready = unsafe { libc::poll(descriptors.as_mut_ptr(), 2, timeout.as_millis() as i32) };
            if ready > 0 && descriptors[0].revents != 0 {
                let _ = guard.read();
            }
        }
        queue
            .dispatch_pending(&mut sink)
            .map_err(|error| error.to_string())?;
    }

    close_panel(&mut sink);
    sink.control.open.store(false, Ordering::Relaxed);
    Ok(())
}

fn apply_anchor(sink: &mut Sink, anchor: Option<Anchor>) {
    if anchor.is_none() || sink.anchor == anchor {
        return;
    }
    close_panel(sink);
    sink.target_output = anchor.as_ref().and_then(|anchor| anchor.screen.clone());
    sink.anchor = anchor;
}

fn output_for(sink: &Sink, name: Option<&str>) -> Option<wl_output::WlOutput> {
    let name = name?;
    sink.outputs
        .iter()
        .find(|output| output.name.as_deref() == Some(name))
        .map(|output| output.output.clone())
}

fn output_logical_size(sink: &Sink) -> Option<(i32, i32)> {
    if let Some(size) = sink.anchor.as_ref().and_then(|anchor| anchor.logical_size) {
        return Some(size);
    }
    let candidate = match &sink.target_output {
        Some(name) => sink
            .outputs
            .iter()
            .find(|candidate| candidate.name.as_deref() == Some(name.as_str()))?,
        None => sink.outputs.iter().find(|candidate| candidate.width > 0)?,
    };
    if candidate.width <= 0 || candidate.height <= 0 {
        return None;
    }
    let scale = candidate.scale.max(1);
    Some((candidate.width / scale, candidate.height / scale))
}

fn output_scale(sink: &Sink) -> i32 {
    let candidate = match &sink.target_output {
        Some(name) => sink
            .outputs
            .iter()
            .find(|candidate| candidate.name.as_deref() == Some(name.as_str())),
        None => sink.outputs.first(),
    };
    candidate.map(|candidate| candidate.scale.max(1)).unwrap_or(1)
}

struct PanelGeometry {
    top: i32,
    left: i32,
    width: usize,
    height: usize,
    font_scale: f32,
}

fn panel_geometry(
    anchor: Option<&Anchor>,
    logical: Option<(i32, i32)>,
    requested_font_scale: f32,
) -> PanelGeometry {
    let gap = anchor.map_or(5, |anchor| anchor.gap);
    let (screen_width, screen_height) = logical.unwrap_or((1400, 1000));

    // When the bar sends its edge orientation, match Omarchy's native
    // KeyboardPanel.qml cardOrigin math across top/bottom/left/right bars.
    if let Some((anchor, edge)) = anchor.and_then(|a| a.position.map(|edge| (a, edge))) {
        let bar_thickness = anchor
            .bar_thickness
            .unwrap_or(match edge {
                BarEdge::Top | BarEdge::Bottom => anchor.height,
                BarEdge::Left | BarEdge::Right => anchor.width,
            })
            .max(0);
        let (available_width, available_height) = match edge {
            BarEdge::Top | BarEdge::Bottom => (
                (screen_width - gap * 2).max(1),
                (screen_height - bar_thickness - gap * 2).max(1),
            ),
            BarEdge::Left | BarEdge::Right => (
                (screen_width - bar_thickness - gap * 2).max(1),
                (screen_height - gap * 2).max(1),
            ),
        };
        let font_scale = requested_font_scale
            .min(available_width as f32 / PANEL_WIDTH as f32)
            .min(available_height as f32 / PANEL_HEIGHT as f32);
        let width = (PANEL_WIDTH as f32 * font_scale).round().max(1.0) as usize;
        let height = (PANEL_HEIGHT as f32 * font_scale).round().max(1.0) as usize;
        let w = width as i32;
        let h = height as i32;
        let max_left = (screen_width - w - gap).max(0);
        let max_top = (screen_height - h - gap).max(0);
        let (left, top) = match edge {
            BarEdge::Top => (
                (anchor.x + anchor.width / 2 - w / 2).clamp(gap.min(max_left), max_left),
                (bar_thickness + gap).clamp(0, max_top),
            ),
            BarEdge::Bottom => (
                (anchor.x + anchor.width / 2 - w / 2).clamp(gap.min(max_left), max_left),
                (screen_height - bar_thickness - h - gap).clamp(gap.min(max_top), max_top),
            ),
            BarEdge::Left => (
                (bar_thickness + gap).clamp(0, max_left),
                (anchor.y + anchor.height / 2 - h / 2).clamp(gap.min(max_top), max_top),
            ),
            BarEdge::Right => (
                (screen_width - bar_thickness - w - gap).clamp(gap.min(max_left), max_left),
                (anchor.y + anchor.height / 2 - h / 2).clamp(gap.min(max_top), max_top),
            ),
        };
        return PanelGeometry { top, left, width, height, font_scale };
    }

    let top = anchor.map_or(GAP_BELOW_BAR, |anchor| anchor.y + anchor.height + gap)
        .clamp(0, (screen_height - 1).max(0));
    let available_width = (screen_width - gap * 2).max(1);
    let available_height = (screen_height - top - gap).max(1);
    let font_scale = requested_font_scale
        .min(available_width as f32 / PANEL_WIDTH as f32)
        .min(available_height as f32 / PANEL_HEIGHT as f32);
    let width = (PANEL_WIDTH as f32 * font_scale).round().max(1.0) as usize;
    let height = (PANEL_HEIGHT as f32 * font_scale).round().max(1.0) as usize;
    let left = (screen_width - width as i32 - gap).max(0);
    PanelGeometry { top, left, width, height, font_scale }
}

fn reposition_panel(sink: &mut Sink) {
    let anchor = sink.anchor.clone();
    let logical = output_logical_size(sink);
    let PanelGeometry { top, left, width, height, font_scale } =
        panel_geometry(anchor.as_ref(), logical, crate::theme::Theme::load().font_scale());
    let needs_reopen = sink.panel.as_ref().is_some_and(|panel| panel.size != (width, height));
    if needs_reopen {
        close_panel(sink);
        open_panel(sink);
        return;
    }
    if let Some(panel) = &mut sink.panel {
        panel.layer.set_margin(top, 0, 0, left);
        panel.font_scale = font_scale;
        panel.surface.commit();
    }
}

fn open_panel(sink: &mut Sink) {
    if sink.panel.is_some() { return; }
    let anchor = sink.anchor.clone();
    let output = output_for(sink, sink.target_output.as_deref());
    let logical = output_logical_size(sink);

    let surface = sink.compositor.create_surface(&sink.queue, ());
    let layer = sink.layer_shell.get_layer_surface(
        &surface,
        output.as_ref(),
        zwlr_layer_shell_v1::Layer::Overlay,
        "oureq".to_string(),
        &sink.queue,
        (),
    );
    layer.set_anchor(zwlr_layer_surface_v1::Anchor::Top | zwlr_layer_surface_v1::Anchor::Left);
    // Match KeyboardPanel's ExclusionMode.Ignore: margins already include
    // the real bar thickness, and must not be offset by its reserved zone.
    layer.set_exclusive_zone(-1);
    layer.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::OnDemand);

    let PanelGeometry { top, left, width, height, font_scale } =
        panel_geometry(anchor.as_ref(), logical, crate::theme::Theme::load().font_scale());
    layer.set_margin(top, 0, 0, left);
    layer.set_size(width as u32, height as u32);
    // With a viewport the buffer is sized in device pixels and mapped back to
    // the surface; without one, the integer output scale is the best there is.
    let (viewport, fractional) = match (&sink.viewporter, &sink.fractional_scale) {
        (Some(viewporter), Some(manager)) => {
            let viewport = viewporter.get_viewport(&surface, &sink.queue, ());
            viewport.set_destination(width as i32, height as i32);
            (Some(viewport), Some(manager.get_fractional_scale(&surface, &sink.queue, ())))
        }
        _ => {
            surface.set_buffer_scale(output_scale(sink));
            (None, None)
        }
    };
    let scale = output_scale(sink) as f32;
    sink.canvas.scale = scale * font_scale;
    sink.canvas.resize((width as f32 * scale).round() as usize, (height as f32 * scale).round() as usize);
    surface.commit();

    sink.panel = Some(Panel {
        surface,
        layer,
        configured: false,
        size: (width, height),
        scale,
        font_scale,
        buffers: Vec::new(),
        viewport,
        fractional,
    });
    sink.app.opened();
    ui::install_fonts(&sink.context);
    sink.app.apply_style(&sink.context);
    sink.pointer_left_at = None;
    sink.keyboard_focus = false;
    sink.pointer_entered = false;
    sink.interacted = false;
    sink.motion = motion_enabled();
    sink.opened_at = Some(Instant::now());
}

/// Omarchy turns every popup's motion off with Hyprland's `animations:enabled`.
/// An unreadable answer keeps the default, which animates.
fn motion_enabled() -> bool {
    use std::io::{Read, Write};
    let (Some(runtime), Some(instance)) = (
        std::env::var_os("XDG_RUNTIME_DIR"),
        std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE"),
    ) else {
        return true;
    };
    let path = std::path::Path::new(&runtime).join("hypr").join(instance).join(".socket.sock");
    let Ok(mut stream) = std::os::unix::net::UnixStream::connect(path) else { return true };
    let timeout = Some(Duration::from_millis(40));
    if stream.set_read_timeout(timeout).is_err() || stream.set_write_timeout(timeout).is_err() {
        return true;
    }
    let mut reply = String::new();
    if stream.write_all(b"j/getoption animations:enabled").is_err()
        || stream.take(4096).read_to_string(&mut reply).is_err()
    {
        return true;
    }
    let option: serde_json::Value = serde_json::from_str(&reply).unwrap_or_default();
    option["bool"].as_bool().or_else(|| option["int"].as_i64().map(|value| value != 0)).unwrap_or(true)
}

/// One frame of the opening: premultiplied pixels scale as a whole to fade
/// without darkening, while the content slides the last few pixels from the bar.
fn reveal_frame(target: &mut [u8], source: &[u8], stride: usize, progress: f32, travel: f32, edge: Option<BarEdge>) {
    let eased = 1.0 - (1.0 - progress.clamp(0.0, 1.0)).powi(3);
    let shift = ((1.0 - eased) * travel).round() as isize;
    let shift = match edge {
        Some(BarEdge::Top) => shift,
        Some(BarEdge::Bottom) => -shift,
        _ => 0,
    };
    let level = (eased * 256.0) as u32;
    let rows = (source.len() / stride) as isize;
    for (row, line) in target.chunks_exact_mut(stride).enumerate() {
        let from = row as isize + shift;
        if !(0..rows).contains(&from) {
            line.fill(0);
            continue;
        }
        let start = from as usize * stride;
        for (out, value) in line.iter_mut().zip(&source[start..start + stride]) {
            *out = ((u32::from(*value) * level) >> 8) as u8;
        }
    }
}

fn prepare_buffers(sink: &mut Sink) {
    let Some(panel) = &mut sink.panel else { return };
    let (width, height) = panel.pixel_size();
    for _ in 0..2 {
        match create_buffer(&sink.shm, &sink.queue, width, height) {
            Ok(buffer) => panel.buffers.push(buffer),
            Err(error) => {
                eprintln!("oureq: could not allocate a frame buffer: {error}");
                return;
            }
        }
    }
    sink.canvas.resize(width, height);
}

fn create_buffer(
    shm: &wl_shm::WlShm,
    qh: &QueueHandle<Sink>,
    width: usize,
    height: usize,
) -> Result<ShmBuffer, String> {
    let stride = width * 4;
    let length = stride * height;
    let name = CString::new("oureq-frame").unwrap();
    let raw = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
    if raw < 0 {
        return Err("memfd_create failed".into());
    }
    let file = unsafe { OwnedFd::from_raw_fd(raw) };
    if unsafe { libc::ftruncate(file.as_raw_fd(), length as libc::off_t) } < 0 {
        return Err("ftruncate failed".into());
    }
    let map = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            length,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            file.as_raw_fd(),
            0,
        )
    };
    if map == libc::MAP_FAILED {
        return Err("mmap failed".into());
    }
    let pool = shm.create_pool(file.as_fd(), length as i32, qh, ());
    let busy = Arc::new(AtomicBool::new(false));
    let buffer = pool.create_buffer(
        0,
        width as i32,
        height as i32,
        stride as i32,
        wl_shm::Format::Argb8888,
        qh,
        Arc::clone(&busy),
    );
    pool.destroy();
    Ok(ShmBuffer {
        buffer,
        map: map as *mut u8,
        length,
        _file: file,
        busy,
    })
}

fn close_panel(sink: &mut Sink) {
    let Some(panel) = sink.panel.take() else { return };
    for buffer in panel.buffers {
        buffer.buffer.destroy();
    }
    if let Some(viewport) = panel.viewport { viewport.destroy(); }
    if let Some(fractional) = panel.fractional { fractional.destroy(); }
    panel.layer.destroy();
    panel.surface.destroy();
    sink.events.clear();
    sink.keyboard_focus = false;
    sink.pointer_position = None;
    sink.pointer_left_at = None;
}

fn frame(sink: &mut Sink) {
    let Some(panel) = &sink.panel else { return };
    if !panel.configured || panel.buffers.is_empty() {
        return;
    }
    let (width, height) = panel.size;
    let scale = panel.scale;
    let (pixel_width, pixel_height) = panel.pixel_size();
    let reveal = sink.opened_at.filter(|_| sink.motion)
        .map(|opened| opened.elapsed().as_secs_f32() / REVEAL.as_secs_f32())
        .filter(|progress| *progress < 1.0);
    let edge = sink.anchor.as_ref().and_then(|anchor| anchor.position);

    let font_scale = panel.font_scale;
    sink.context.set_pixels_per_point(scale * font_scale);
    let time = sink.started.elapsed().as_secs_f64();
    let raw = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(
            Pos2::ZERO, vec2(width as f32 / font_scale, height as f32 / font_scale),
        )),
        time: Some(time),
        modifiers: sink.modifiers,
        events: std::mem::take(&mut sink.events),
        focused: sink.keyboard_focus,
        ..Default::default()
    };
    let Sink {
        context,
        app,
        textures,
        canvas,
        ..
    } = sink;
    let mut outcome = Outcome::None;
    let output = context.run(raw, |context| {
        outcome = app.panel(context);
    });
    if outcome != Outcome::EscapeConsumed
        && context.input(|input| input.key_pressed(Key::Escape))
    {
        sink.fold = true;
    }
    textures.apply(&output.textures_delta);
    let pixels_per_point = context.pixels_per_point();
    let primitives = context.tessellate(output.shapes, pixels_per_point);
    canvas.clear();
    canvas.scale = scale * font_scale;
    let bands = std::thread::available_parallelism()
        .map(|threads| threads.get().saturating_sub(1).clamp(1, 6))
        .unwrap_or(1);
    canvas.draw_parallel(&primitives, textures, bands);

    let Some(panel) = &mut sink.panel else { return };
    let Some(index) = panel.buffers.iter().position(ShmBuffer::is_free) else {
        return;
    };
    let buffer = &mut panel.buffers[index];
    if buffer.length != canvas.pixels.len() {
        return;
    }
    match reveal {
        Some(progress) => reveal_frame(buffer.pixels(), &canvas.pixels, pixel_width * 4,
            progress, REVEAL_TRAVEL * scale, edge),
        None => buffer.pixels().copy_from_slice(&canvas.pixels),
    }
    buffer.busy.store(true, Ordering::Relaxed);
    panel.surface.attach(Some(&buffer.buffer), 0, 0);
    panel
        .surface
        .damage_buffer(0, 0, pixel_width as i32, pixel_height as i32);
    panel.surface.commit();
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Sink {
    fn event(
        _state: &mut Self,
        _registry: &wl_registry::WlRegistry,
        _event: wl_registry::Event,
        _data: &GlobalListContents,
        _connection: &Connection,
        _handle: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_compositor::WlCompositor, ()> for Sink {
    fn event(
        _state: &mut Self,
        _compositor: &wl_compositor::WlCompositor,
        _event: wl_compositor::Event,
        _data: &(),
        _connection: &Connection,
        _handle: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wayland_client::protocol::wl_region::WlRegion, ()> for Sink {
    fn event(
        _: &mut Self, _: &wayland_client::protocol::wl_region::WlRegion,
        _: wayland_client::protocol::wl_region::Event, _: &(),
        _: &Connection, _: &QueueHandle<Self>,
    ) {}
}

wayland_client::delegate_noop!(Sink: wp_viewporter::WpViewporter);
wayland_client::delegate_noop!(Sink: wp_viewport::WpViewport);
wayland_client::delegate_noop!(Sink: wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1);

impl Dispatch<wp_fractional_scale_v1::WpFractionalScaleV1, ()> for Sink {
    fn event(
        state: &mut Self,
        fractional: &wp_fractional_scale_v1::WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        _data: &(),
        _connection: &Connection,
        _handle: &QueueHandle<Self>,
    ) {
        // The scale arrives in 120ths. A change drops the buffers; the loop
        // allocates them again at the new size before the next frame.
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event
            && let Some(panel) = &mut state.panel
            && panel.fractional.as_ref() == Some(fractional)
        {
            let scale = scale as f32 / 120.0;
            if scale > 0.0 && scale != panel.scale {
                panel.scale = scale;
                for buffer in panel.buffers.drain(..) {
                    buffer.buffer.destroy();
                }
                state.canvas.scale = scale * panel.font_scale;
                state.last_frame = Instant::now() - FRAME_INTERVAL;
            }
        }
    }
}

impl Dispatch<wl_shm::WlShm, ()> for Sink {
    fn event(
        _state: &mut Self,
        _shm: &wl_shm::WlShm,
        _event: wl_shm::Event,
        _data: &(),
        _connection: &Connection,
        _handle: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, ()> for Sink {
    fn event(
        _state: &mut Self,
        _pool: &wl_shm_pool::WlShmPool,
        _event: wl_shm_pool::Event,
        _data: &(),
        _connection: &Connection,
        _handle: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_buffer::WlBuffer, Arc<AtomicBool>> for Sink {
    fn event(
        _state: &mut Self,
        _buffer: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        busy: &Arc<AtomicBool>,
        _connection: &Connection,
        _handle: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            busy.store(false, Ordering::Relaxed);
        }
    }
}

impl Dispatch<wl_surface::WlSurface, ()> for Sink {
    fn event(
        _state: &mut Self,
        _surface: &wl_surface::WlSurface,
        _event: wl_surface::Event,
        _data: &(),
        _connection: &Connection,
        _handle: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for Sink {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _data: &(),
        _connection: &Connection,
        handle: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities { capabilities } = event
            && let WEnum::Value(capabilities) = capabilities
        {
            if capabilities.contains(wl_seat::Capability::Pointer) && state.pointer.is_none() {
                state.pointer = Some(seat.get_pointer(handle, ()));
            }
            if capabilities.contains(wl_seat::Capability::Keyboard) && state.keyboard.is_none() {
                state.keyboard = Some(seat.get_keyboard(handle, ()));
            }
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for Sink {
    fn event(
        state: &mut Self,
        output: &wl_output::WlOutput,
        event: wl_output::Event,
        _data: &(),
        _connection: &Connection,
        _handle: &QueueHandle<Self>,
    ) {
        let Some(entry) = state
            .outputs
            .iter_mut()
            .find(|candidate| candidate.output == *output)
        else {
            return;
        };
        match event {
            wl_output::Event::Mode { flags, width, height, .. } => {
                if flags
                    .into_result()
                    .map(|flags| flags.contains(wl_output::Mode::Current))
                    .unwrap_or(false)
                {
                    entry.width = width;
                    entry.height = height;
                }
            }
            wl_output::Event::Scale { factor } => entry.scale = factor,
            wl_output::Event::Name { name } => entry.name = Some(name),
            _ => {}
        }
    }
}

impl Dispatch<zwlr_layer_shell_v1::ZwlrLayerShellV1, ()> for Sink {
    fn event(
        _state: &mut Self,
        _shell: &zwlr_layer_shell_v1::ZwlrLayerShellV1,
        _event: zwlr_layer_shell_v1::Event,
        _data: &(),
        _connection: &Connection,
        _handle: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for Sink {
    fn event(
        state: &mut Self,
        layer: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _data: &(),
        _connection: &Connection,
        _handle: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                layer.ack_configure(serial);
                if let Some(panel) = &mut state.panel
                    && panel.layer == *layer
                {
                    panel.configured = true;
                    if width > 0 && height > 0 {
                        panel.size = (width as usize, height as usize);
                    }
                    let (width, height) = panel.pixel_size();
                    state.canvas.resize(width, height);
                }
            }
            zwlr_layer_surface_v1::Event::Closed => state.fold = true,
            _ => {}
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for Sink {
    fn event(
        state: &mut Self,
        _pointer: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _data: &(),
        _connection: &Connection,
        _handle: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                surface_x,
                surface_y,
                ..
            }
            | wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                let font_scale = state.panel.as_ref().map(|panel| panel.font_scale).unwrap_or(1.0);
                let position = pos2(surface_x as f32 / font_scale, surface_y as f32 / font_scale);
                state.pointer_position = Some(position);
                state.pointer_left_at = None;
                state.pointer_entered = true;
                state.events.push(Event::PointerMoved(position));
            }
            wl_pointer::Event::Leave { .. } => {
                state.pointer_position = None;
                state.pointer_left_at = Some(Instant::now());
            }
            wl_pointer::Event::Button {
                button,
                state: button_state,
                ..
            } => {
                let Some(position) = state.pointer_position else {
                    return;
                };
                let Some(button) = pointer_button(button) else {
                    return;
                };
                let pressed =
                    matches!(button_state, WEnum::Value(wl_pointer::ButtonState::Pressed));
                if pressed {
                    state.interacted = true;
                    if button == PointerButton::Primary && state.app.press_playback(position) {
                        state.last_frame = Instant::now() - FRAME_INTERVAL;
                    }
                }
                state.events.push(Event::PointerButton {
                    pos: position,
                    button,
                    pressed,
                    modifiers: state.modifiers,
                });
                if pressed {
                    state.pointer_left_at = None;
                }
            }
            wl_pointer::Event::Axis { axis, value, .. } => {
                if matches!(axis, WEnum::Value(wl_pointer::Axis::VerticalScroll)) {
                    state.events.push(Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Point,
                        delta: Vec2::new(
                            0.0,
                            (value * -18.0) as f32
                                / state.panel.as_ref().map(|panel| panel.font_scale).unwrap_or(1.0),
                        ),
                        modifiers: state.modifiers,
                    });
                }
            }
            _ => {}
        }
    }
}

fn pointer_button(button: u32) -> Option<PointerButton> {
    match button {
        0x110 => Some(PointerButton::Primary),
        0x111 => Some(PointerButton::Secondary),
        0x112 => Some(PointerButton::Middle),
        0x113 => Some(PointerButton::Extra1),
        0x114 => Some(PointerButton::Extra2),
        _ => None,
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for Sink {
    fn event(
        state: &mut Self,
        _keyboard: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _data: &(),
        _connection: &Connection,
        _handle: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Keymap { format, fd, size } => {
                if format != WEnum::Value(wl_keyboard::KeymapFormat::XkbV1) {
                    return;
                }
                let map = unsafe {
                    libc::mmap(
                        std::ptr::null_mut(),
                        size as usize,
                        libc::PROT_READ,
                        libc::MAP_PRIVATE,
                        fd.as_raw_fd(),
                        0,
                    )
                };
                if map == libc::MAP_FAILED {
                    return;
                }
                let text =
                    unsafe { std::slice::from_raw_parts(map as *const u8, size as usize).to_vec() };
                unsafe {
                    libc::munmap(map, size as usize);
                }
                drop(fd);
                let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
                if let Some(keymap) = xkb::Keymap::new_from_string(
                    &context,
                    keymap_text(&text),
                    xkb::KEYMAP_FORMAT_TEXT_V1,
                    xkb::KEYMAP_COMPILE_NO_FLAGS,
                ) {
                    state.keymap_state = Some(xkb::State::new(&keymap));
                }
            }
            wl_keyboard::Event::Enter { .. } => {
                state.keyboard_focus = true;
                state.pointer_left_at = None;
            }
            wl_keyboard::Event::Leave { .. } => {
                state.keyboard_focus = false;
                // A compositor may hand a fresh layer surface the keyboard and
                // take it back while it maps. Only a leave after the owner has
                // actually worked in the panel is the click-away gesture.
                if state.interacted
                    && state
                        .opened_at
                        .is_some_and(|opened| opened.elapsed() > Duration::from_millis(300))
                {
                    state.fold = true;
                }
            }
            wl_keyboard::Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                ..
            } => {
                const SHIFT: u32 = 1 << 0;
                const CONTROL: u32 = 1 << 2;
                const ALT: u32 = 1 << 3;
                const SUPER: u32 = 1 << 6;
                state.modifiers = Modifiers {
                    alt: mods_depressed & ALT != 0,
                    ctrl: mods_depressed & CONTROL != 0,
                    shift: mods_depressed & SHIFT != 0,
                    mac_cmd: false,
                    command: mods_depressed & SUPER != 0,
                };
                if let Some(keymap) = &mut state.keymap_state {
                    keymap.update_mask(mods_depressed, mods_latched, mods_locked, 0, 0, 0);
                }
            }
            wl_keyboard::Event::Key {
                key,
                state: key_state,
                ..
            } => {
                let pressed = matches!(key_state, WEnum::Value(wl_keyboard::KeyState::Pressed));
                let Some(keymap) = &mut state.keymap_state else {
                    return;
                };
                let code = key + 8;
                keymap.update_key(
                    xkb::Keycode::new(code),
                    if pressed {
                        xkb::KeyDirection::Down
                    } else {
                        xkb::KeyDirection::Up
                    },
                );
                if !pressed {
                    return;
                }
                let keysym = keymap.key_get_one_sym(xkb::Keycode::new(code));
                let transport_key = match keysym.raw() {
                    0x20 => Some(false), // Space when not editing another control.
                    0xff0d => Some(true), // Enter on the focused playback button.
                    _ => None,
                };
                if let Some(enter) = transport_key
                    && state.panel.is_some()
                    && state.modifiers == Modifiers::NONE
                    && state.app.press_playback_key(&state.context, enter)
                {
                    state.last_frame = Instant::now() - FRAME_INTERVAL;
                    return;
                }
                // egui has no clipboard of its own here: Ctrl+V reads the
                // compositor's, so a key or a preset name pastes as anywhere else.
                if (state.modifiers.ctrl || state.modifiers.command) && !state.modifiers.alt
                    && matches!(keysym.raw(), 0x76 | 0x56)
                    && let Some(text) = clipboard_text()
                {
                    state.events.push(Event::Paste(text));
                }
                if let Some(key) = egui_key(keysym) {
                    state.events.push(Event::Key {
                        key,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers: state.modifiers,
                    });
                }
                if !state.modifiers.ctrl && !state.modifiers.command {
                    let text = keymap.key_get_utf8(xkb::Keycode::new(code));
                    if text.chars().any(|character| !character.is_control()) {
                        state.events.push(Event::Text(text));
                    }
                }
            }
            _ => {}
        }
    }
}

/// Text on the Wayland clipboard, through Omarchy's wl-clipboard, bounded so a
/// pasted file or image never reaches a single-line field.
fn clipboard_text() -> Option<String> {
    let output = std::process::Command::new("wl-paste")
        .args(["--no-newline", "--type", "text/plain"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output().ok()?;
    if !output.status.success() || output.stdout.len() > 4096 { return None; }
    String::from_utf8(output.stdout).ok()
}

fn toggle_repeats(last: Option<Instant>, now: Instant) -> bool {
    last.is_some_and(|last| now.duration_since(last) < TOGGLE_FLOOR)
}

/// The keymap a compositor sends is NUL-terminated, and the xkb binding
/// rejects a string that still carries the terminator. Cut the text at the
/// first NUL and hand that over.
fn keymap_text(bytes: &[u8]) -> String {
    let end = bytes
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

fn egui_key(keysym: xkb::Keysym) -> Option<Key> {
    let raw = keysym.raw();
    let key = match raw {
        0xff1b => Key::Escape,
        0xff0d => Key::Enter,
        0xff09 => Key::Tab,
        0xff08 => Key::Backspace,
        0xffff => Key::Delete,
        0xff51 => Key::ArrowLeft,
        0xff53 => Key::ArrowRight,
        0xff52 => Key::ArrowUp,
        0xff54 => Key::ArrowDown,
        0xff50 => Key::Home,
        0xff57 => Key::End,
        0xff55 => Key::PageUp,
        0xff56 => Key::PageDown,
        0x20 => Key::Space,
        0x2d => Key::Minus,
        0x3d => Key::Equals,
        0x2e => Key::Period,
        0x2c => Key::Comma,
        0x2f => Key::Slash,
        0x5c => Key::Backslash,
        0x3b => Key::Semicolon,
        0x60 => Key::Backtick,
        0x3f => Key::Questionmark,
        _ => {
            if (0x61..=0x7a).contains(&raw) {
                return Key::from_name(&char::from(raw as u8).to_string());
            }
            if (0x30..=0x39).contains(&raw) {
                return Key::from_name(&char::from(raw as u8).to_string());
            }
            return None;
        }
    };
    Some(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn panel_anchor(height: i32, gap: i32) -> Anchor {
        Anchor { y: 0, height, gap, ..Default::default() }
    }

    fn assert_panel_fits(
        geometry: &PanelGeometry,
        anchor: &Anchor,
        logical: (i32, i32),
        requested_font_scale: f32,
    ) {
        assert_eq!(geometry.top, anchor.y + anchor.height + anchor.gap);
        assert!(geometry.left >= anchor.gap);
        assert_eq!(logical.0 - geometry.left - geometry.width as i32, anchor.gap);
        assert!(geometry.top + geometry.height as i32 <= logical.1 - anchor.gap);
        assert!(geometry.font_scale > 0.0 && geometry.font_scale <= requested_font_scale);
        // Surface dimensions preserve the requested uniform layout scale,
        // allowing only the existing half-logical-pixel raster rounding.
        for (extent, reference) in [
            (geometry.width, PANEL_WIDTH),
            (geometry.height, PANEL_HEIGHT),
        ] {
            let content_extent = reference as f32 * geometry.font_scale;
            assert!((extent as f32 - content_extent).abs() <= 0.501);
        }
    }

    #[test]
    fn panel_geometry_preserves_real_bar_spacing() {
        let anchor = panel_anchor(32, 5);
        let geometry = panel_geometry(Some(&anchor), Some((1920, 1080)), 1.0);
        assert_eq!((geometry.top, geometry.left), (37, 1395));
        assert_eq!((geometry.width, geometry.height), (520, 596));
        assert_eq!(geometry.font_scale, 1.0);
        assert_panel_fits(&geometry, &anchor, (1920, 1080), 1.0);
    }

    #[test]
    fn panel_geometry_tracks_changed_bar_height_position_and_gap() {
        let mut anchor = panel_anchor(44, 11);
        anchor.y = 8;
        let geometry = panel_geometry(Some(&anchor), Some((1920, 1080)), 1.0);
        assert_eq!((geometry.top, geometry.left), (63, 1389));
        assert_eq!((geometry.width, geometry.height), (520, 596));
        assert_panel_fits(&geometry, &anchor, (1920, 1080), 1.0);
    }

    #[test]
    fn panel_geometry_uses_logical_monitor_sizes_without_scaling_them_twice() {
        let anchor = panel_anchor(32, 5);
        // Logical sizes supplied by the bar for 1920x1080 at 125%, 150%,
        // and 175%, and 3840x2160 at 150%. wl_output's integer buffer scale
        // must not divide these bounds again.
        for logical in [(1536, 864), (1280, 720), (1097, 617), (2560, 1440)] {
            let geometry = panel_geometry(Some(&anchor), Some(logical), 1.0);
            assert_panel_fits(&geometry, &anchor, logical, 1.0);
            if logical.1 >= 638 {
                assert_eq!((geometry.width, geometry.height), (520, 596));
                assert_eq!(geometry.font_scale, 1.0);
            } else {
                assert_eq!(geometry.height, 575);
                assert_eq!(geometry.font_scale, 575.0 / 596.0);
            }
        }
    }

    #[test]
    fn panel_geometry_scales_the_whole_layout_with_os_fonts() {
        let anchor = panel_anchor(32, 5);
        for (font_scale, expected_size) in [
            (0.75, (390, 447)),
            (12.0 / 14.0, (446, 511)),
            (1.25, (650, 745)),
            (18.0 / 14.0, (669, 766)),
            (1.5, (780, 894)),
        ] {
            let geometry = panel_geometry(Some(&anchor), Some((1920, 1200)), font_scale);
            assert_eq!(geometry.font_scale, font_scale);
            assert_eq!((geometry.width, geometry.height), expected_size);
            assert_panel_fits(&geometry, &anchor, (1920, 1200), font_scale);
        }
    }

    #[test]
    fn panel_geometry_fits_cramped_screens_in_both_dimensions() {
        let anchor = panel_anchor(32, 5);
        for logical in [(800, 600), (1024, 600), (640, 480), (480, 800), (960, 540)] {
            for requested_font_scale in [1.0, 1.5] {
                let geometry =
                    panel_geometry(Some(&anchor), Some(logical), requested_font_scale);
                assert_panel_fits(&geometry, &anchor, logical, requested_font_scale);
                let expected_scale = ((logical.0 - 10) as f32 / 520.0)
                    .min((logical.1 - 42) as f32 / 596.0);
                assert_eq!(geometry.font_scale, expected_scale);
            }
        }
    }

    #[test]
    fn anchor_keeps_screen_geometry_with_the_old_motion_slot() {
        let anchor = Anchor::parse("0,0,24,32,DP-1,7,180,960,720").unwrap();
        assert_eq!(anchor.gap, 7);
        assert_eq!(anchor.logical_size, Some((960, 720)));
        assert_eq!(anchor.position, None);
        assert_eq!(anchor.bar_thickness, None);
    }

    #[test]
    fn panel_geometry_follows_all_four_bar_orientations() {
        let logical = (1920, 1080);
        let top = Anchor::parse("900,0,30,26,DP-1,6,0,1920,1080,top,32").unwrap();
        let top_geo = panel_geometry(Some(&top), Some(logical), 1.0);
        assert_eq!(top_geo.top, 38);
        assert_eq!(top_geo.left, 900 + 15 - 260);

        let bottom = Anchor::parse("900,0,30,26,DP-1,6,0,1920,1080,bottom,32").unwrap();
        let bottom_geo = panel_geometry(Some(&bottom), Some(logical), 1.0);
        assert_eq!(bottom_geo.top, 1080 - 32 - 596 - 6);
        assert_eq!(bottom_geo.left, 900 + 15 - 260);

        let left = Anchor::parse("0,500,28,28,DP-1,6,0,1920,1080,left,28").unwrap();
        let left_geo = panel_geometry(Some(&left), Some(logical), 1.0);
        assert_eq!(left_geo.left, 34);
        assert_eq!(left_geo.top, 500 + 14 - 298);

        let right = Anchor::parse("0,500,28,28,DP-1,6,0,1920,1080,right,28").unwrap();
        let right_geo = panel_geometry(Some(&right), Some(logical), 1.0);
        assert_eq!(right_geo.left, 1920 - 28 - 520 - 6);
        assert_eq!(right_geo.top, 500 + 14 - 298);
    }

    #[test]
    fn a_keymap_is_cut_at_its_terminator() {
        let map = b"xkb_keymap {\n\txkb_keycodes { };\n};\n\0";
        let text = keymap_text(map);
        assert!(text.starts_with("xkb_keymap {"));
        assert!(text.ends_with("};\n"));
        assert!(!text.contains('\u{0}'));
    }

    #[test]
    fn a_keymap_without_a_terminator_is_kept_whole() {
        assert_eq!(keymap_text(b"xkb_keymap {}"), "xkb_keymap {}");
        assert_eq!(keymap_text(b""), "");
    }

    #[test]
    fn a_real_keymap_compiles_after_the_terminator_is_cut() {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = xkb::Keymap::new_from_names(&context, "", "", "", "", None, 0)
            .expect("the system keymap compiles");
        let mut text = keymap
            .get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1)
            .into_bytes();
        text.push(0);
        let compiled = xkb::Keymap::new_from_string(
            &context,
            keymap_text(&text),
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        );
        assert!(compiled.is_some(), "the compositor's keymap did not compile");
    }

    #[test]
    fn a_press_and_release_pair_is_one_toggle() {
        let start = Instant::now();
        assert!(!toggle_repeats(None, start));
        assert!(toggle_repeats(Some(start), start + Duration::from_millis(60)));
        assert!(toggle_repeats(Some(start), start + Duration::from_millis(270)));
        assert!(!toggle_repeats(Some(start), start + Duration::from_millis(400)));
    }

    #[test]
    fn an_anchor_parses_what_the_bar_sends() {
        let anchor = Anchor::parse("1200,0,30,26,DP-1").expect("an anchor");
        assert_eq!((anchor.x, anchor.y), (1200, 0));
        assert_eq!((anchor.width, anchor.height), (30, 26));
        assert_eq!(anchor.screen.as_deref(), Some("DP-1"));
        assert_eq!(Anchor::parse("1200,0,30,26,").unwrap().screen, None);
        assert!(Anchor::parse("not an anchor").is_none());
    }

    #[test]
    fn the_pointer_buttons_match_the_protocol() {
        assert!(matches!(pointer_button(0x110), Some(PointerButton::Primary)));
        assert!(matches!(pointer_button(0x111), Some(PointerButton::Secondary)));
        assert!(matches!(pointer_button(0x112), Some(PointerButton::Middle)));
        assert!(pointer_button(0x999).is_none());
    }
}
