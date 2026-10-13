//! The compositor's state and the Wayland protocols it speaks: just enough
//! of a desktop for apps to map windows nobody local sees. Windows sit in a
//! Smithay [`Space`] on one virtual output; parentless ones fill it, dialogs
//! are centred over their parent, and popups (menus, tooltips) belong to
//! their window. Pictures are drawn with the pixman renderer, in software.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context as _, Result};
use smithay::backend::allocator::Fourcc;
use smithay::backend::input::{Axis, AxisSource, ButtonState, KeyState};
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement;
use smithay::backend::renderer::pixman::PixmanRenderer;
use smithay::backend::renderer::utils::on_commit_buffer_handler;
use smithay::backend::renderer::{Bind, Offscreen};
use smithay::desktop::{
    find_popup_root_surface, get_popup_toplevel_coords, PopupKind, PopupManager, Space, Window,
    WindowSurfaceType,
};
use smithay::input::keyboard::{FilterResult, Keycode, XkbConfig};
use smithay::input::pointer::{AxisFrame, ButtonEvent, CursorImageStatus, MotionEvent};
use smithay::input::{Seat, SeatHandler, SeatState};
use smithay::output::{Mode, Output, PhysicalProperties, Scale, Subpixel};
use smithay::reexports::wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1;
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
use smithay::reexports::wayland_server::backend::{ClientData, ClientId, DisconnectReason};
use smithay::reexports::wayland_server::protocol::{wl_buffer, wl_seat, wl_surface::WlSurface};
use smithay::reexports::wayland_server::{Client, Display, DisplayHandle, Resource};
use smithay::utils::{IsAlive, Logical, Point, Rectangle, Serial, Size, Transform, SERIAL_COUNTER};
use smithay::wayland::buffer::BufferHandler;
use smithay::wayland::compositor::{
    get_parent, is_sync_subsurface, with_states, CompositorClientState, CompositorHandler,
    CompositorState,
};
use smithay::wayland::output::{OutputHandler, OutputManagerState};
use smithay::wayland::selection::data_device::{
    set_data_device_focus, ClientDndGrabHandler, DataDeviceHandler, DataDeviceState,
    ServerDndGrabHandler,
};
use smithay::wayland::selection::SelectionHandler;
use smithay::wayland::shell::xdg::decoration::{XdgDecorationHandler, XdgDecorationState};
use smithay::wayland::shell::xdg::{
    PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
    XdgToplevelSurfaceData,
};
use smithay::wayland::shm::{ShmHandler, ShmState};
use smithay::wayland::viewporter::ViewporterState;
use smithay::{
    delegate_compositor, delegate_data_device, delegate_output, delegate_seat, delegate_shm,
    delegate_viewporter, delegate_xdg_decoration, delegate_xdg_shell,
};

use ocu_core::image::Order;
use ocu_core::keys::us_key;
use ocu_core::{Frame, MouseButton, Rect, WindowInfo};

use super::Shared;

/// Linux's button codes, which `wl_pointer` speaks.
fn button_code(b: MouseButton) -> u32 {
    match b {
        MouseButton::Left => 0x110,
        MouseButton::Right => 0x111,
        MouseButton::Middle => 0x112,
    }
}

/// What OCU knows about a window beside Smithay: its id in `list_windows`,
/// and for a dialog whether it has been put over its parent yet.
struct Meta {
    id: u64,
    placed: AtomicBool,
}

fn meta(w: &Window) -> &Meta {
    w.user_data()
        .get::<Meta>()
        .expect("every window gets its meta when made")
}

