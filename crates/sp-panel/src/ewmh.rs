//! X11 EWMH / ICCCM / RandR monitor, dock strut, workspace, and window-list management.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::Result;
use sp_core::ipc::{WindowSummary, WorkspaceSummary};
use sp_core::settings::PanelPosition;
use x11rb::connection::Connection;
use x11rb::protocol::randr::{self, ConnectionExt as RandrExt};
use x11rb::protocol::xproto::{
    AtomEnum, ClientMessageData, ClientMessageEvent, ConfigureWindowAux, ConnectionExt, EventMask,
    PropMode, Window, CLIENT_MESSAGE_EVENT,
};
use x11rb::wrapper::ConnectionExt as WrapperExt;

use crate::atoms::Atoms;
use crate::icon_cache::RgbaIcon;

/// Margin around the bar when `panel.floating = true`.
pub const FLOATING_MARGIN_X: i32 = 8;
pub const FLOATING_MARGIN_Y: i32 = 5;

/// Resolved physical monitor geometry and refresh rate in root screen coordinates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorGeometry {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u16,
    pub height: u16,
    pub screen_width: u16,
    pub screen_height: u16,
    pub primary: bool,
    pub refresh_hz: u32,
}

impl MonitorGeometry {
    #[must_use]
    pub const fn contains_point(&self, px: i32, py: i32) -> bool {
        px >= self.x
            && px < self.x + self.width as i32
            && py >= self.y
            && py < self.y + self.height as i32
    }

    /// Bar origin & width after accounting for optional floating margins.
    #[must_use]
    pub fn bar_geometry(&self, position: PanelPosition, bar_height: u16, floating: bool) -> (i32, i32, u16) {
        if floating && self.width > 200 {
            let x = self.x + FLOATING_MARGIN_X;
            let w = self.width.saturating_sub((FLOATING_MARGIN_X * 2) as u16);
            let y = match position {
                PanelPosition::Top => self.y + FLOATING_MARGIN_Y,
                PanelPosition::Bottom => {
                    self.y + i32::from(self.height) - i32::from(bar_height) - FLOATING_MARGIN_Y
                }
            };
            (x, y, w)
        } else {
            let y = match position {
                PanelPosition::Top => self.y,
                PanelPosition::Bottom => self.y + i32::from(self.height) - i32::from(bar_height),
            };
            (self.x, y, self.width)
        }
    }
}

/// Live tracked top-level client window (icons shared via `Arc` — zero per-frame cloning).
#[derive(Debug, Clone)]
pub struct ManagedWindow {
    pub id: Window,
    pub title: String,
    pub app_class: String,
    pub desktop: i32,
    pub active: bool,
    pub minimized: bool,
    pub maximized: bool,
    pub above: bool,
    pub urgent: bool,
    pub x: i32,
    pub y: i32,
    pub width: u16,
    pub height: u16,
    pub center_x: i32,
    pub center_y: i32,
    pub icon: Option<Arc<RgbaIcon>>,
}

impl ManagedWindow {
    #[must_use]
    pub fn to_summary(&self) -> WindowSummary {
        WindowSummary {
            id: self.id,
            title: self.title.clone(),
            app_class: self.app_class.clone(),
            desktop: self.desktop,
            active: self.active,
            minimized: self.minimized,
            urgent: self.urgent,
        }
    }
}

/// Complete live EWMH desktop state mirrored from the X11 server.
#[derive(Debug, Default)]
pub struct DesktopState {
    pub windows: Vec<ManagedWindow>,
    pub active_window: Option<Window>,
    pub workspace_count: u32,
    pub current_workspace: u32,
    pub workspace_names: Vec<String>,
    watched_windows: HashSet<Window>,
    icon_cache: HashMap<Window, Option<Arc<RgbaIcon>>>,
}

impl DesktopState {
    #[must_use]
    pub fn new() -> Self {
        Self {
            workspace_count: 1,
            workspace_names: vec!["1".to_string()],
            ..Self::default()
        }
    }

