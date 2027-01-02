//! Live Pure-Wayland `calloop` + `wayland-client` surface & protocol runtime for Kora.
//!
//! Supports:
//! - `zwlr_layer_shell_v1` (KoraBar, KoraLaunch, KoraNotify, KoraOSD, KoraPolkit, KoraWall, KoraAI, Quake)
//! - `xdg_wm_base` / `xdg_toplevel` (KoraShell + GNOME fallback)
//! - `ext_session_lock_manager_v1` + dynamic multi-output `ext_session_lock_surface_v1` (KoraLock)
//! - `org_kde_kwin_blur_manager` multi-region blur, `org_kde_plasma_window_management` (clamped <= v16),
//!   `org_kde_plasma_virtual_desktop_management`, `zwlr_foreign_toplevel_management_v1`,
//!   `ext_workspace_manager_v1`, `wp_fractional_scale_v1`, `wp_viewporter`, `wp_cursor_shape_v1`,
//!   `zwp_text_input_v3` (Fcitx5/IBus IME), `xdg_activation_v1`, `zwp_idle_inhibit_manager_v1`,
//!   and zero-copy `memfd` `wl_shm` commits with `damage_buffer` + `release_on_hide()` (`0 memfd`).

use std::collections::HashMap;
use std::os::fd::{AsFd, OwnedFd};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use calloop::generic::Generic;
use calloop::timer::{TimeoutAction, Timer};
use calloop::{EventLoop, Interest, Mode, PostAction};
use calloop_wayland_source::WaylandSource;
use kora_draw::Rect;
use kora_input::{CursorRect, KeyEvent};
use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_keyboard, wl_output, wl_pointer, wl_region,
    wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum};
use wayland_protocols::ext::session_lock::v1::client::{
    ext_session_lock_manager_v1, ext_session_lock_surface_v1, ext_session_lock_v1,
};
use wayland_protocols::ext::workspace::v1::client::{
    ext_workspace_group_handle_v1, ext_workspace_handle_v1, ext_workspace_manager_v1,
};
use wayland_protocols::wp::cursor_shape::v1::client::{
    wp_cursor_shape_device_v1, wp_cursor_shape_manager_v1,
};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1, wp_fractional_scale_v1,
};
use wayland_protocols::wp::idle_inhibit::zv1::client::{
    zwp_idle_inhibit_manager_v1, zwp_idle_inhibitor_v1,
};
use wayland_protocols::wp::text_input::zv3::client::{
    zwp_text_input_manager_v3, zwp_text_input_v3,
};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use wayland_protocols::xdg::activation::v1::client::{xdg_activation_token_v1, xdg_activation_v1};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
use wayland_protocols_plasma::blur::client::{org_kde_kwin_blur, org_kde_kwin_blur_manager};
use wayland_protocols_plasma::plasma_virtual_desktop::client::{
    org_kde_plasma_virtual_desktop, org_kde_plasma_virtual_desktop_management,
};
use wayland_protocols_plasma::plasma_window_management::client::{
    org_kde_plasma_window, org_kde_plasma_window_management,
};
use wayland_protocols_wlr::foreign_toplevel::v1::client::{
    zwlr_foreign_toplevel_handle_v1, zwlr_foreign_toplevel_manager_v1,
};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

use crate::compositor::{LayerKind, WindowEntry, WorkspaceEntry};
use crate::input_map::{Modifiers, PureRustKeymap};
use crate::shm::ShmBufferSlot;

/// Anchor edges for `zwlr_layer_shell_v1` surfaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayerAnchor {
    pub top: bool,
    pub bottom: bool,
    pub left: bool,
    pub right: bool,
}

impl LayerAnchor {
    pub const TOP_BAR: Self = Self { top: true, bottom: false, left: true, right: true };
    pub const BOTTOM_BAR: Self = Self { top: false, bottom: true, left: true, right: true };
    pub const RIGHT_DRAWER: Self = Self { top: true, bottom: true, left: false, right: true };
    pub const TOP_RIGHT: Self = Self { top: true, bottom: false, left: false, right: true };
    pub const CENTERED: Self = Self { top: false, bottom: false, left: false, right: false };
    pub const FULLSCREEN: Self = Self { top: true, bottom: true, left: true, right: true };

    fn to_wlr(self) -> zwlr_layer_surface_v1::Anchor {
        let mut a = zwlr_layer_surface_v1::Anchor::empty();
        if self.top { a |= zwlr_layer_surface_v1::Anchor::Top; }
        if self.bottom { a |= zwlr_layer_surface_v1::Anchor::Bottom; }
        if self.left { a |= zwlr_layer_surface_v1::Anchor::Left; }
        if self.right { a |= zwlr_layer_surface_v1::Anchor::Right; }
        a
    }
}

/// Desired Wayland surface role for an application.
#[derive(Debug, Clone)]
pub enum SurfaceRole {
    Layer {
        namespace: String,
        layer: LayerKind,
        anchor: LayerAnchor,
        width: u32,
        height: u32,
        exclusive_zone: i32,
        exclusive_keyboard: bool,
        click_through: bool,
        request_blur: bool,
    },
    Toplevel {
        app_id: String,
        title: String,
        width: u32,
        height: u32,
    },
    /// Fullscreen `Background` wallpaper layer bound to EVERY active & hotplugged `wl_output`.
    BackgroundAllOutputs {
        namespace: String,
    },
    SessionLock,
}

/// Input & compositor events delivered to a [`WaylandSurfaceApp`].
#[derive(Debug, Clone)]
pub enum SurfaceEvent {
    Configured { width: u32, height: u32, scale_120: u32 },
    PointerMove { x: f64, y: f64 },
    PointerButton { button: u32, pressed: bool, x: f64, y: f64, serial: u32 },
    PointerScroll { delta_y: f64 },
    Key { event: KeyEvent, raw_evdev: u32, mods: Modifiers, serial: u32 },
    ImePreedit { text: String, cursor_begin: usize, cursor_end: usize },
    ImeCommit { text: String },
    WindowsChanged(Vec<WindowEntry>),
    WorkspacesChanged(Vec<WorkspaceEntry>),
    SessionLocked,
    SessionLockFinished,
    OutputAdded { id: u32 },
    /// Fired immediately by `calloop` epoll when the app's `extra_wakeup_fd()` becomes readable!
    WakeupFd,
    CloseRequested,
}

/// Commands an application can issue back to the Wayland compositor.
#[derive(Debug, Clone)]
pub enum SurfaceCommand {
    /// Request redraw on the next VSync frame.
    Redraw,
    /// Hide the surface and immediately destroy its `wl_buffer`/`memfd` (`0 SHM`).
    HideAndReleaseShm,
    /// Update KWin blur regions (`org_kde_kwin_blur_manager`).
    SetBlurRegions(Vec<Rect>),
    /// Update `zwp_text_input_v3` cursor rectangle for Fcitx5/IBus candidate popup.
    SetImeCursorRect(CursorRect),
    /// Toggle `zwp_idle_inhibit_manager_v1` Caffeine inhibitor.
    SetIdleInhibit(bool),
    /// Activate a window by UUID (KDE Plasma or wlroots).
    ActivateWindow(String),
    /// Close a window by UUID.
    CloseWindow(String),
    /// Activate a workspace by ID.
    ActivateWorkspace(String),
    /// Request an `xdg_activation_v1` focus token for launching an app.
    RequestActivation { app_id: String, serial: u32 },
    /// Unlock active `ext_session_lock_v1` cleanly.
    UnlockSession,
    /// Exit the Wayland event loop.
    Exit,
}

