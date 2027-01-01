//! X11 EWMH / ICCCM / RandR monitor, dock strut, workspace, and window-list management.

use std::collections::{HashMap, HashSet};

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

/// Resolved physical monitor geometry in root screen coordinates.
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
}

/// Decoded RGBA icon bitmap (from `_NET_WM_ICON` or `.desktop` PNG).
#[derive(Debug, Clone)]
pub struct RgbaIcon {
    pub width: u32,
    pub height: u32,
    /// Premultiplied RGBA8 pixels ready for `tiny_skia::PixmapRef`.
    pub premul_rgba: Vec<u8>,
}

/// Live tracked top-level client window.
#[derive(Debug, Clone)]
pub struct ManagedWindow {
    pub id: Window,
    pub title: String,
    pub app_class: String,
    pub desktop: i32,
    pub active: bool,
    pub minimized: bool,
    pub maximized: bool,
    pub urgent: bool,
    pub icon: Option<RgbaIcon>,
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
    icon_cache: HashMap<Window, Option<RgbaIcon>>,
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

    /// Return windows visible in the taskbar according to `all_workspaces`.
    #[must_use]
    pub fn visible_windows(&self, all_workspaces: bool) -> Vec<&ManagedWindow> {
        self.windows
            .iter()
            .filter(|w| {
                all_workspaces
                    || w.desktop < 0
                    || w.desktop as u32 == self.current_workspace
                    || self.workspace_count <= 1
            })
            .collect()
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
        panel_window: Window,
        atoms: &Atoms,
        load_icons: bool,
    ) {
        self.refresh_workspaces(conn, root, atoms);
        self.refresh_active_window(conn, root, atoms);
        self.refresh_clients(conn, root, panel_window, atoms, load_icons);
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
        panel_window: Window,
        atoms: &Atoms,
        load_icons: bool,
    ) {
        let ids = get_window_list_prop(conn, root, atoms.net_client_list);
        let live_set: HashSet<Window> = ids.iter().copied().collect();
        self.watched_windows.retain(|id| live_set.contains(id));
        self.icon_cache.retain(|id, _| live_set.contains(id));

        let mut next = Vec::with_capacity(ids.len());
        for wid in ids {
            if wid == panel_window || wid == root {
                continue;
            }
            if !self.watched_windows.contains(&wid) {
                let _ = conn.change_window_attributes(
                    wid,
                    &x11rb::protocol::xproto::ChangeWindowAttributesAux::new()
                        .event_mask(EventMask::PROPERTY_CHANGE),
                );
                self.watched_windows.insert(wid);
            }
            if let Some(win) = self.inspect_window(conn, wid, atoms, load_icons) {
                next.push(win);
            }
        }
        self.windows = next;
    }

    /// Update a single client window when it emits a `PropertyNotify` (e.g. title or icon changed).
    pub fn refresh_single_window<C: Connection>(
        &mut self,
        conn: &C,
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

    fn inspect_window<C: Connection>(
        &mut self,
        conn: &C,
        wid: Window,
        atoms: &Atoms,
        load_icons: bool,
    ) -> Option<ManagedWindow> {
        Self::read_window(
            conn,
            wid,
            atoms,
            self.active_window,
            load_icons,
            &mut self.icon_cache,
        )
    }

    fn read_window<C: Connection>(
        conn: &C,
        wid: Window,
        atoms: &Atoms,
        active_window: Option<Window>,
        load_icons: bool,
        icon_cache: &mut HashMap<Window, Option<RgbaIcon>>,
    ) -> Option<ManagedWindow> {
        // Filter out non-taskbar window types (docks, desktop wallpaper, tooltips, splashes)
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
            urgent,
            icon,
        })
    }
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
                out.push(MonitorGeometry {
                    name,
                    x: i32::from(crtc.x),
                    y: i32::from(crtc.y),
                    width: crtc.width,
                    height: crtc.height,
                    screen_width,
                    screen_height,
                    primary: Some(output) == primary_output,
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
        });
    } else if !out.iter().any(|m| m.primary) {
        out[0].primary = true;
    }

    out
}