    /// Return windows visible in the taskbar for a given monitor & workspace setting.
    #[must_use]
    pub fn visible_windows_for(
        &self,
        all_workspaces: bool,
        monitor_filter: Option<&MonitorGeometry>,
    ) -> Vec<&ManagedWindow> {
        self.windows
            .iter()
            .filter(|w| {
                let ws_ok = all_workspaces
                    || w.desktop < 0
                    || w.desktop as u32 == self.current_workspace
                    || self.workspace_count <= 1;
                let mon_ok = monitor_filter
                    .is_none_or(|m| m.contains_point(w.center_x, w.center_y));
                ws_ok && mon_ok
            })
            .collect()
    }

    /// Convenience wrapper for single-monitor callers/tests.
    #[must_use]
    pub fn visible_windows(&self, all_workspaces: bool) -> Vec<&ManagedWindow> {
        self.visible_windows_for(all_workspaces, None)
    }

    /// True if any non-minimized window on the current workspace overlaps `(bx, by, bw, bh)`
    /// (used by IntelliHide auto-hide mode).
    #[must_use]
    pub fn window_overlaps_rect(
        &self,
        bx: i32,
        by: i32,
        bw: i32,
        bh: i32,
        all_workspaces: bool,
    ) -> bool {
        let bx2 = bx + bw;
        let by2 = by + bh;
        self.windows.iter().any(|w| {
            if w.minimized {
                return false;
            }
            let ws_ok = all_workspaces
                || w.desktop < 0
                || w.desktop as u32 == self.current_workspace
                || self.workspace_count <= 1;
            if !ws_ok {
                return false;
            }
            if w.maximized {
                return true;
            }
            let wx2 = w.x + i32::from(w.width);
            let wy2 = w.y + i32::from(w.height);
            w.width > 0 && w.height > 0 && w.x < bx2 && wx2 > bx && w.y < by2 && wy2 > by
        })
    }

    #[must_use]
    pub fn workspace_summaries(&self) -> Vec<WorkspaceSummary> {
        let count = self.workspace_count.max(1);
        (0..count)
            .map(|idx| {
                let name = self
                    .workspace_names
                    .get(idx as usize)
                    .filter(|s| !s.is_empty())
                    .cloned()
                    .unwrap_or_else(|| (idx + 1).to_string());
                let window_count = self
                    .windows
                    .iter()
                    .filter(|w| w.desktop < 0 || w.desktop as u32 == idx)
                    .count();
                WorkspaceSummary {
                    index: idx,
                    name,
                    active: idx == self.current_workspace,
                    window_count,
                }
            })
            .collect()
    }

    /// Refresh full EWMH state (workspaces, active window, client list).
    pub fn refresh_all<C: Connection>(
        &mut self,
        conn: &C,
        root: Window,
        ignored_windows: &HashSet<Window>,
        atoms: &Atoms,
        load_icons: bool,
    ) {
        self.refresh_workspaces(conn, root, atoms);
        self.refresh_active_window(conn, root, atoms);
        self.refresh_clients(conn, root, ignored_windows, atoms, load_icons);
    }

    pub fn refresh_workspaces<C: Connection>(&mut self, conn: &C, root: Window, atoms: &Atoms) {
        let num = get_u32_prop(conn, root, atoms.net_number_of_desktops).unwrap_or(1);
        self.workspace_count = num.clamp(1, 16);
        let cur = get_u32_prop(conn, root, atoms.net_current_desktop).unwrap_or(0);
        self.current_workspace = cur.min(self.workspace_count - 1);

        let names = get_utf8_list_prop(conn, root, atoms.net_desktop_names);
        self.workspace_names = (0..self.workspace_count as usize)
            .map(|i| {
                names
                    .get(i)
                    .filter(|s| !s.is_empty())
                    .cloned()
                    .unwrap_or_else(|| (i + 1).to_string())
            })
            .collect();
    }

    pub fn refresh_active_window<C: Connection>(&mut self, conn: &C, root: Window, atoms: &Atoms) {
        self.active_window = get_window_prop(conn, root, atoms.net_active_window).filter(|&w| w != 0);
        for w in &mut self.windows {
            w.active = Some(w.id) == self.active_window;
        }
    }