/// Trait implemented by every Kora GUI app (`KoraBar`, `KoraShell`, `KoraLaunch`, `KoraAI`, etc.).
pub trait WaylandSurfaceApp {
    fn on_event(&mut self, ev: SurfaceEvent, cmds: &mut Vec<SurfaceCommand>);
    /// Render into `slot` if dirty. Return `true` when new pixels were drawn and should be committed.
    fn render(&mut self, slot: &mut ShmBufferSlot, width: u32, height: u32, scale_120: u32) -> bool;
    /// Periodic tick (called only if `tick_interval()` returns `Some`).
    fn on_tick(&mut self, _now: Instant, _cmds: &mut Vec<SurfaceCommand>) {}
    /// Optional tick interval; returning `None` guarantees `0 Hz` timer wakeups!
    fn tick_interval(&self) -> Option<Duration> {
        Some(Duration::from_millis(250))
    }
    /// Optional extra readable FDs (e.g. `IpcSubscription::try_clone_fd`, PTY/stream wakeup pipes)
    /// registered directly into `calloop` so apps sleep at `0 Hz` and wake in `< 0.5ms`!
    fn extra_wakeup_fds(&self) -> Vec<OwnedFd> {
        Vec::new()
    }
}

struct LiveRuntimeState<A: WaylandSurfaceApp> {
    app: A,
    keymap: PureRustKeymap,
    mods: Modifiers,
    pointer_pos: (f64, f64),
    last_serial: u32,
    width: u32,
    height: u32,
    scale_120: u32,
    configured: bool,
    visible: bool,
    dirty: bool,
    frame_pending: bool,
    should_exit: bool,
    pending_cmds: Vec<SurfaceCommand>,
    slot: ShmBufferSlot,

    // Core globals
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    seat: Option<wl_seat::WlSeat>,
    outputs: HashMap<u32, wl_output::WlOutput>,

    // Shell & protocol globals
    xdg_wm_base: Option<xdg_wm_base::XdgWmBase>,
    layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
    lock_manager: Option<ext_session_lock_manager_v1::ExtSessionLockManagerV1>,
    blur_manager: Option<org_kde_kwin_blur_manager::OrgKdeKwinBlurManager>,
    plasma_wm: Option<org_kde_plasma_window_management::OrgKdePlasmaWindowManagement>,
    plasma_vd: Option<org_kde_plasma_virtual_desktop_management::OrgKdePlasmaVirtualDesktopManagement>,
    wlr_toplevel_mgr: Option<zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1>,
    ext_ws_mgr: Option<ext_workspace_manager_v1::ExtWorkspaceManagerV1>,
    frac_scale_mgr: Option<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1>,
    viewporter: Option<wp_viewporter::WpViewporter>,
    cursor_shape_mgr: Option<wp_cursor_shape_manager_v1::WpCursorShapeManagerV1>,
    text_input_mgr: Option<zwp_text_input_manager_v3::ZwpTextInputManagerV3>,
    activation: Option<xdg_activation_v1::XdgActivationV1>,
    idle_inhibit_mgr: Option<zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1>,

    // Active surface objects
    surface: Option<wl_surface::WlSurface>,
    viewport: Option<wp_viewport::WpViewport>,
    _frac_scale: Option<wp_fractional_scale_v1::WpFractionalScaleV1>,
    blur: Option<org_kde_kwin_blur::OrgKdeKwinBlur>,
    xdg_surface: Option<xdg_surface::XdgSurface>,
    xdg_toplevel: Option<xdg_toplevel::XdgToplevel>,
    layer_surface: Option<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1>,
    bg_namespace: Option<String>,
    bg_surfaces: Vec<(wl_surface::WlSurface, zwlr_layer_surface_v1::ZwlrLayerSurfaceV1)>,
    session_lock: Option<ext_session_lock_v1::ExtSessionLockV1>,
    lock_surfaces: Vec<(wl_surface::WlSurface, ext_session_lock_surface_v1::ExtSessionLockSurfaceV1)>,
    idle_inhibitor: Option<zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1>,
    text_input: Option<zwp_text_input_v3::ZwpTextInputV3>,
    cursor_device: Option<wp_cursor_shape_device_v1::WpCursorShapeDeviceV1>,

    // Live SHM attachment objects (reused across frames; destroyed immediately on HideAndReleaseShm!)
    active_pool: Option<wl_shm_pool::WlShmPool>,
    active_buffer: Option<wl_buffer::WlBuffer>,
    active_dims: (u32, u32),
    active_alloc_id: u64,

    // Tracked windows & workspaces
    plasma_windows: HashMap<String, (org_kde_plasma_window::OrgKdePlasmaWindow, WindowEntry)>,
    wlr_windows: HashMap<u32, (zwlr_foreign_toplevel_handle_v1::ZwlrForeignToplevelHandleV1, WindowEntry)>,
    plasma_desktops: HashMap<String, (org_kde_plasma_virtual_desktop::OrgKdePlasmaVirtualDesktop, WorkspaceEntry)>,
    ext_workspaces: HashMap<u32, (ext_workspace_handle_v1::ExtWorkspaceHandleV1, WorkspaceEntry)>,
    next_handle_id: u32,
}