/// Select the target monitor according to `panel.monitor` (`primary`, monitor name, or numeric index).
#[must_use]
pub fn pick_monitor(monitors: &[MonitorGeometry], selector: &str) -> MonitorGeometry {
    let sel = selector.trim();
    if sel.eq_ignore_ascii_case("primary") || sel.is_empty() {
        if let Some(m) = monitors.iter().find(|m| m.primary) {
            return m.clone();
        }
    }
    if let Ok(idx) = sel.parse::<usize>() {
        if let Some(m) = monitors.get(idx) {
            return m.clone();
        }
    }
    if let Some(m) = monitors.iter().find(|m| m.name.eq_ignore_ascii_case(sel)) {
        return m.clone();
    }
    monitors[0].clone()
}

/// Apply all EWMH dock properties, Motif borderless hints, geometry, and `_NET_WM_STRUT_PARTIAL`.
pub fn configure_dock_window<C: Connection>(
    conn: &C,
    win: Window,
    atoms: &Atoms,
    mon: &MonitorGeometry,
    position: PanelPosition,
    bar_height: u16,
) -> Result<()> {
    let bar_y = match position {
        PanelPosition::Top => mon.y,
        PanelPosition::Bottom => mon.y + i32::from(mon.height) - i32::from(bar_height),
    };

    // Window name & class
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

    // Borderless Motif hints (flags=2, decorations=0)
    conn.change_property32(
        PropMode::REPLACE,
        win,
        atoms.motif_wm_hints,
        atoms.motif_wm_hints,
        &[2, 0, 0, 0, 0],
    )?;

    // EWMH DOCK window type
    conn.change_property32(
        PropMode::REPLACE,
        win,
        atoms.net_wm_window_type,
        AtomEnum::ATOM,
        &[atoms.net_wm_window_type_dock],
    )?;

    // Sticky, Above, Skip Taskbar, Skip Pager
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

    // Visible on all virtual desktops
    conn.change_property32(
        PropMode::REPLACE,
        win,
        atoms.net_wm_desktop,
        AtomEnum::CARDINAL,
        &[0xFFFF_FFFF],
    )?;

    // Move & resize dock window
    conn.configure_window(
        win,
        &ConfigureWindowAux::new()
            .x(mon.x)
            .y(bar_y)
            .width(u32::from(mon.width))
            .height(u32::from(bar_height)),
    )?;

    // Reserve exact screen edge via _NET_WM_STRUT_PARTIAL and legacy _NET_WM_STRUT
    let start_x = mon.x.max(0) as u32;
    let end_x = (mon.x + i32::from(mon.width)).saturating_sub(1).max(0) as u32;
    let (top_strut, bottom_strut, partial) = match position {
        PanelPosition::Top => {
            let reserve = (mon.y.max(0) as u32) + u32::from(bar_height);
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
            let reserve = below + u32::from(bar_height);
            (
                0u32,
                reserve,
                [0, 0, 0, reserve, 0, 0, 0, 0, 0, 0, start_x, end_x],
            )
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
    // ICCCM IconicState = 3
    send_client_message(conn, root, win, atoms.wm_change_state, [3, 0, 0, 0, 0])
}

pub fn toggle_maximize_window<C: Connection>(
    conn: &C,
    root: Window,
    atoms: &Atoms,
    win: Window,
) -> Result<()> {
    // _NET_WM_STATE_TOGGLE = 2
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
    // Second string is the capitalized application class name (e.g. "Firefox")
    parts
        .get(1)
        .or_else(|| parts.first())
        .map(|s| String::from_utf8_lossy(s).to_string())
}

/// Decode the best-sized icon (nearest 20x20) from `_NET_WM_ICON` (array of `[w, h, argb...]`).
fn read_net_wm_icon<C: Connection>(conn: &C, win: Window, prop: u32) -> Option<RgbaIcon> {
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
    let mut best: Option<(u32, u32, usize, u32)> = None; // (w, h, pixel_start, score)
    while idx + 2 <= data.len() {
        let w = data[idx];
        let h = data[idx + 1];
        idx += 2;
        let pixels = (w as usize).checked_mul(h as usize)?;
        if w == 0 || h == 0 || w > 256 || h > 256 || idx + pixels > data.len() {
            break;
        }
        let score = w.abs_diff(20) + h.abs_diff(20);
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

    Some(RgbaIcon {
        width: w,
        height: h,
        premul_rgba,
    })
}