    pub fn refresh_clients<C: Connection>(
        &mut self,
        conn: &C,
        root: Window,
        ignored_windows: &HashSet<Window>,
        atoms: &Atoms,
        load_icons: bool,
    ) {
        let ids = get_window_list_prop(conn, root, atoms.net_client_list);
        let live_set: HashSet<Window> = ids.iter().copied().collect();
        self.watched_windows.retain(|id| live_set.contains(id));
        self.icon_cache.retain(|id, _| live_set.contains(id));

        let mut next = Vec::with_capacity(ids.len());
        for wid in ids {
            if wid == root || ignored_windows.contains(&wid) {
                continue;
            }
            if !self.watched_windows.contains(&wid) {
                let _ = conn.change_window_attributes(
                    wid,
                    &x11rb::protocol::xproto::ChangeWindowAttributesAux::new()
                        .event_mask(EventMask::PROPERTY_CHANGE | EventMask::STRUCTURE_NOTIFY),
                );
                self.watched_windows.insert(wid);
            }
            if let Some(win) = Self::read_window(
                conn,
                root,
                wid,
                atoms,
                self.active_window,
                load_icons,
                &mut self.icon_cache,
            ) {
                next.push(win);
            }
        }
        self.windows = next;
    }

    /// Update a single client window when it emits `PropertyNotify` or `ConfigureNotify`.
    pub fn refresh_single_window<C: Connection>(
        &mut self,
        conn: &C,
        root: Window,
        wid: Window,
        atoms: &Atoms,
        changed_atom: u32,
        load_icons: bool,
    ) -> bool {
        if changed_atom == atoms.net_wm_icon {
            self.icon_cache.remove(&wid);
        }
        if let Some(slot) = self.windows.iter_mut().find(|w| w.id == wid) {
            if let Some(updated) = Self::read_window(
                conn,
                root,
                wid,
                atoms,
                self.active_window,
                load_icons,
                &mut self.icon_cache,
            ) {
                *slot = updated;
                return true;
            }
        }
        false
    }

    fn read_window<C: Connection>(
        conn: &C,
        root: Window,
        wid: Window,
        atoms: &Atoms,
        active_window: Option<Window>,
        load_icons: bool,
        icon_cache: &mut HashMap<Window, Option<Arc<RgbaIcon>>>,
    ) -> Option<ManagedWindow> {
        let wtypes = get_atom_list_prop(conn, wid, atoms.net_wm_window_type);
        if wtypes.iter().any(|&a| {
            a == atoms.net_wm_window_type_dock
                || a == atoms.net_wm_window_type_desktop
                || a == atoms.net_wm_window_type_splash
                || a == atoms.net_wm_window_type_tooltip
                || a == atoms.net_wm_window_type_notification
                || a == atoms.net_wm_window_type_popup_menu
        }) {
            return None;
        }

        let states = get_atom_list_prop(conn, wid, atoms.net_wm_state);
        if states.contains(&atoms.net_wm_state_skip_taskbar) {
            return None;
        }
        let minimized = states.contains(&atoms.net_wm_state_hidden);
        let urgent = states.contains(&atoms.net_wm_state_demands_attention);
        let above = states.contains(&atoms.net_wm_state_above);
        let maximized = states.contains(&atoms.net_wm_state_maximized_horz)
            && states.contains(&atoms.net_wm_state_maximized_vert);

        let app_class = get_wm_class(conn, wid).unwrap_or_default();
        let title = get_utf8_prop(conn, wid, atoms.net_wm_name)
            .or_else(|| get_string_prop(conn, wid, AtomEnum::WM_NAME.into()))
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                if app_class.is_empty() {
                    format!("Window 0x{wid:x}")
                } else {
                    app_class.clone()
                }
            });

        let desktop = get_u32_prop(conn, wid, atoms.net_wm_desktop)
            .map(|d| if d == 0xFFFF_FFFF { -1 } else { d as i32 })
            .unwrap_or(0);

        let (wx, wy, ww, wh) = window_geometry(conn, root, wid);
        let center_x = wx + i32::from(ww) / 2;
        let center_y = wy + i32::from(wh) / 2;

        let icon = if load_icons {
            icon_cache
                .entry(wid)
                .or_insert_with(|| read_net_wm_icon(conn, wid, atoms.net_wm_icon))
                .clone()
        } else {
            None
        };

        Some(ManagedWindow {
            id: wid,
            title,
            app_class,
            desktop,
            active: Some(wid) == active_window,
            minimized,
            maximized,
            above,
            urgent,
            x: wx,
            y: wy,
            width: ww,
            height: wh,
            center_x,
            center_y,
            icon,
        })
    }
}