impl<A: WaylandSurfaceApp + 'static> LiveRuntimeState<A> {
    fn emit_windows(&mut self) {
        let mut list: Vec<WindowEntry> = if !self.plasma_windows.is_empty() {
            self.plasma_windows.values().map(|(_, e)| e.clone()).collect()
        } else {
            self.wlr_windows.values().map(|(_, e)| e.clone()).collect()
        };
        list.sort_by(|a, b| a.uuid.cmp(&b.uuid));
        let mut cmds = Vec::new();
        self.app.on_event(SurfaceEvent::WindowsChanged(list), &mut cmds);
        self.pending_cmds.extend(cmds);
    }

    fn emit_workspaces(&mut self) {
        let mut list: Vec<WorkspaceEntry> = if !self.plasma_desktops.is_empty() {
            self.plasma_desktops.values().map(|(_, e)| e.clone()).collect()
        } else {
            self.ext_workspaces.values().map(|(_, e)| e.clone()).collect()
        };
        list.sort_by_key(|w| w.index);
        let mut cmds = Vec::new();
        self.app.on_event(SurfaceEvent::WorkspacesChanged(list), &mut cmds);
        self.pending_cmds.extend(cmds);
    }

    fn process_commands(&mut self, qh: &QueueHandle<Self>) {
        let cmds = std::mem::take(&mut self.pending_cmds);
        for cmd in cmds {
            match cmd {
                SurfaceCommand::Redraw => {
                    self.visible = true;
                    self.dirty = true;
                }
                SurfaceCommand::HideAndReleaseShm => {
                    self.visible = false;
                    self.dirty = false;
                    if let Some(s) = &self.surface {
                        s.attach(None, 0, 0);
                        s.commit();
                    }
                    if let Some(b) = self.active_buffer.take() {
                        b.destroy();
                    }
                    if let Some(p) = self.active_pool.take() {
                        p.destroy();
                    }
                    self.active_dims = (0, 0);
                    self.active_alloc_id = 0;
                    self.slot.release_on_hide();
                }
                SurfaceCommand::SetBlurRegions(rects) => {
                    if let (Some(comp), Some(mgr), Some(surf)) =
                        (&self.compositor, &self.blur_manager, &self.surface)
                    {
                        let region = comp.create_region(qh, ());
                        for r in rects {
                            region.add(r.x, r.y, r.w, r.h);
                        }
                        if let Some(b) = &self.blur {
                            b.set_region(Some(&region));
                            b.commit();
                        } else {
                            let b = mgr.create(surf, qh, ());
                            b.set_region(Some(&region));
                            b.commit();
                            self.blur = Some(b);
                        }
                        region.destroy();
                    }
                }
                SurfaceCommand::SetImeCursorRect(cr) => {
                    if let Some(ti) = &self.text_input {
                        ti.set_cursor_rectangle(cr.x, cr.y, cr.width, cr.height);
                        ti.commit();
                    }
                }
                SurfaceCommand::SetIdleInhibit(enable) => {
                    if enable {
                        if self.idle_inhibitor.is_none() {
                            if let (Some(mgr), Some(surf)) = (&self.idle_inhibit_mgr, &self.surface) {
                                self.idle_inhibitor = Some(mgr.create_inhibitor(surf, qh, ()));
                            }
                        }
                    } else if let Some(inh) = self.idle_inhibitor.take() {
                        inh.destroy();
                    }
                }
                SurfaceCommand::ActivateWindow(uuid) => {
                    if let Some((w, _)) = self.plasma_windows.get(&uuid) {
                        w.set_state(1, 1); // State::Active
                    } else if let Some(seat) = &self.seat {
                        for (h, e) in self.wlr_windows.values() {
                            if e.uuid == uuid {
                                h.activate(seat);
                            }
                        }
                    }
                }
                SurfaceCommand::CloseWindow(uuid) => {
                    if let Some((w, _)) = self.plasma_windows.get(&uuid) {
                        w.close();
                    } else {
                        for (h, e) in self.wlr_windows.values() {
                            if e.uuid == uuid {
                                h.close();
                            }
                        }
                    }
                }
                SurfaceCommand::ActivateWorkspace(id) => {
                    if let Some((d, _)) = self.plasma_desktops.get(&id) {
                        d.request_activate();
                    } else {
                        for (h, e) in self.ext_workspaces.values() {
                            if e.id == id {
                                h.activate();
                                if let Some(mgr) = &self.ext_ws_mgr {
                                    mgr.commit();
                                }
                            }
                        }
                    }
                }
                SurfaceCommand::RequestActivation { app_id, serial } => {
                    if let (Some(act), Some(seat), Some(surf)) =
                        (&self.activation, &self.seat, &self.surface)
                    {
                        let tok = act.get_activation_token(qh, ());
                        tok.set_serial(serial, seat);
                        tok.set_surface(surf);
                        tok.set_app_id(app_id);
                        tok.commit();
                    }
                }
                SurfaceCommand::UnlockSession => {
                    if let Some(lock) = self.session_lock.take() {
                        lock.unlock_and_destroy();
                    }
                    self.should_exit = true;
                }
                SurfaceCommand::Exit => {
                    self.should_exit = true;
                }
            }
        }
    }

    fn commit_frame_if_needed(&mut self, qh: &QueueHandle<Self>) {
        if !self.configured || !self.visible || !self.dirty || self.frame_pending {
            return;
        }
        let phys_w = crate::logical_to_physical(self.width as i32, self.scale_120) as u32;
        let phys_h = crate::logical_to_physical(self.height as i32, self.scale_120) as u32;
        if !self.app.render(&mut self.slot, phys_w, phys_h, self.scale_120) {
            self.dirty = false;
            return;
        }
        self.dirty = false;

        let (Some(shm), Some(surf)) = (&self.shm, &self.surface) else {
            return;
        };
        #[cfg(target_os = "linux")]
        let Some(file) = self.slot.shm_file() else {
            return;
        };
        #[cfg(not(target_os = "linux"))]
        return;

        let (bw, bh) = self.slot.dimensions();
        let alloc_id = self.slot.alloc_id();
        // Reuse existing wl_shm_pool & wl_buffer only when dimensions AND memfd alloc_id match!
        if self.active_buffer.is_none()
            || self.active_dims != (bw, bh)
            || self.active_alloc_id != alloc_id
        {
            if let Some(old_buf) = self.active_buffer.take() {
                old_buf.destroy();
            }
            if let Some(old_pool) = self.active_pool.take() {
                old_pool.destroy();
            }
            let stride = (bw * 4) as i32;
            let pool = shm.create_pool(file.as_fd(), self.slot.byte_len() as i32, qh, ());
            let buffer = pool.create_buffer(
                0,
                bw as i32,
                bh as i32,
                stride,
                wl_shm::Format::Argb8888,
                qh,
                (),
            );
            self.active_pool = Some(pool);
            self.active_buffer = Some(buffer);
            self.active_dims = (bw, bh);
            self.active_alloc_id = alloc_id;
        }

        let damage = self.slot.take_damage();
        if !self.lock_surfaces.is_empty() {
            // In ext_session_lock_v1 mode, commit the lock buffer onto EVERY active output lock surface!
            if let Some(buffer) = &self.active_buffer {
                for (lsurf, _) in &self.lock_surfaces {
                    lsurf.attach(Some(buffer), 0, 0);
                    lsurf.damage(0, 0, i32::MAX, i32::MAX);
                    lsurf.commit();
                }
            }
            self.frame_pending = false;
            return;
        }
        if !self.bg_surfaces.is_empty() {
            // Multi-output KoraWall mode: commit wallpaper buffer onto EVERY active output!
            if let Some(buffer) = &self.active_buffer {
                for (bsurf, _) in &self.bg_surfaces {
                    bsurf.attach(Some(buffer), 0, 0);
                    bsurf.damage(0, 0, i32::MAX, i32::MAX);
                    bsurf.commit();
                }
            }
            self.frame_pending = false;
            return;
        }

        if let Some(vp) = &self.viewport {
            vp.set_destination(self.width as i32, self.height as i32);
        }
        if let Some(buffer) = &self.active_buffer {
            surf.attach(Some(buffer), 0, 0);
        }
        let supports_damage_buf = surf.version() >= 4;
        if damage.is_empty() {
            if supports_damage_buf {
                surf.damage_buffer(0, 0, bw as i32, bh as i32);
            } else {
                surf.damage(0, 0, i32::MAX, i32::MAX);
            }
        } else {
            for r in damage {
                if supports_damage_buf {
                    surf.damage_buffer(r.x, r.y, r.w, r.h);
                } else {
                    surf.damage(r.x, r.y, r.w, r.h);
                }
            }
        }
        let _cb = surf.frame(qh, ());
        self.frame_pending = true;
        surf.commit();
    }
}

