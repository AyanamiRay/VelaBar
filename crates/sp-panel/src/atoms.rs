//! X11 EWMH / ICCCM / Motif / XEmbed System Tray atoms interned once at startup.

use anyhow::{Context, Result};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{Atom, ConnectionExt};

/// All X11 atoms needed by the taskbar, window manager protocol, and system tray.
#[derive(Debug, Clone, Copy)]
pub struct Atoms {
    pub utf8_string: Atom,
    pub cardinal: Atom,
    pub window: Atom,
    pub atom_type: Atom,

    // EWMH dock & struts
    pub net_wm_window_type: Atom,
    pub net_wm_window_type_dock: Atom,
    pub net_wm_window_type_desktop: Atom,
    pub net_wm_window_type_splash: Atom,
    pub net_wm_window_type_tooltip: Atom,
    pub net_wm_window_type_notification: Atom,
    pub net_wm_window_type_popup_menu: Atom,
    pub net_wm_strut: Atom,
    pub net_wm_strut_partial: Atom,
    pub net_wm_desktop: Atom,
    pub net_wm_state: Atom,
    pub net_wm_state_sticky: Atom,
    pub net_wm_state_above: Atom,
    pub net_wm_state_skip_taskbar: Atom,
    pub net_wm_state_skip_pager: Atom,
    pub net_wm_state_hidden: Atom,
    pub net_wm_state_demands_attention: Atom,
    pub net_wm_state_maximized_vert: Atom,
    pub net_wm_state_maximized_horz: Atom,

    // EWMH window list & workspaces
    pub net_client_list: Atom,
    pub net_active_window: Atom,
    pub net_number_of_desktops: Atom,
    pub net_current_desktop: Atom,
    pub net_desktop_names: Atom,
    pub net_wm_name: Atom,
    pub net_wm_icon: Atom,
    pub net_close_window: Atom,
    pub wm_change_state: Atom,
    pub motif_wm_hints: Atom,

    // XEmbed System Tray & Compositor
    pub manager: Atom,
    pub net_wm_cm_s: Atom,
    pub net_system_tray_s: Atom,
    pub net_system_tray_opcode: Atom,
    pub net_system_tray_orientation: Atom,
    pub net_system_tray_visual: Atom,
    pub xembed: Atom,
    pub xembed_info: Atom,
}