fn window_geometry<C: Connection>(conn: &C, root: Window, wid: Window) -> (i32, i32, u16, u16) {
    let Ok(geom) = conn.get_geometry(wid).map(|c| c.reply()) else {
        return (0, 0, 0, 0);
    };
    let Ok(g) = geom else {
        return (0, 0, 0, 0);
    };
    let (rx, ry) = conn
        .translate_coordinates(wid, root, 0, 0)
        .ok()
        .and_then(|c| c.reply().ok())
        .map_or((i32::from(g.x), i32::from(g.y)), |r| {
            (i32::from(r.dst_x), i32::from(r.dst_y))
        });
    (rx, ry, g.width, g.height)
}

/// Detect X11 HiDPI scale factor from root `RESOURCE_MANAGER` (`Xft.dpi`).
/// Returns `1.0` on standard 96 DPI displays or if unset.
#[must_use]
pub fn detect_xft_scale<C: Connection>(conn: &C, root: Window) -> f32 {
    let Some(raw) = get_string_prop(conn, root, AtomEnum::RESOURCE_MANAGER.into()) else {
        return 1.0;
    };
    parse_xft_dpi_scale(&raw)
}

/// Parse `Xft.dpi: <num>` from an Xrdb `RESOURCE_MANAGER` string into a scale factor.
#[must_use]
pub fn parse_xft_dpi_scale(raw: &str) -> f32 {
    for line in raw.lines() {
        let trimmed = line.trim();
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.trim().eq_ignore_ascii_case("xft.dpi") {
                if let Ok(dpi) = v.trim().parse::<f32>() {
                    if (72.0..=480.0).contains(&dpi) {
                        // Snap to 0.05 increments so e.g. 144 DPI -> 1.50
                        let raw_scale = dpi / 96.0;
                        return ((raw_scale * 20.0).round() / 20.0).clamp(1.0, 3.0);
                    }
                }
            }
        }
    }
    1.0
}

/// Discover monitors via RandR, falling back cleanly to the X11 root screen dimensions.
pub fn discover_monitors<C: Connection>(
    conn: &C,
    root: Window,
    screen_width: u16,
    screen_height: u16,
) -> Vec<MonitorGeometry> {
    let mut out = Vec::new();
    let primary_output = conn
        .randr_get_output_primary(root)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.output);

    if let Ok(cookie) = conn.randr_get_screen_resources_current(root) {
        if let Ok(res) = cookie.reply() {
            for output in res.outputs {
                let Ok(info_cookie) = conn.randr_get_output_info(output, res.config_timestamp) else {
                    continue;
                };
                let Ok(info) = info_cookie.reply() else {
                    continue;
                };
                if info.crtc == 0 || info.connection != randr::Connection::CONNECTED {
                    continue;
                }
                let Ok(crtc_cookie) = conn.randr_get_crtc_info(info.crtc, res.config_timestamp) else {
                    continue;
                };
                let Ok(crtc) = crtc_cookie.reply() else {
                    continue;
                };
                if crtc.width == 0 || crtc.height == 0 {
                    continue;
                }
                let name = String::from_utf8_lossy(&info.name).to_string();
                let refresh_hz = res
                    .modes
                    .iter()
                    .find(|m| m.id == crtc.mode)
                    .and_then(|m| {
                        let denom = u32::from(m.htotal).saturating_mul(u32::from(m.vtotal));
                        if denom > 0 && m.dot_clock > 0 {
                            Some(((m.dot_clock as f64 / f64::from(denom)).round() as u32).clamp(30, 240))
                        } else {
                            None
                        }
                    })
                    .unwrap_or(60);
                out.push(MonitorGeometry {
                    name,
                    x: i32::from(crtc.x),
                    y: i32::from(crtc.y),
                    width: crtc.width,
                    height: crtc.height,
                    screen_width,
                    screen_height,
                    primary: Some(output) == primary_output,
                    refresh_hz,
                });
            }
        }
    }

    if out.is_empty() {
        out.push(MonitorGeometry {
            name: "default".to_string(),
            x: 0,
            y: 0,
            width: screen_width,
            height: screen_height,
            screen_width,
            screen_height,
            primary: true,
            refresh_hz: 60,
        });
    } else if !out.iter().any(|m| m.primary) {
        out[0].primary = true;
    }

    // Sort primary monitor first so monitor 0 always owns the primary XEmbed tray
    out.sort_by_key(|m| (!m.primary, m.x, m.y));
    out
}