pub(super) struct State {
    pub dh: DisplayHandle,
    compositor: CompositorState,
    xdg: XdgShellState,
    shm: ShmState,
    seat_state: SeatState<State>,
    data_device: DataDeviceState,
    // Held for their globals, which go when they are dropped.
    _decoration: XdgDecorationState,
    _viewporter: ViewporterState,
    _outputs: OutputManagerState,
    pub seat: Seat<State>,
    pub output: Output,
    pub space: Space<Window>,
    pub popups: PopupManager,
    /// The output's size, which parentless windows are configured to fill.
    pub size: Size<i32, Logical>,
    started: Instant,
    next_window: u64,
    shared: Arc<Shared>,
    /// Popups that asked for a grab (open menus), oldest first: a press
    /// outside them closes them, as on a desktop.
    grabs: Vec<PopupKind>,
    /// Windows that said they are dialogs, to settle after dispatching:
    /// Smithay tells us while it holds their state.
    reparented: Vec<ToplevelSurface>,
}

impl State {
    pub fn new(dh: &DisplayHandle, size: Size<i32, Logical>, shared: Arc<Shared>) -> Result<Self> {
        let mut seat_state = SeatState::new();
        let mut seat = seat_state.new_wl_seat(dh, "ocu");
        // A rate of 0 turns off the app's own key repeat: a key the agent
        // holds for a moment must never type twice. A person's held key
        // repeats through their browser's own repeated presses instead.
        seat.add_keyboard(XkbConfig::default(), 600, 0)
            .map_err(|e| {
                anyhow!("no keyboard ({e:?}); is xkb-data (xkeyboard-config) installed?")
            })?;
        seat.add_pointer();

        let output = Output::new(
            "OCU-1".into(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: "OpenComputerUse".into(),
                model: "Virtual".into(),
            },
        );
        let _global = output.create_global::<State>(dh);
        let mut space = Space::default();
        let mut state = Self {
            dh: dh.clone(),
            compositor: CompositorState::new::<Self>(dh),
            xdg: XdgShellState::new::<Self>(dh),
            shm: ShmState::new::<Self>(dh, vec![]),
            data_device: DataDeviceState::new::<Self>(dh),
            _decoration: XdgDecorationState::new::<Self>(dh),
            _viewporter: ViewporterState::new::<Self>(dh),
            _outputs: OutputManagerState::new_with_xdg_output::<Self>(dh),
            seat_state,
            seat,
            output: output.clone(),
            space: {
                space.map_output(&output, (0, 0));
                space
            },
            popups: PopupManager::default(),
            size,
            started: Instant::now(),
            next_window: 1,
            shared,
            grabs: Vec::new(),
            reparented: Vec::new(),
        };
        state.set_output_size(size);
        Ok(state)
    }

    pub fn now(&self) -> Duration {
        self.started.elapsed()
    }

    fn millis(&self) -> u32 {
        self.now().as_millis() as u32
    }

    /// Something on screen may have changed.
    pub fn damaged(&self) {
        self.shared.generation.fetch_add(1, Ordering::Relaxed);
    }

    pub fn set_output_size(&mut self, size: Size<i32, Logical>) {
        self.size = size;
        let mode = Mode {
            size: (size.w, size.h).into(),
            refresh: 60_000,
        };
        self.output.change_current_state(
            Some(mode),
            Some(Transform::Normal),
            Some(Scale::Integer(1)),
            Some((0, 0).into()),
        );
        self.output.set_preferred(mode);
        for w in self.space.elements() {
            let Some(toplevel) = w.toplevel() else {
                continue;
            };
            if toplevel.parent().is_none() {
                toplevel.with_pending_state(|s| s.size = Some(size));
                toplevel.send_pending_configure();
            }
        }
        self.damaged();
    }

    fn window_for(&self, surface: &WlSurface) -> Option<Window> {
        self.space
            .elements()
            .find(|w| w.toplevel().is_some_and(|t| t.wl_surface() == surface))
            .cloned()
    }

    /// Windows with something drawn, topmost first.
    pub fn windows(&self) -> Vec<Window> {
        self.space
            .elements()
            .rev()
            .filter(|w| !w.bbox().size.is_empty())
            .cloned()
            .collect()
    }