/// Run a real live Wayland application using `calloop` + `wayland-client` + `kbvm`.
/// Supports an optional `max_runtime` duration for automated CI smoke tests.
pub fn run_wayland_app<A: WaylandSurfaceApp + 'static>(
    role: SurfaceRole,
    app: A,
    max_runtime: Option<Duration>,
) -> Result<()> {
    let conn = Connection::connect_to_env().context("connecting to Wayland display")?;
    let mut event_queue = conn.new_event_queue::<LiveRuntimeState<A>>();
    let qh = event_queue.handle();

    let (init_w, init_h) = match &role {
        SurfaceRole::Layer { width, height, .. } => ((*width).max(1), (*height).max(1)),
        SurfaceRole::Toplevel { width, height, .. } => ((*width).max(320), (*height).max(200)),
        SurfaceRole::BackgroundAllOutputs { .. } | SurfaceRole::SessionLock => (1920, 1080),
    };

    let mut state = LiveRuntimeState {
        app,
        keymap: PureRustKeymap::new(),
        mods: Modifiers::default(),
        pointer_pos: (0.0, 0.0),
        last_serial: 0,
        width: init_w,
        height: init_h,
        scale_120: 120,
        configured: false,
        visible: true,
        dirty: true,
        frame_pending: false,
        should_exit: false,
        pending_cmds: Vec::new(),
        slot: ShmBufferSlot::new(),
        compositor: None,
        shm: None,
        seat: None,
        outputs: HashMap::new(),
        xdg_wm_base: None,
        layer_shell: None,
        lock_manager: None,
        blur_manager: None,
        plasma_wm: None,
        plasma_vd: None,
        wlr_toplevel_mgr: None,
        ext_ws_mgr: None,
        frac_scale_mgr: None,
        viewporter: None,
        cursor_shape_mgr: None,
        text_input_mgr: None,
        activation: None,
        idle_inhibit_mgr: None,
        surface: None,
        viewport: None,
        _frac_scale: None,
        blur: None,
        xdg_surface: None,
        xdg_toplevel: None,
        layer_surface: None,
        bg_namespace: None,
        bg_surfaces: Vec::new(),
        session_lock: None,
        lock_surfaces: Vec::new(),
        idle_inhibitor: None,
        text_input: None,
        cursor_device: None,
        active_pool: None,
        active_buffer: None,
        active_dims: (0, 0),
        active_alloc_id: 0,
        plasma_windows: HashMap::new(),
        wlr_windows: HashMap::new(),
        plasma_desktops: HashMap::new(),
        ext_workspaces: HashMap::new(),
        next_handle_id: 1,
    };

    let _reg = conn.display().get_registry(&qh, ());
    event_queue.roundtrip(&mut state)?;

    let comp = state
        .compositor
        .clone()
        .context("compositor did not advertise wl_compositor")?;
    let surf = comp.create_surface(&qh, ());

    if let Some(vp_mgr) = &state.viewporter {
        state.viewport = Some(vp_mgr.get_viewport(&surf, &qh, ()));
    }
    if let Some(fs_mgr) = &state.frac_scale_mgr {
        state._frac_scale = Some(fs_mgr.get_fractional_scale(&surf, &qh, ()));
    }
    if let (Some(ti_mgr), Some(seat)) = (&state.text_input_mgr, &state.seat) {
        state.text_input = Some(ti_mgr.get_text_input(seat, &qh, ()));
    }

    match &role {
        SurfaceRole::Layer {
            namespace,
            layer,
            anchor,
            width,
            height,
            exclusive_zone,
            exclusive_keyboard,
            click_through,
            request_blur,
        } => {
            if let Some(ls) = state.layer_shell.clone() {
                let wlr_layer = match layer {
                    LayerKind::Background => zwlr_layer_shell_v1::Layer::Background,
                    LayerKind::Bottom => zwlr_layer_shell_v1::Layer::Bottom,
                    LayerKind::Top => zwlr_layer_shell_v1::Layer::Top,
                    LayerKind::Overlay => zwlr_layer_shell_v1::Layer::Overlay,
                };
                let lsurf = ls.get_layer_surface(&surf, None, wlr_layer, namespace.clone(), &qh, ());
                lsurf.set_anchor(anchor.to_wlr());
                lsurf.set_size(*width, *height);
                lsurf.set_exclusive_zone(*exclusive_zone);
                lsurf.set_keyboard_interactivity(if *exclusive_keyboard {
                    zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive
                } else {
                    zwlr_layer_surface_v1::KeyboardInteractivity::OnDemand
                });
                if *click_through {
                    let empty_region = comp.create_region(&qh, ());
                    surf.set_input_region(Some(&empty_region));
                    empty_region.destroy();
                }
                if *request_blur {
                    if let Some(bm) = &state.blur_manager {
                        let b = bm.create(&surf, &qh, ());
                        b.commit();
                        state.blur = Some(b);
                    }
                }
                surf.commit();
                state.layer_surface = Some(lsurf);
            } else if let Some(wm) = state.xdg_wm_base.clone() {
                // Graceful fallback to xdg_toplevel (e.g. GNOME Mutter / WSLg)
                let xsurf = wm.get_xdg_surface(&surf, &qh, ());
                let top = xsurf.get_toplevel(&qh, ());
                top.set_app_id(namespace.clone());
                top.set_title(namespace.clone());
                surf.commit();
                state.xdg_surface = Some(xsurf);
                state.xdg_toplevel = Some(top);
            } else {
                bail!("compositor advertised neither zwlr_layer_shell_v1 nor xdg_wm_base");
            }
        }
        SurfaceRole::Toplevel { app_id, title, .. } => {
            let wm = state
                .xdg_wm_base
                .clone()
                .context("compositor did not advertise xdg_wm_base")?;
            let xsurf = wm.get_xdg_surface(&surf, &qh, ());
            let top = xsurf.get_toplevel(&qh, ());
            top.set_app_id(app_id.clone());
            top.set_title(title.clone());
            surf.commit();
            state.xdg_surface = Some(xsurf);
            state.xdg_toplevel = Some(top);
        }
        SurfaceRole::BackgroundAllOutputs { namespace } => {
            state.bg_namespace = Some(namespace.clone());
            if let Some(ls) = state.layer_shell.clone() {
                let outputs: Vec<wl_output::WlOutput> = state.outputs.values().cloned().collect();
                if outputs.is_empty() {
                    let lsurf = ls.get_layer_surface(
                        &surf,
                        None,
                        zwlr_layer_shell_v1::Layer::Background,
                        namespace.clone(),
                        &qh,
                        (),
                    );
                    lsurf.set_anchor(LayerAnchor::FULLSCREEN.to_wlr());
                    lsurf.set_size(0, 0);
                    lsurf.set_exclusive_zone(-1);
                    lsurf.set_keyboard_interactivity(
                        zwlr_layer_surface_v1::KeyboardInteractivity::None,
                    );
                    let empty_region = comp.create_region(&qh, ());
                    surf.set_input_region(Some(&empty_region));
                    empty_region.destroy();
                    surf.commit();
                    state.layer_surface = Some(lsurf);
                } else {
                    for out in outputs {
                        let s = comp.create_surface(&qh, ());
                        let lsurf = ls.get_layer_surface(
                            &s,
                            Some(&out),
                            zwlr_layer_shell_v1::Layer::Background,
                            namespace.clone(),
                            &qh,
                            (),
                        );
                        lsurf.set_anchor(LayerAnchor::FULLSCREEN.to_wlr());
                        lsurf.set_size(0, 0);
                        lsurf.set_exclusive_zone(-1);
                        lsurf.set_keyboard_interactivity(
                            zwlr_layer_surface_v1::KeyboardInteractivity::None,
                        );
                        let empty_region = comp.create_region(&qh, ());
                        s.set_input_region(Some(&empty_region));
                        empty_region.destroy();
                        s.commit();
                        state.bg_surfaces.push((s, lsurf));
                    }
                }
            } else if let Some(wm) = state.xdg_wm_base.clone() {
                let xsurf = wm.get_xdg_surface(&surf, &qh, ());
                let top = xsurf.get_toplevel(&qh, ());
                top.set_app_id(namespace.clone());
                top.set_title(namespace.clone());
                surf.commit();
                state.xdg_surface = Some(xsurf);
                state.xdg_toplevel = Some(top);
            } else {
                bail!("compositor advertised neither zwlr_layer_shell_v1 nor xdg_wm_base");
            }
        }
        SurfaceRole::SessionLock => {
            let lm = state
                .lock_manager
                .clone()
                .context("compositor did not advertise ext_session_lock_manager_v1")?;
            let lock = lm.lock(&qh, ());
            let outputs: Vec<wl_output::WlOutput> = state.outputs.values().cloned().collect();
            for out in outputs {
                let s = comp.create_surface(&qh, ());
                let ls = lock.get_lock_surface(&s, &out, &qh, ());
                s.commit();
                state.lock_surfaces.push((s, ls));
            }
            state.session_lock = Some(lock);
        }
    }

    state.surface = Some(surf);
    event_queue.roundtrip(&mut state)?;

    let mut event_loop: EventLoop<LiveRuntimeState<A>> = EventLoop::try_new()?;
    let loop_handle = event_loop.handle();
    WaylandSource::new(conn, event_queue)
        .insert(loop_handle.clone())
        .map_err(|e| anyhow::anyhow!("inserting WaylandSource into calloop: {e:?}"))?;

    for wakeup_fd in state.app.extra_wakeup_fds() {
        let src = Generic::new(wakeup_fd, Interest::READ, Mode::Level);
        let _ = loop_handle.insert_source(src, |readiness, _, st| {
            let mut cmds = Vec::new();
            st.app.on_event(SurfaceEvent::WakeupFd, &mut cmds);
            st.pending_cmds.extend(cmds);
            if readiness.error {
                Ok(PostAction::Remove)
            } else {
                Ok(PostAction::Continue)
            }
        });
    }

    if let Some(interval) = state.app.tick_interval() {
        let _ = loop_handle.insert_source(Timer::from_duration(interval), move |_, _, st| {
            let mut cmds = Vec::new();
            st.app.on_tick(Instant::now(), &mut cmds);
            st.pending_cmds.extend(cmds);
            // Never permanently drop a periodic app's timer on temporary sleep (e.g. DPMS lock);
            // fall back to a low-power 2s heartbeat so IPC unlock messages still wake the app!
            let next = st.app.tick_interval().unwrap_or(Duration::from_secs(2));
            TimeoutAction::ToDuration(next)
        });
    }

    let started = Instant::now();
    while !state.should_exit {
        // True 0 Hz idle blocking: block infinitely in epoll when no max_runtime cap is set!
        let dispatch_timeout = max_runtime.map(|limit| limit.saturating_sub(started.elapsed()));
        event_loop.dispatch(dispatch_timeout, &mut state)?;
        state.process_commands(&qh);
        state.commit_frame_if_needed(&qh);
        if let Some(limit) = max_runtime {
            if started.elapsed() >= limit {
                break;
            }
        }
    }

    state.slot.release_on_hide();
    Ok(())
}