/// Select target monitor(s) according to `panel.monitor` (`primary`, `all`, name, or index).
#[must_use]
pub fn pick_monitors(monitors: &[MonitorGeometry], selector: &str) -> Vec<MonitorGeometry> {
    let sel = selector.trim();
    if sel.eq_ignore_ascii_case("all") {
        return monitors.to_vec();
    }
    if sel.eq_ignore_ascii_case("primary") || sel.is_empty() {
        if let Some(m) = monitors.iter().find(|m| m.primary) {
            return vec![m.clone()];
        }
    }
    if let Ok(idx) = sel.parse::<usize>() {
        if let Some(m) = monitors.get(idx) {
            return vec![m.clone()];
        }
    }
    if let Some(m) = monitors.iter().find(|m| m.name.eq_ignore_ascii_case(sel)) {
        return vec![m.clone()];
    }
    vec![monitors[0].clone()]
}

/// Apply all EWMH dock properties, Motif borderless hints, geometry, and `_NET_WM_STRUT_PARTIAL`.
/// When `autohide` is true, struts are cleared to 0 so windows can use the entire screen.
#[allow(clippy::too_many_arguments)]
pub fn configure_dock_window<C: Connection>(
    conn: &C,
    win: Window,
    atoms: &Atoms,
    mon: &MonitorGeometry,
    position: PanelPosition,
    bar_height: u16,
    floating: bool,
    autohide: bool,
) -> Result<()> {
    let (bar_x, bar_y, bar_w) = mon.bar_geometry(position, bar_height, floating);
    let extra_margin = if floating { FLOATING_MARGIN_Y as u32 } else { 0 };

    conn.change_property8(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        b"smooth-panel",
    )?;
    conn.change_property8(
        PropMode::REPLACE,
        win,
        atoms.net_wm_name,
        atoms.utf8_string,
        b"smooth-panel",
    )?;
    conn.change_property8(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_CLASS,
        AtomEnum::STRING,
        b"smooth-panel\0SmoothPanel\0",
    )?;

    conn.change_property32(
        PropMode::REPLACE,
        win,
        atoms.motif_wm_hints,
        atoms.motif_wm_hints,
        &[2, 0, 0, 0, 0],
    )?;

    conn.change_property32(
        PropMode::REPLACE,
        win,
        atoms.net_wm_window_type,
        AtomEnum::ATOM,
        &[atoms.net_wm_window_type_dock],
    )?;

    conn.change_property32(
        PropMode::REPLACE,
        win,
        atoms.net_wm_state,
        AtomEnum::ATOM,
        &[
            atoms.net_wm_state_sticky,
            atoms.net_wm_state_above,
            atoms.net_wm_state_skip_taskbar,
            atoms.net_wm_state_skip_pager,
        ],
    )?;

    conn.change_property32(
        PropMode::REPLACE,
        win,
        atoms.net_wm_desktop,
        AtomEnum::CARDINAL,
        &[0xFFFF_FFFF],
    )?;

    conn.configure_window(
        win,
        &ConfigureWindowAux::new()
            .x(bar_x)
            .y(bar_y)
            .width(u32::from(bar_w))
            .height(u32::from(bar_height)),
    )?;

    let (top_strut, bottom_strut, partial) = if autohide {
        (0u32, 0u32, [0u32; 12])
    } else {
        let start_x = mon.x.max(0) as u32;
        let end_x = (mon.x + i32::from(mon.width)).saturating_sub(1).max(0) as u32;
        match position {
            PanelPosition::Top => {
                let reserve = (mon.y.max(0) as u32) + u32::from(bar_height) + extra_margin;
                (
                    reserve,
                    0u32,
                    [0, 0, reserve, 0, 0, 0, 0, 0, start_x, end_x, 0, 0],
                )
            }
            PanelPosition::Bottom => {
                let below = i32::from(mon.screen_height)
                    .saturating_sub(mon.y + i32::from(mon.height))
                    .max(0) as u32;
                let reserve = below + u32::from(bar_height) + extra_margin;
                (
                    0u32,
                    reserve,
                    [0, 0, 0, reserve, 0, 0, 0, 0, 0, 0, start_x, end_x],
                )
            }
        }
    };

    conn.change_property32(
        PropMode::REPLACE,
        win,
        atoms.net_wm_strut_partial,
        AtomEnum::CARDINAL,
        &partial,
    )?;
    conn.change_property32(
        PropMode::REPLACE,
        win,
        atoms.net_wm_strut,
        AtomEnum::CARDINAL,
        &[0, 0, top_strut, bottom_strut],
    )?;

    Ok(())
}