impl Atoms {
    pub fn intern<C: Connection>(conn: &C, screen_num: usize) -> Result<Self> {
        let tray_sel_name = format!("_NET_SYSTEM_TRAY_S{screen_num}");
        let cm_sel_name = format!("_NET_WM_CM_S{screen_num}");

        // Pipeline all intern_atom requests before reading replies (single round-trip!).
        let c_utf8 = conn.intern_atom(false, b"UTF8_STRING")?;
        let c_cardinal = conn.intern_atom(false, b"CARDINAL")?;
        let c_window = conn.intern_atom(false, b"WINDOW")?;
        let c_atom = conn.intern_atom(false, b"ATOM")?;

        let c_wt = conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE")?;
        let c_wt_dock = conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE_DOCK")?;
        let c_wt_desktop = conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE_DESKTOP")?;
        let c_wt_splash = conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE_SPLASH")?;
        let c_wt_tooltip = conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE_TOOLTIP")?;
        let c_wt_notif = conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE_NOTIFICATION")?;
        let c_wt_popup = conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE_POPUP_MENU")?;
        let c_strut = conn.intern_atom(false, b"_NET_WM_STRUT")?;
        let c_strut_p = conn.intern_atom(false, b"_NET_WM_STRUT_PARTIAL")?;
        let c_desktop = conn.intern_atom(false, b"_NET_WM_DESKTOP")?;
        let c_state = conn.intern_atom(false, b"_NET_WM_STATE")?;
        let c_sticky = conn.intern_atom(false, b"_NET_WM_STATE_STICKY")?;
        let c_above = conn.intern_atom(false, b"_NET_WM_STATE_ABOVE")?;
        let c_skip_tb = conn.intern_atom(false, b"_NET_WM_STATE_SKIP_TASKBAR")?;
        let c_skip_pg = conn.intern_atom(false, b"_NET_WM_STATE_SKIP_PAGER")?;
        let c_hidden = conn.intern_atom(false, b"_NET_WM_STATE_HIDDEN")?;
        let c_urgent = conn.intern_atom(false, b"_NET_WM_STATE_DEMANDS_ATTENTION")?;
        let c_max_v = conn.intern_atom(false, b"_NET_WM_STATE_MAXIMIZED_VERT")?;
        let c_max_h = conn.intern_atom(false, b"_NET_WM_STATE_MAXIMIZED_HORZ")?;

        let c_clients = conn.intern_atom(false, b"_NET_CLIENT_LIST")?;
        let c_active = conn.intern_atom(false, b"_NET_ACTIVE_WINDOW")?;
        let c_num_desk = conn.intern_atom(false, b"_NET_NUMBER_OF_DESKTOPS")?;
        let c_cur_desk = conn.intern_atom(false, b"_NET_CURRENT_DESKTOP")?;
        let c_desk_names = conn.intern_atom(false, b"_NET_DESKTOP_NAMES")?;
        let c_wm_name = conn.intern_atom(false, b"_NET_WM_NAME")?;
        let c_wm_icon = conn.intern_atom(false, b"_NET_WM_ICON")?;
        let c_close = conn.intern_atom(false, b"_NET_CLOSE_WINDOW")?;
        let c_change_state = conn.intern_atom(false, b"WM_CHANGE_STATE")?;
        let c_motif = conn.intern_atom(false, b"_MOTIF_WM_HINTS")?;

        let c_manager = conn.intern_atom(false, b"MANAGER")?;
        let c_cm_s = conn.intern_atom(false, cm_sel_name.as_bytes())?;
        let c_tray_s = conn.intern_atom(false, tray_sel_name.as_bytes())?;
        let c_tray_op = conn.intern_atom(false, b"_NET_SYSTEM_TRAY_OPCODE")?;
        let c_tray_ori = conn.intern_atom(false, b"_NET_SYSTEM_TRAY_ORIENTATION")?;
        let c_tray_vis = conn.intern_atom(false, b"_NET_SYSTEM_TRAY_VISUAL")?;
        let c_xembed = conn.intern_atom(false, b"_XEMBED")?;
        let c_xembed_info = conn.intern_atom(false, b"_XEMBED_INFO")?;

        Ok(Self {
            utf8_string: c_utf8.reply().context("intern UTF8_STRING")?.atom,
            cardinal: c_cardinal.reply()?.atom,
            window: c_window.reply()?.atom,
            atom_type: c_atom.reply()?.atom,

            net_wm_window_type: c_wt.reply()?.atom,
            net_wm_window_type_dock: c_wt_dock.reply()?.atom,
            net_wm_window_type_desktop: c_wt_desktop.reply()?.atom,
            net_wm_window_type_splash: c_wt_splash.reply()?.atom,
            net_wm_window_type_tooltip: c_wt_tooltip.reply()?.atom,
            net_wm_window_type_notification: c_wt_notif.reply()?.atom,
            net_wm_window_type_popup_menu: c_wt_popup.reply()?.atom,
            net_wm_strut: c_strut.reply()?.atom,
            net_wm_strut_partial: c_strut_p.reply()?.atom,
            net_wm_desktop: c_desktop.reply()?.atom,
            net_wm_state: c_state.reply()?.atom,
            net_wm_state_sticky: c_sticky.reply()?.atom,
            net_wm_state_above: c_above.reply()?.atom,
            net_wm_state_skip_taskbar: c_skip_tb.reply()?.atom,
            net_wm_state_skip_pager: c_skip_pg.reply()?.atom,
            net_wm_state_hidden: c_hidden.reply()?.atom,
            net_wm_state_demands_attention: c_urgent.reply()?.atom,
            net_wm_state_maximized_vert: c_max_v.reply()?.atom,
            net_wm_state_maximized_horz: c_max_h.reply()?.atom,

            net_client_list: c_clients.reply()?.atom,
            net_active_window: c_active.reply()?.atom,
            net_number_of_desktops: c_num_desk.reply()?.atom,
            net_current_desktop: c_cur_desk.reply()?.atom,
            net_desktop_names: c_desk_names.reply()?.atom,
            net_wm_name: c_wm_name.reply()?.atom,
            net_wm_icon: c_wm_icon.reply()?.atom,
            net_close_window: c_close.reply()?.atom,
            wm_change_state: c_change_state.reply()?.atom,
            motif_wm_hints: c_motif.reply()?.atom,

            manager: c_manager.reply()?.atom,
            net_wm_cm_s: c_cm_s.reply()?.atom,
            net_system_tray_s: c_tray_s.reply()?.atom,
            net_system_tray_opcode: c_tray_op.reply()?.atom,
            net_system_tray_orientation: c_tray_ori.reply()?.atom,
            net_system_tray_visual: c_tray_vis.reply()?.atom,
            xembed: c_xembed.reply()?.atom,
            xembed_info: c_xembed_info.reply()?.atom,
        })
    }
}