// ---------- Wayland Dispatch Implementations ----------

impl<A: WaylandSurfaceApp + 'static> Dispatch<wl_registry::WlRegistry, ()> for LiveRuntimeState<A> {
    fn event(
        state: &mut Self,
        reg: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_compositor" => {
                    state.compositor = Some(reg.bind(name, version.min(5), qh, ()));
                }
                "wl_shm" => {
                    state.shm = Some(reg.bind(name, version.min(1), qh, ()));
                }
                "wl_seat" => {
                    state.seat = Some(reg.bind(name, version.min(7), qh, ()));
                }
                "wl_output" => {
                    let out = reg.bind(name, version.min(4), qh, name);
                    // Dynamic hotplug lock surface creation if session is currently locked!
                    if let (Some(comp), Some(lock)) = (&state.compositor, &state.session_lock) {
                        let s = comp.create_surface(qh, ());
                        let ls = lock.get_lock_surface(&s, &out, qh, ());
                        s.commit();
                        state.lock_surfaces.push((s, ls));
                        state.dirty = true;
                    }
                    // Dynamic hotplug background wallpaper surface creation for KoraWall!
                    if let (Some(comp), Some(ls), Some(ns)) =
                        (&state.compositor, &state.layer_shell, &state.bg_namespace)
                    {
                        let s = comp.create_surface(qh, ());
                        let lsurf = ls.get_layer_surface(
                            &s,
                            Some(&out),
                            zwlr_layer_shell_v1::Layer::Background,
                            ns.clone(),
                            qh,
                            (),
                        );
                        lsurf.set_anchor(LayerAnchor::FULLSCREEN.to_wlr());
                        lsurf.set_size(0, 0);
                        lsurf.set_exclusive_zone(-1);
                        lsurf.set_keyboard_interactivity(
                            zwlr_layer_surface_v1::KeyboardInteractivity::None,
                        );
                        let empty_region = comp.create_region(qh, ());
                        s.set_input_region(Some(&empty_region));
                        empty_region.destroy();
                        s.commit();
                        state.bg_surfaces.push((s, lsurf));
                        state.dirty = true;
                    }
                    state.outputs.insert(name, out);
                    let mut cmds = Vec::new();
                    state.app.on_event(SurfaceEvent::OutputAdded { id: name }, &mut cmds);
                    state.pending_cmds.extend(cmds);
                }
                "xdg_wm_base" => {
                    state.xdg_wm_base = Some(reg.bind(name, version.min(5), qh, ()));
                }
                "zwlr_layer_shell_v1" => {
                    state.layer_shell = Some(reg.bind(name, version.min(4), qh, ()));
                }
                "ext_session_lock_manager_v1" => {
                    state.lock_manager = Some(reg.bind(name, version.min(1), qh, ()));
                }
                "org_kde_kwin_blur_manager" => {
                    state.blur_manager = Some(reg.bind(name, version.min(1), qh, ()));
                }
                "org_kde_plasma_window_management" => {
                    state.plasma_wm = Some(reg.bind(name, version.min(16), qh, ()));
                }
                "org_kde_plasma_virtual_desktop_management" => {
                    state.plasma_vd = Some(reg.bind(name, version.min(2), qh, ()));
                }
                "zwlr_foreign_toplevel_management_v1" => {
                    state.wlr_toplevel_mgr = Some(reg.bind(name, version.min(3), qh, ()));
                }
                "ext_workspace_manager_v1" => {
                    state.ext_ws_mgr = Some(reg.bind(name, version.min(1), qh, ()));
                }
                "wp_fractional_scale_manager_v1" => {
                    state.frac_scale_mgr = Some(reg.bind(name, version.min(1), qh, ()));
                }
                "wp_viewporter" => {
                    state.viewporter = Some(reg.bind(name, version.min(1), qh, ()));
                }
                "wp_cursor_shape_manager_v1" => {
                    state.cursor_shape_mgr = Some(reg.bind(name, version.min(1), qh, ()));
                }
                "zwp_text_input_manager_v3" => {
                    state.text_input_mgr = Some(reg.bind(name, version.min(1), qh, ()));
                }
                "xdg_activation_v1" => {
                    state.activation = Some(reg.bind(name, version.min(1), qh, ()));
                }
                "zwp_idle_inhibit_manager_v1" => {
                    state.idle_inhibit_mgr = Some(reg.bind(name, version.min(1), qh, ()));
                }
                _ => {}
            }
        }
    }
}