// ---- EWMH Actions ----

pub fn activate_window<C: Connection>(
    conn: &C,
    root: Window,
    atoms: &Atoms,
    win: Window,
) -> Result<()> {
    send_client_message(conn, root, win, atoms.net_active_window, [2, 0, 0, 0, 0])
}

pub fn minimize_window<C: Connection>(
    conn: &C,
    root: Window,
    atoms: &Atoms,
    win: Window,
) -> Result<()> {
    send_client_message(conn, root, win, atoms.wm_change_state, [3, 0, 0, 0, 0])
}

pub fn toggle_maximize_window<C: Connection>(
    conn: &C,
    root: Window,
    atoms: &Atoms,
    win: Window,
) -> Result<()> {
    send_client_message(
        conn,
        root,
        win,
        atoms.net_wm_state,
        [
            2,
            atoms.net_wm_state_maximized_horz,
            atoms.net_wm_state_maximized_vert,
            2,
            0,
        ],
    )
}

pub fn toggle_above_window<C: Connection>(
    conn: &C,
    root: Window,
    atoms: &Atoms,
    win: Window,
) -> Result<()> {
    send_client_message(
        conn,
        root,
        win,
        atoms.net_wm_state,
        [2, atoms.net_wm_state_above, 0, 2, 0],
    )
}

pub fn close_window<C: Connection>(
    conn: &C,
    root: Window,
    atoms: &Atoms,
    win: Window,
) -> Result<()> {
    send_client_message(conn, root, win, atoms.net_close_window, [0, 2, 0, 0, 0])
}

pub fn move_window_to_desktop<C: Connection>(
    conn: &C,
    root: Window,
    atoms: &Atoms,
    win: Window,
    desktop: u32,
) -> Result<()> {
    send_client_message(conn, root, win, atoms.net_wm_desktop, [desktop, 2, 0, 0, 0])
}

pub fn switch_desktop<C: Connection>(
    conn: &C,
    root: Window,
    atoms: &Atoms,
    desktop: u32,
) -> Result<()> {
    send_client_message(conn, root, root, atoms.net_current_desktop, [desktop, 0, 0, 0, 0])
}

fn send_client_message<C: Connection>(
    conn: &C,
    root: Window,
    target: Window,
    message_type: u32,
    data: [u32; 5],
) -> Result<()> {
    let ev = ClientMessageEvent {
        response_type: CLIENT_MESSAGE_EVENT,
        format: 32,
        sequence: 0,
        window: target,
        type_: message_type,
        data: ClientMessageData::from(data),
    };
    conn.send_event(
        false,
        root,
        EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
        ev,
    )?;
    conn.flush()?;
    Ok(())
}

// ---- Property reading helpers ----

fn get_u32_prop<C: Connection>(conn: &C, win: Window, prop: u32) -> Option<u32> {
    let reply = conn
        .get_property(false, win, prop, AtomEnum::CARDINAL, 0, 1)
        .ok()?
        .reply()
        .ok()?;
    let val = reply.value32()?.next();
    val
}

fn get_window_prop<C: Connection>(conn: &C, win: Window, prop: u32) -> Option<Window> {
    let reply = conn
        .get_property(false, win, prop, AtomEnum::WINDOW, 0, 1)
        .ok()?
        .reply()
        .ok()?;
    let val = reply.value32()?.next();
    val
}

fn get_window_list_prop<C: Connection>(conn: &C, win: Window, prop: u32) -> Vec<Window> {
    let Ok(cookie) = conn.get_property(false, win, prop, AtomEnum::WINDOW, 0, 1024) else {
        return Vec::new();
    };
    let Ok(reply) = cookie.reply() else {
        return Vec::new();
    };
    reply
        .value32()
        .map(|it| it.collect())
        .unwrap_or_default()
}