    pub fn info(&self, w: &Window) -> WindowInfo {
        let title = w
            .toplevel()
            .map(|t| {
                with_states(t.wl_surface(), |s| {
                    s.data_map
                        .get::<XdgToplevelSurfaceData>()
                        .and_then(|d| d.lock().unwrap().title.clone())
                })
                .unwrap_or_default()
            })
            .unwrap_or_default();
        let g = self.space.element_geometry(w).unwrap_or_default();
        WindowInfo {
            id: meta(w).id,
            title,
            frame: Rect {
                x: g.loc.x as f64,
                y: g.loc.y as f64,
                width: g.size.w as f64,
                height: g.size.h as f64,
            },
            on_screen: true,
        }
    }

    /// `window`, or the topmost one.
    pub fn window(&self, window: Option<u64>) -> Result<Window> {
        let windows = self.windows();
        match window {
            Some(id) => windows
                .into_iter()
                .find(|w| meta(w).id == id)
                .ok_or_else(|| anyhow!("the session has no window {id}; call list_windows")),
            None => windows
                .into_iter()
                .next()
                .ok_or_else(|| anyhow!("the app has no windows (yet)")),
        }
    }

    /// Apps say a window is a dialog after making it: it then keeps its own
    /// size and goes over its parent.
    pub fn settle_parents(&mut self) {
        for surface in std::mem::take(&mut self.reparented) {
            let Some(w) = self.window_for(surface.wl_surface()) else {
                continue;
            };
            if surface.parent().is_some() {
                surface.with_pending_state(|s| {
                    s.states.unset(xdg_toplevel::State::Maximized);
                    s.size = None;
                });
                surface.send_pending_configure();
                meta(&w).placed.store(false, Ordering::Relaxed);
                self.place(&w);
            }
        }
    }

    /// Lets every surface draw its next frame.
    pub fn send_frames(&self) {
        let now = self.now();
        for w in self.space.elements() {
            w.send_frame(&self.output, now, Some(Duration::ZERO), |_, _| None);
        }
    }

    /// The surface under `pos` (output coordinates) and where its origin is.
    fn surface_under(&self, pos: Point<f64, Logical>) -> Option<(WlSurface, Point<f64, Logical>)> {
        let (w, at) = self.space.element_under(pos)?;
        w.surface_under(pos - at.to_f64(), WindowSurfaceType::ALL)
            .map(|(s, p)| (s, (p + at).to_f64()))
    }

    /// Gives `w` the keyboard, unless it already has it, or one of its
    /// menus does.
    pub fn focus(&mut self, w: &Window) {
        let Some(root) = w.toplevel().map(|t| t.wl_surface().clone()) else {
            return;
        };
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let current = keyboard.current_focus();
        let inside = current.as_ref().is_some_and(|f| {
            *f == root
                || self.grabs.iter().any(|p| {
                    p.wl_surface() == f && find_popup_root_surface(p).ok() == Some(root.clone())
                })
        });
        if !inside {
            keyboard.set_focus(self, Some(root), SERIAL_COUNTER.next_serial());
        }
        self.space.raise_element(w, true);
    }

    pub fn pointer_to(&mut self, pos: Point<f64, Logical>) {
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let under = self.surface_under(pos);
        let time = self.millis();
        pointer.motion(
            self,
            under,
            &MotionEvent {
                location: pos,
                serial: SERIAL_COUNTER.next_serial(),
                time,
            },
        );
        pointer.frame(self);
    }

    pub fn button(&mut self, b: MouseButton, down: bool) {
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        if down {
            let pos = pointer.current_location();
            let under = self.surface_under(pos).map(|(s, _)| s);
            // A press outside the open menus closes them, newest first.
            if !self.grabs.is_empty()
                && !under
                    .as_ref()
                    .is_some_and(|s| self.grabs.iter().any(|p| p.wl_surface() == s))
            {
                for popup in std::mem::take(&mut self.grabs).iter().rev() {
                    if let Ok(root) = find_popup_root_surface(popup) {