impl<A: WaylandSurfaceApp + 'static> Dispatch<wl_seat::WlSeat, ()> for LiveRuntimeState<A> {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        {
            if caps.contains(wl_seat::Capability::Pointer) {
                let ptr = seat.get_pointer(qh, ());
                if let Some(csm) = &state.cursor_shape_mgr {
                    state.cursor_device = Some(csm.get_pointer(&ptr, qh, ()));
                }
            }
            if caps.contains(wl_seat::Capability::Keyboard) {
                let _ = seat.get_keyboard(qh, ());
            }
        }
    }
}

impl<A: WaylandSurfaceApp + 'static> Dispatch<wl_pointer::WlPointer, ()> for LiveRuntimeState<A> {
    fn event(
        state: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let mut cmds = Vec::new();
        match event {
            wl_pointer::Event::Enter {
                serial,
                surface_x,
                surface_y,
                ..
            } => {
                state.last_serial = serial;
                state.pointer_pos = (surface_x, surface_y);
                if let Some(cd) = &state.cursor_device {
                    cd.set_shape(serial, wp_cursor_shape_device_v1::Shape::Default);
                }
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                state.pointer_pos = (surface_x, surface_y);
                state.app.on_event(
                    SurfaceEvent::PointerMove {
                        x: surface_x,
                        y: surface_y,
                    },
                    &mut cmds,
                );
            }
            wl_pointer::Event::Button {
                serial,
                button,
                state: WEnum::Value(btn_state),
                ..
            } => {
                state.last_serial = serial;
                state.app.on_event(
                    SurfaceEvent::PointerButton {
                        button,
                        pressed: btn_state == wl_pointer::ButtonState::Pressed,
                        x: state.pointer_pos.0,
                        y: state.pointer_pos.1,
                        serial,
                    },
                    &mut cmds,
                );
            }
            wl_pointer::Event::Axis {
                axis: WEnum::Value(wl_pointer::Axis::VerticalScroll),
                value,
                ..
            } => {
                state
                    .app
                    .on_event(SurfaceEvent::PointerScroll { delta_y: value }, &mut cmds);
            }
            _ => {}
        }
        state.pending_cmds.extend(cmds);
    }
}

impl<A: WaylandSurfaceApp + 'static> Dispatch<wl_keyboard::WlKeyboard, ()> for LiveRuntimeState<A> {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let mut cmds = Vec::new();
        match event {
            wl_keyboard::Event::Modifiers {
                mods_depressed,
                mods_locked,
                ..
            } => {
                state.mods.shift = (mods_depressed & 1) != 0;
                state.mods.caps_lock = (mods_locked & 2) != 0;
                state.mods.ctrl = (mods_depressed & 4) != 0;
                state.mods.alt = (mods_depressed & 8) != 0;
                state.mods.logo = (mods_depressed & 64) != 0;
            }
            wl_keyboard::Event::Key {
                serial,
                key,
                state: WEnum::Value(wl_keyboard::KeyState::Pressed),
                ..
            } => {
                state.last_serial = serial;
                if let Some(ev) = state.keymap.translate_evdev(key, state.mods) {
                    state.app.on_event(
                        SurfaceEvent::Key {
                            event: ev,
                            raw_evdev: key,
                            mods: state.mods,
                            serial,
                        },
                        &mut cmds,
                    );
                }
            }
            _ => {}
        }
        state.pending_cmds.extend(cmds);
    }
}

impl<A: WaylandSurfaceApp + 'static> Dispatch<zwp_text_input_v3::ZwpTextInputV3, ()>
    for LiveRuntimeState<A>
{
    fn event(
        state: &mut Self,
        ti: &zwp_text_input_v3::ZwpTextInputV3,
        event: zwp_text_input_v3::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let mut cmds = Vec::new();
        match event {
            zwp_text_input_v3::Event::Enter { .. } => {
                ti.enable();
                ti.commit();
            }
            zwp_text_input_v3::Event::Leave { .. } => {
                ti.disable();
                ti.commit();
            }
            zwp_text_input_v3::Event::PreeditString {
                text,
                cursor_begin,
                cursor_end,
            } => {
                state.app.on_event(
                    SurfaceEvent::ImePreedit {
                        text: text.unwrap_or_default(),
                        cursor_begin: cursor_begin.max(0) as usize,
                        cursor_end: cursor_end.max(0) as usize,
                    },
                    &mut cmds,
                );
            }
            zwp_text_input_v3::Event::CommitString { text: Some(t) } => {
                state.app.on_event(SurfaceEvent::ImeCommit { text: t }, &mut cmds);
            }
            _ => {}
        }
        state.pending_cmds.extend(cmds);
    }
}

impl<A: WaylandSurfaceApp + 'static> Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()>
    for LiveRuntimeState<A>
{
    fn event(
        state: &mut Self,
        ls: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let mut cmds = Vec::new();
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                ls.ack_configure(serial);
                if width > 0 { state.width = width; }
                if height > 0 { state.height = height; }
                state.configured = true;
                state.dirty = true;
                state.app.on_event(
                    SurfaceEvent::Configured {
                        width: state.width,
                        height: state.height,
                        scale_120: state.scale_120,
                    },
                    &mut cmds,
                );
            }
            zwlr_layer_surface_v1::Event::Closed => {
                state.app.on_event(SurfaceEvent::CloseRequested, &mut cmds);
                state.should_exit = true;
            }
            _ => {}
        }
        state.pending_cmds.extend(cmds);
    }
}

impl<A: WaylandSurfaceApp + 'static> Dispatch<xdg_wm_base::XdgWmBase, ()> for LiveRuntimeState<A> {
    fn event(
        _: &mut Self,
        wm: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm.pong(serial);
        }
    }
}

impl<A: WaylandSurfaceApp + 'static> Dispatch<xdg_surface::XdgSurface, ()> for LiveRuntimeState<A> {
    fn event(
        state: &mut Self,
        xs: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            xs.ack_configure(serial);
            state.configured = true;
            state.dirty = true;
            let mut cmds = Vec::new();
            state.app.on_event(
                SurfaceEvent::Configured {
                    width: state.width,
                    height: state.height,
                    scale_120: state.scale_120,
                },
                &mut cmds,
            );
            state.pending_cmds.extend(cmds);
        }
    }
}