fn get_atom_list_prop<C: Connection>(conn: &C, win: Window, prop: u32) -> Vec<u32> {
    let Ok(cookie) = conn.get_property(false, win, prop, AtomEnum::ATOM, 0, 64) else {
        return Vec::new();
    };
    let Ok(reply) = cookie.reply() else {
        return Vec::new();
    };
    reply
        .value32()
        .map(|it| it.collect())
        .unwrap_or_default()
}

fn get_utf8_prop<C: Connection>(conn: &C, win: Window, prop: u32) -> Option<String> {
    let reply = conn
        .get_property(false, win, prop, AtomEnum::ANY, 0, 1024)
        .ok()?
        .reply()
        .ok()?;
    if reply.value.is_empty() {
        return None;
    }
    Some(String::from_utf8_lossy(&reply.value).trim_end_matches('\0').to_string())
}

fn get_string_prop<C: Connection>(conn: &C, win: Window, prop: u32) -> Option<String> {
    let reply = conn
        .get_property(false, win, prop, AtomEnum::ANY, 0, 1024)
        .ok()?
        .reply()
        .ok()?;
    if reply.value.is_empty() {
        return None;
    }
    Some(String::from_utf8_lossy(&reply.value).trim_end_matches('\0').to_string())
}

fn get_utf8_list_prop<C: Connection>(conn: &C, win: Window, prop: u32) -> Vec<String> {
    let Ok(cookie) = conn.get_property(false, win, prop, AtomEnum::ANY, 0, 2048) else {
        return Vec::new();
    };
    let Ok(reply) = cookie.reply() else {
        return Vec::new();
    };
    reply
        .value
        .split(|&b| b == 0)
        .filter(|slice| !slice.is_empty())
        .map(|slice| String::from_utf8_lossy(slice).to_string())
        .collect()
}

fn get_wm_class<C: Connection>(conn: &C, win: Window) -> Option<String> {
    let reply = conn
        .get_property(false, win, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256)
        .ok()?
        .reply()
        .ok()?;
    let parts: Vec<&[u8]> = reply
        .value
        .split(|&b| b == 0)
        .filter(|p| !p.is_empty())
        .collect();
    parts
        .get(1)
        .or_else(|| parts.first())
        .map(|s| String::from_utf8_lossy(s).to_string())
}

/// Decode the best-sized icon from `_NET_WM_ICON` and downsample immediately to `<= 24x24` `Arc`.
fn read_net_wm_icon<C: Connection>(conn: &C, win: Window, prop: u32) -> Option<Arc<RgbaIcon>> {
    let reply = conn
        .get_property(false, win, prop, AtomEnum::CARDINAL, 0, 128 * 1024)
        .ok()?
        .reply()
        .ok()?;
    let data: Vec<u32> = reply.value32()?.collect();
    if data.len() < 3 {
        return None;
    }

    let mut idx = 0usize;
    let mut best: Option<(u32, u32, usize, u32)> = None;
    while idx + 2 <= data.len() {
        let w = data[idx];
        let h = data[idx + 1];
        idx += 2;
        let pixels = (w as usize).checked_mul(h as usize)?;
        if w == 0 || h == 0 || w > 256 || h > 256 || idx + pixels > data.len() {
            break;
        }
        let score = w.abs_diff(24) + h.abs_diff(24);
        if best.is_none_or(|b| score < b.3) {
            best = Some((w, h, idx, score));
        }
        idx += pixels;
    }

    let (w, h, start, _) = best?;
    let mut premul_rgba = Vec::with_capacity((w * h * 4) as usize);
    for &argb in &data[start..start + (w * h) as usize] {
        let a = ((argb >> 24) & 0xFF) as u16;
        let r = (((argb >> 16) & 0xFF) as u16 * a + 127) / 255;
        let g = (((argb >> 8) & 0xFF) as u16 * a + 127) / 255;
        let b = ((argb & 0xFF) as u16 * a + 127) / 255;
        premul_rgba.push(r as u8);
        premul_rgba.push(g as u8);
        premul_rgba.push(b as u8);
        premul_rgba.push(a as u8);
    }

    RgbaIcon::from_premul_downsampled(w, h, premul_rgba, 24).map(Arc::new)
}
