//! X11 XEmbed System Tray (`_NET_SYSTEM_TRAY_S{screen}`) manager.
//!
//! Supports classic Debian X11 system tray icons (`nm-applet`, `fcitx5`, `blueman`,
//! `flameshot`, `vlc`, `telegram`, `keepassxc`, etc.) without crashing apps when
//! the panel restarts: on shutdown every embedded icon is cleanly unmapped and
//! reparented back to the root window before the panel window is destroyed.

use anyhow::Result;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ClientMessageData, ClientMessageEvent,
    ConfigureWindowAux, ConnectionExt, CreateWindowAux, EventMask, PropMode, Window, WindowClass,
    CLIENT_MESSAGE_EVENT,
};
use x11rb::wrapper::ConnectionExt as WrapperExt;

use crate::atoms::Atoms;
use crate::layout::Rect;

const SYSTEM_TRAY_REQUEST_DOCK: u32 = 0;
const XEMBED_EMBEDDED_NOTIFY: u32 = 0;
const XEMBED_VERSION: u32 = 0;
const ICON_SIZE: u16 = 20;

/// Manages XEmbed tray selection ownership and docked client icon windows.
#[derive(Debug)]
pub struct SystemTray {
    selection_window: Option<Window>,
    icons: Vec<Window>,
    enabled: bool,
}

impl SystemTray {
    #[must_use]
    pub fn new(enabled: bool) -> Self {
        Self {
            selection_window: None,
            icons: Vec::new(),
            enabled,
        }
    }

    #[must_use]
    pub fn icon_count(&self) -> usize {
        self.icons.len()
    }

    #[must_use]
    pub fn selection_window(&self) -> Option<Window> {
        self.selection_window
    }

    /// Claim `_NET_SYSTEM_TRAY_S{screen}` and broadcast `MANAGER` on the root window.
    pub fn acquire<C: Connection>(
        &mut self,
        conn: &C,
        root: Window,
        visual_id: u32,
        atoms: &Atoms,
    ) -> Result<bool> {
        if !self.enabled {
            return Ok(false);
        }
        if self.selection_window.is_some() {
            return Ok(true);
        }

        // Only take ownership if nobody else currently holds it
        let current = conn
            .get_selection_owner(atoms.net_system_tray_s)?
            .reply()?
            .owner;
        if current != 0 {
            tracing::info!("another system tray manager already owns selection (0x{current:x})");
            return Ok(false);
        }

        let sel_win = conn.generate_id()?;
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            sel_win,
            root,
            -1,
            -1,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
        )?;

        // Horizontal tray orientation (0) & preferred visual
        conn.change_property32(
            PropMode::REPLACE,
            sel_win,
            atoms.net_system_tray_orientation,
            AtomEnum::CARDINAL,
            &[0],
        )?;
        conn.change_property32(
            PropMode::REPLACE,
            sel_win,
            atoms.net_system_tray_visual,
            AtomEnum::VISUALID,
            &[visual_id],
        )?;

        conn.set_selection_owner(sel_win, atoms.net_system_tray_s, x11rb::CURRENT_TIME)?;
        let owner = conn
            .get_selection_owner(atoms.net_system_tray_s)?
            .reply()?
            .owner;
        if owner != sel_win {
            let _ = conn.destroy_window(sel_win);
            return Ok(false);
        }

        // Broadcast MANAGER client message on root so waiting tray apps dock immediately
        let ev = ClientMessageEvent {
            response_type: CLIENT_MESSAGE_EVENT,
            format: 32,
            sequence: 0,
            window: root,
            type_: atoms.manager,
            data: ClientMessageData::from([
                x11rb::CURRENT_TIME,
                atoms.net_system_tray_s,
                sel_win,
                0,
                0,
            ]),
        };
        conn.send_event(false, root, EventMask::STRUCTURE_NOTIFY, ev)?;
        conn.flush()?;

        self.selection_window = Some(sel_win);
        tracing::info!("acquired XEmbed system tray selection");
        Ok(true)
    }

    /// Handle incoming `_NET_SYSTEM_TRAY_OPCODE` ClientMessage. Returns `true` if layout changed.
    pub fn handle_client_message<C: Connection>(
        &mut self,
        conn: &C,
        panel_window: Window,
        atoms: &Atoms,
        ev: &ClientMessageEvent,
    ) -> bool {
        if ev.type_ != atoms.net_system_tray_opcode {
            return false;
        }
        let data = ev.data.as_data32();
        let opcode = data[1];
        let icon_win = data[2];
        if opcode != SYSTEM_TRAY_REQUEST_DOCK || icon_win == 0 {
            return false;
        }
        if self.icons.contains(&icon_win) {
            return false;
        }

        // Subscribe to destroy/reparent events so we remove vanished icons promptly
        let _ = conn.change_window_attributes(
            icon_win,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
        );
        if conn.reparent_window(icon_win, panel_window, 0, 0).is_err() {
            return false;
        }
        let _ = conn.configure_window(
            icon_win,
            &ConfigureWindowAux::new()
                .width(u32::from(ICON_SIZE))
                .height(u32::from(ICON_SIZE))
                .border_width(0),
        );
        let _ = conn.map_window(icon_win);

        // Notify the embedded client per XEMBED protocol
        let notify = ClientMessageEvent {
            response_type: CLIENT_MESSAGE_EVENT,
            format: 32,
            sequence: 0,
            window: icon_win,
            type_: atoms.xembed,
            data: ClientMessageData::from([
                x11rb::CURRENT_TIME,
                XEMBED_EMBEDDED_NOTIFY,
                0,
                panel_window,
                XEMBED_VERSION,
            ]),
        };
        let _ = conn.send_event(false, icon_win, EventMask::NO_EVENT, notify);
        let _ = conn.flush();

        self.icons.push(icon_win);
        tracing::debug!("docked XEmbed tray icon 0x{icon_win:x}");
        true
    }

    /// Remove a tray icon if its window was destroyed or reparented elsewhere.
    pub fn handle_window_removed(&mut self, win: Window) -> bool {
        let before = self.icons.len();
        self.icons.retain(|&w| w != win);
        self.icons.len() != before
    }

    /// Position all docked tray icons neatly inside `tray_area`.
    pub fn position_icons<C: Connection>(&self, conn: &C, tray_area: Option<Rect>) {
        let Some(area) = tray_area else {
            for &icon in &self.icons {
                let _ = conn.unmap_window(icon);
            }
            return;
        };
        let slot = 24;
        let y = area.y + (area.h - i32::from(ICON_SIZE)) / 2;
        for (i, &icon) in self.icons.iter().enumerate() {
            let x = area.x + 4 + (i as i32) * slot;
            if x + i32::from(ICON_SIZE) <= area.right() {
                let _ = conn.configure_window(
                    icon,
                    &ConfigureWindowAux::new()
                        .x(x)
                        .y(y)
                        .width(u32::from(ICON_SIZE))
                        .height(u32::from(ICON_SIZE)),
                );
                let _ = conn.map_window(icon);
            } else {
                let _ = conn.unmap_window(icon);
            }
        }
    }

    /// Cleanly release all docked icons back to the root window before panel exit/restart.
    pub fn release_all<C: Connection>(&mut self, conn: &C, root: Window) {
        for icon in self.icons.drain(..) {
            let _ = conn.unmap_window(icon);
            let _ = conn.reparent_window(icon, root, 0, 0);
        }
        if let Some(sel) = self.selection_window.take() {
            let _ = conn.destroy_window(sel);
        }
        let _ = conn.flush();
    }
}