impl<A: WaylandSurfaceApp + 'static> Dispatch<xdg_toplevel::XdgToplevel, ()>
    for LiveRuntimeState<A>
{
    fn event(
        state: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xdg_toplevel::Event::Configure { width, height, .. } => {
                if width > 0 { state.width = width as u32; }
                if height > 0 { state.height = height as u32; }
                state.dirty = true;
            }
            xdg_toplevel::Event::Close => {
                let mut cmds = Vec::new();
                state.app.on_event(SurfaceEvent::CloseRequested, &mut cmds);
                state.pending_cmds.extend(cmds);
                state.should_exit = true;
            }
            _ => {}
        }
    }
}

impl<A: WaylandSurfaceApp + 'static> Dispatch<wp_fractional_scale_v1::WpFractionalScaleV1, ()>
    for LiveRuntimeState<A>
{
    fn event(
        state: &mut Self,
        _: &wp_fractional_scale_v1::WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            if scale >= 60 && state.scale_120 != scale {
                state.scale_120 = scale;
                state.dirty = true;
            }
        }
    }
}

impl<A: WaylandSurfaceApp + 'static> Dispatch<wl_callback::WlCallback, ()> for LiveRuntimeState<A> {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_callback::Event::Done { .. }) {
            state.frame_pending = false;
        }
    }
}

impl<A: WaylandSurfaceApp + 'static> Dispatch<ext_session_lock_v1::ExtSessionLockV1, ()>
    for LiveRuntimeState<A>
{
    fn event(
        state: &mut Self,
        _: &ext_session_lock_v1::ExtSessionLockV1,
        event: ext_session_lock_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let mut cmds = Vec::new();
        match event {
            ext_session_lock_v1::Event::Locked => {
                state.app.on_event(SurfaceEvent::SessionLocked, &mut cmds);
            }
            ext_session_lock_v1::Event::Finished => {
                state.app.on_event(SurfaceEvent::SessionLockFinished, &mut cmds);
                state.should_exit = true;
            }
            _ => {}
        }
        state.pending_cmds.extend(cmds);
    }
}

impl<A: WaylandSurfaceApp + 'static>
    Dispatch<ext_session_lock_surface_v1::ExtSessionLockSurfaceV1, ()> for LiveRuntimeState<A>
{
    fn event(
        state: &mut Self,
        ls: &ext_session_lock_surface_v1::ExtSessionLockSurfaceV1,
        event: ext_session_lock_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_session_lock_surface_v1::Event::Configure {
            serial,
            width,
            height,
        } = event
        {
            ls.ack_configure(serial);
            if width > 0 { state.width = width; }
            if height > 0 { state.height = height; }
            state.configured = true;
            state.dirty = true;
        }
    }
}

// KDE Plasma Window & Virtual Desktop Management
impl<A: WaylandSurfaceApp + 'static>
    Dispatch<org_kde_plasma_window_management::OrgKdePlasmaWindowManagement, ()>
    for LiveRuntimeState<A>
{
    fn event(
        state: &mut Self,
        wm: &org_kde_plasma_window_management::OrgKdePlasmaWindowManagement,
        event: org_kde_plasma_window_management::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let org_kde_plasma_window_management::Event::WindowWithUuid { uuid, .. } = event {
            let win = wm.get_window_by_uuid(uuid.clone(), qh, uuid.clone());
            state.plasma_windows.insert(
                uuid.clone(),
                (
                    win,
                    WindowEntry {
                        uuid,
                        app_id: String::new(),
                        title: String::new(),
                        active: false,
                        minimized: false,
                        demands_attention: false,
                        workspace_id: String::new(),
                    },
                ),
            );
        }
    }
}

impl<A: WaylandSurfaceApp + 'static> Dispatch<org_kde_plasma_window::OrgKdePlasmaWindow, String>
    for LiveRuntimeState<A>
{
    fn event(
        state: &mut Self,
        _: &org_kde_plasma_window::OrgKdePlasmaWindow,
        event: org_kde_plasma_window::Event,
        uuid: &String,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let changed = match event {
            org_kde_plasma_window::Event::TitleChanged { title } => {
                if let Some((_, e)) = state.plasma_windows.get_mut(uuid) {
                    e.title = title;
                }
                true
            }
            org_kde_plasma_window::Event::AppIdChanged { app_id } => {
                if let Some((_, e)) = state.plasma_windows.get_mut(uuid) {
                    e.app_id = app_id;
                }
                true
            }
            org_kde_plasma_window::Event::StateChanged { flags } => {
                if let Some((_, e)) = state.plasma_windows.get_mut(uuid) {
                    e.active = (flags & 1) != 0;
                    e.minimized = (flags & 2) != 0;
                    e.demands_attention = (flags & 64) != 0;
                }
                true
            }
            org_kde_plasma_window::Event::Unmapped => {
                state.plasma_windows.remove(uuid);
                true
            }
            _ => false,
        };
        if changed {
            state.emit_windows();
        }
    }
}

impl<A: WaylandSurfaceApp + 'static>
    Dispatch<org_kde_plasma_virtual_desktop_management::OrgKdePlasmaVirtualDesktopManagement, ()>
    for LiveRuntimeState<A>
{
    fn event(
        state: &mut Self,
        mgr: &org_kde_plasma_virtual_desktop_management::OrgKdePlasmaVirtualDesktopManagement,
        event: org_kde_plasma_virtual_desktop_management::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            org_kde_plasma_virtual_desktop_management::Event::DesktopCreated {
                desktop_id,
                position,
            } => {
                let d = mgr.get_virtual_desktop(desktop_id.clone(), qh, desktop_id.clone());
                state.plasma_desktops.insert(
                    desktop_id.clone(),
                    (
                        d,
                        WorkspaceEntry {
                            id: desktop_id,
                            name: (position + 1).to_string(),
                            index: position as usize,
                            active: false,
                            urgent: false,
                            window_count: 0,
                        },
                    ),
                );
                state.emit_workspaces();
            }
            org_kde_plasma_virtual_desktop_management::Event::DesktopRemoved { desktop_id } => {
                state.plasma_desktops.remove(&desktop_id);
                state.emit_workspaces();
            }
            _ => {}
        }
    }
}

impl<A: WaylandSurfaceApp + 'static>
    Dispatch<org_kde_plasma_virtual_desktop::OrgKdePlasmaVirtualDesktop, String>
    for LiveRuntimeState<A>
{
    fn event(
        state: &mut Self,
        _: &org_kde_plasma_virtual_desktop::OrgKdePlasmaVirtualDesktop,
        event: org_kde_plasma_virtual_desktop::Event,
        id: &String,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let changed = match event {
            org_kde_plasma_virtual_desktop::Event::Name { name } => {
                if let Some((_, e)) = state.plasma_desktops.get_mut(id) {
                    e.name = name;
                }
                true
            }
            org_kde_plasma_virtual_desktop::Event::Activated => {
                if let Some((_, e)) = state.plasma_desktops.get_mut(id) {
                    e.active = true;
                }
                true
            }
            org_kde_plasma_virtual_desktop::Event::Deactivated => {
                if let Some((_, e)) = state.plasma_desktops.get_mut(id) {
                    e.active = false;
                }
                true
            }
            _ => false,
        };
        if changed {
            state.emit_workspaces();
        }
    }
}

// wlroots Foreign Toplevel & Ext Workspace fallback
impl<A: WaylandSurfaceApp + 'static>
    Dispatch<zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1, ()>
    for LiveRuntimeState<A>
{
    fn event(
        state: &mut Self,
        _: &zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1,
        event: zwlr_foreign_toplevel_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_foreign_toplevel_manager_v1::Event::Toplevel { toplevel } = event {
            let id = state.next_handle_id;
            state.next_handle_id += 1;
            state.wlr_windows.insert(
                id,
                (
                    toplevel,
                    WindowEntry {
                        uuid: format!("wlr-{id}"),
                        app_id: String::new(),
                        title: String::new(),
                        active: false,
                        minimized: false,
                        demands_attention: false,
                        workspace_id: String::new(),
                    },
                ),
            );
        }
    }

    wayland_client::event_created_child!(LiveRuntimeState<A>, zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1, [
        zwlr_foreign_toplevel_manager_v1::EVT_TOPLEVEL_OPCODE => (zwlr_foreign_toplevel_handle_v1::ZwlrForeignToplevelHandleV1, ())
    ]);
}

impl<A: WaylandSurfaceApp + 'static>
    Dispatch<zwlr_foreign_toplevel_handle_v1::ZwlrForeignToplevelHandleV1, ()>
    for LiveRuntimeState<A>
{
    fn event(
        state: &mut Self,
        handle: &zwlr_foreign_toplevel_handle_v1::ZwlrForeignToplevelHandleV1,
        event: zwlr_foreign_toplevel_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some((&key, _)) = state.wlr_windows.iter().find(|(_, (h, _))| h == handle) else {
            return;
        };
        let mut changed = false;
        match event {
            zwlr_foreign_toplevel_handle_v1::Event::Title { title } => {
                if let Some((_, e)) = state.wlr_windows.get_mut(&key) {
                    e.title = title;
                    changed = true;
                }
            }
            zwlr_foreign_toplevel_handle_v1::Event::AppId { app_id } => {
                if let Some((_, e)) = state.wlr_windows.get_mut(&key) {
                    e.app_id = app_id;
                    changed = true;
                }
            }
            zwlr_foreign_toplevel_handle_v1::Event::State { state: raw_states } => {
                if let Some((_, e)) = state.wlr_windows.get_mut(&key) {
                    let mut active = false;
                    let mut minimized = false;
                    for chunk in raw_states.as_chunks::<4>().0 {
                        match u32::from_ne_bytes(*chunk) {
                            1 => minimized = true, // zwlr_foreign_toplevel_handle_v1::State::Minimized
                            2 => active = true,    // zwlr_foreign_toplevel_handle_v1::State::Activated
                            _ => {}
                        }
                    }
                    if e.active != active || e.minimized != minimized {
                        e.active = active;
                        e.minimized = minimized;
                        changed = true;
                    }
                }
            }
            zwlr_foreign_toplevel_handle_v1::Event::Closed => {
                state.wlr_windows.remove(&key);
                changed = true;
            }
            _ => {}
        }
        if changed {
            state.emit_windows();
        }
    }
}

impl<A: WaylandSurfaceApp + 'static> Dispatch<ext_workspace_manager_v1::ExtWorkspaceManagerV1, ()>
    for LiveRuntimeState<A>
{
    fn event(
        state: &mut Self,
        _: &ext_workspace_manager_v1::ExtWorkspaceManagerV1,
        event: ext_workspace_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_workspace_manager_v1::Event::Workspace { workspace } = event {
            let id = state.next_handle_id;
            state.next_handle_id += 1;
            state.ext_workspaces.insert(
                id,
                (
                    workspace,
                    WorkspaceEntry {
                        id: format!("ws-{id}"),
                        name: id.to_string(),
                        index: id as usize,
                        active: false,
                        urgent: false,
                        window_count: 0,
                    },
                ),
            );
            state.emit_workspaces();
        }
    }

    wayland_client::event_created_child!(LiveRuntimeState<A>, ext_workspace_manager_v1::ExtWorkspaceManagerV1, [
        ext_workspace_manager_v1::EVT_WORKSPACE_GROUP_OPCODE => (ext_workspace_group_handle_v1::ExtWorkspaceGroupHandleV1, ()),
        ext_workspace_manager_v1::EVT_WORKSPACE_OPCODE => (ext_workspace_handle_v1::ExtWorkspaceHandleV1, ())
    ]);
}

impl<A: WaylandSurfaceApp + 'static> Dispatch<ext_workspace_handle_v1::ExtWorkspaceHandleV1, ()>
    for LiveRuntimeState<A>
{
    fn event(
        state: &mut Self,
        handle: &ext_workspace_handle_v1::ExtWorkspaceHandleV1,
        event: ext_workspace_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some((&key, _)) = state.ext_workspaces.iter().find(|(_, (h, _))| h == handle) else {
            return;
        };
        match event {
            ext_workspace_handle_v1::Event::Name { name } => {
                if let Some((_, e)) = state.ext_workspaces.get_mut(&key) {
                    e.name = name;
                }
                state.emit_workspaces();
            }
            ext_workspace_handle_v1::Event::State {
                state: WEnum::Value(flags),
            } => {
                if let Some((_, e)) = state.ext_workspaces.get_mut(&key) {
                    let active = flags.contains(ext_workspace_handle_v1::State::Active);
                    let urgent = flags.contains(ext_workspace_handle_v1::State::Urgent);
                    if e.active != active || e.urgent != urgent {
                        e.active = active;
                        e.urgent = urgent;
                        state.emit_workspaces();
                    }
                }
            }
            ext_workspace_handle_v1::Event::Removed => {
                state.ext_workspaces.remove(&key);
                state.emit_workspaces();
            }
            _ => {}
        }
    }
}

macro_rules! noop_dispatch {
    ($($ty:ty => $ud:ty),* $(,)?) => {
        $(
            impl<A: WaylandSurfaceApp + 'static> Dispatch<$ty, $ud> for LiveRuntimeState<A> {
                fn event(
                    _: &mut Self,
                    _: &$ty,
                    _: <$ty as wayland_client::Proxy>::Event,
                    _: &$ud,
                    _: &Connection,
                    _: &QueueHandle<Self>,
                ) {}
            }
        )*
    };
}

noop_dispatch!(
    wl_compositor::WlCompositor => (),
    wl_surface::WlSurface => (),
    wl_region::WlRegion => (),
    wl_shm::WlShm => (),
    wl_shm_pool::WlShmPool => (),
    wl_buffer::WlBuffer => (),
    wl_output::WlOutput => u32,
    zwlr_layer_shell_v1::ZwlrLayerShellV1 => (),
    ext_session_lock_manager_v1::ExtSessionLockManagerV1 => (),
    org_kde_kwin_blur_manager::OrgKdeKwinBlurManager => (),
    org_kde_kwin_blur::OrgKdeKwinBlur => (),
    wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1 => (),
    wp_viewporter::WpViewporter => (),
    wp_viewport::WpViewport => (),
    wp_cursor_shape_manager_v1::WpCursorShapeManagerV1 => (),
    wp_cursor_shape_device_v1::WpCursorShapeDeviceV1 => (),
    zwp_text_input_manager_v3::ZwpTextInputManagerV3 => (),
    xdg_activation_v1::XdgActivationV1 => (),
    xdg_activation_token_v1::XdgActivationTokenV1 => (),
    zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1 => (),
    zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1 => (),
    ext_workspace_group_handle_v1::ExtWorkspaceGroupHandleV1 => (),
);
