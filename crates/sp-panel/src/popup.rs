//! Floating override-redirect X11 popup manager (App Launcher, Window Context Menu,
//! Calendar, and Session/Power Menu).

use std::process::{Command, Stdio};

use anyhow::Result;
use sp_core::desktop_entry::DesktopApp;
use sp_core::settings::PanelPosition;
use sp_core::telemetry::TelemetrySnapshot;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ConnectionExt, CreateWindowAux, EventMask, Gcontext, InputFocus, PropMode, Window,
    WindowClass,
};
use x11rb::wrapper::ConnectionExt as WrapperExt;

use crate::atoms::Atoms;
use crate::ewmh::{self, MonitorGeometry};
use crate::render::{self, PopupView, Renderer};
use crate::theme::Theme;

/// Action emitted by a popup click or keypress for the main runtime to execute.
#[derive(Debug, Clone)]
pub enum PopupAction {
    None,
    Close,
    ReloadConfig,
    QuitPanel,
    FocusWindow(u32),
    MinimizeWindow(u32),
    ToggleMaximizeWindow(u32),
    MoveWindowNextWorkspace(u32),
    CloseWindow(u32),
}

/// Active floating popup window on X11.
pub struct ActivePopup {
    pub window: Window,
    pub gc: Gcontext,
    pub width: u16,
    pub height: u16,
    pub view: PopupView,
}

impl ActivePopup {
    /// Open a floating override-redirect popup anchored cleanly above or below the panel.
    #[allow(clippy::too_many_arguments)]
    pub fn open<C: Connection>(
        conn: &C,
        root: Window,
        depth: u8,
        atoms: &Atoms,
        mon: &MonitorGeometry,
        position: PanelPosition,
        bar_height: u16,
        anchor_x: i32,
        view: PopupView,
    ) -> Result<Self> {
        let (width, height) = popup_dimensions(&view);
        let x = anchor_x.clamp(mon.x + 6, mon.x + i32::from(mon.width) - i32::from(width) - 6);
        let y = match position {
            PanelPosition::Top => mon.y + i32::from(bar_height) + 4,
            PanelPosition::Bottom => {
                mon.y + i32::from(mon.height) - i32::from(bar_height) - i32::from(height) - 4
            }
        };

        let win = conn.generate_id()?;
        let mask = EventMask::EXPOSURE
            | EventMask::BUTTON_PRESS
            | EventMask::POINTER_MOTION
            | EventMask::KEY_PRESS
            | EventMask::LEAVE_WINDOW;

        conn.create_window(
            depth,
            win,
            root,
            x as i16,
            y as i16,
            width,
            height,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new()
                .override_redirect(1)
                .event_mask(mask),
        )?;

        conn.change_property32(
            PropMode::REPLACE,
            win,
            atoms.net_wm_window_type,
            x11rb::protocol::xproto::AtomEnum::ATOM,
            &[atoms.net_wm_window_type_popup_menu],
        )?;

        let gc = conn.generate_id()?;
        conn.create_gc(gc, win, &Default::default())?;
        conn.map_window(win)?;

        if matches!(view, PopupView::Launcher { .. }) {
            let _ = conn.set_input_focus(InputFocus::POINTER_ROOT, win, x11rb::CURRENT_TIME);
        }
        conn.flush()?;

        Ok(Self {
            window: win,
            gc,
            width,
            height,
            view,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render<C: Connection>(
        &self,
        conn: &C,
        depth: u8,
        renderer: &mut Renderer,
        apps: &[DesktopApp],
        telemetry: &TelemetrySnapshot,
        theme: &Theme,
        font_size: u16,
    ) -> Result<()> {
        let pixmap = renderer.render_popup(
            &self.view,
            self.width,
            self.height,
            apps,
            telemetry,
            theme,
            font_size,
        );
        render::blit_to_x11(conn, self.window, self.gc, depth, &pixmap)
    }

    pub fn close<C: Connection>(self, conn: &C) {
        let _ = conn.free_gc(self.gc);
        let _ = conn.destroy_window(self.window);
        let _ = conn.flush();
    }

    /// Handle mouse motion inside the popup; returns `true` if redraw is needed.
    pub fn on_motion(&mut self, x: i32, y: i32) -> bool {
        let _ = x;
        match &mut self.view {
            PopupView::Launcher {
                selected, scroll, ..
            } => {
                if y >= 86 && y < i32::from(self.height) - 28 {
                    let row = ((y - 86) / 36) as usize;
                    let idx = *scroll + row;
                    if *selected != idx {
                        *selected = idx;
                        return true;
                    }
                }
                false
            }
            PopupView::WindowMenu { hover_item, .. } => {
                let next = if y >= 38 {
                    let idx = ((y - 38) / 30) as usize;
                    (idx < 5).then_some(idx)
                } else {
                    None
                };
                if *hover_item != next {
                    *hover_item = next;
                    return true;
                }
                false
            }
            PopupView::PowerMenu { hover_item } => {
                let next = if y >= 38 {
                    let idx = ((y - 38) / 30) as usize;
                    (idx < 7).then_some(idx)
                } else {
                    None
                };
                if *hover_item != next {
                    *hover_item = next;
                    return true;
                }
                false
            }
            PopupView::Calendar => false,
        }
    }

    /// Handle mouse click or wheel inside the popup.
    pub fn on_button(&mut self, button: u8, x: i32, y: i32, apps: &[DesktopApp]) -> PopupAction {
        match &mut self.view {
            PopupView::Launcher {
                query,
                selected,
                scroll,
                category,
            } => {
                let filtered = render::filter_launcher_apps(apps, query, category.as_deref());
                // Mouse wheel scroll
                if button == 4 {
                    *scroll = scroll.saturating_sub(1);
                    return PopupAction::None;
                }
                if button == 5 {
                    let max_scroll = filtered.len().saturating_sub(8);
                    *scroll = (*scroll + 1).min(max_scroll);
                    return PopupAction::None;
                }
                if button != 1 {
                    return PopupAction::None;
                }
                // Category tab bar hit
                if (54..=78).contains(&y) {
                    let cats = ["All", "Internet", "Development", "System", "Utilities", "Settings"];
                    let mut cx = 12;
                    for cat in cats {
                        let cw = (cat.len() as i32 * 7 + 16).max(40);
                        if x >= cx && x < cx + cw {
                            *category = if cat == "All" {
                                None
                            } else {
                                Some(cat.to_string())
                            };
                            *selected = 0;
                            *scroll = 0;
                            return PopupAction::None;
                        }
                        cx += cw + 6;
                    }
                    return PopupAction::None;
                }
                // App row hit
                if y >= 86 && y < i32::from(self.height) - 28 {
                    let idx = *scroll + ((y - 86) / 36) as usize;
                    if let Some(app) = filtered.get(idx) {
                        if let Err(e) = app.launch() {
                            tracing::warn!(app = %app.name, error = %e, "failed to launch app");
                        }
                        return PopupAction::Close;
                    }
                }
                PopupAction::None
            }
            PopupView::WindowMenu {
                window_id,
                minimized,
                ..
            } => {
                if button != 1 || y < 38 {
                    return PopupAction::None;
                }
                let wid = *window_id;
                let was_min = *minimized;
                match (y - 38) / 30 {
                    0 => PopupAction::FocusWindow(wid),
                    1 => {
                        if was_min {
                            PopupAction::FocusWindow(wid)
                        } else {
                            PopupAction::MinimizeWindow(wid)
                        }
                    }
                    2 => PopupAction::ToggleMaximizeWindow(wid),
                    3 => PopupAction::MoveWindowNextWorkspace(wid),
                    4 => PopupAction::CloseWindow(wid),
                    _ => PopupAction::None,
                }
            }
            PopupView::PowerMenu { .. } => {
                if button != 1 || y < 38 {
                    return PopupAction::None;
                }
                match (y - 38) / 30 {
                    0 => {
                        run_session_action(&[
                            ("loginctl", &["lock-session"]),
                            ("xdg-screensaver", &["lock"]),
                            ("xflock4", &[]),
                        ]);
                        PopupAction::Close
                    }
                    1 => {
                        run_session_action(&[("systemctl", &["suspend"])]);
                        PopupAction::Close
                    }
                    2 => {
                        run_session_action(&[
                            ("gnome-session-quit", &["--logout", "--no-prompt"]),
                            ("loginctl", &["terminate-user", &std::env::var("USER").unwrap_or_default()]),
                        ]);
                        PopupAction::Close
                    }
                    3 => {
                        run_session_action(&[("systemctl", &["reboot"])]);
                        PopupAction::Close
                    }
                    4 => {
                        run_session_action(&[("systemctl", &["poweroff"])]);
                        PopupAction::Close
                    }
                    5 => PopupAction::ReloadConfig,
                    6 => PopupAction::QuitPanel,
                    _ => PopupAction::None,
                }
            }
            PopupView::Calendar => PopupAction::None,
        }
    }

    /// Handle X11 `KeyPress` (Escape closes any popup; Launcher accepts live search & arrows).
    pub fn on_key(&mut self, keycode: u8, shift: bool, apps: &[DesktopApp]) -> (bool, PopupAction) {
        // Standard evdev X11 keycodes on Linux (Escape=9, BackSpace=22, Return=36, Up=111, Down=116)
        if keycode == 9 {
            return (false, PopupAction::Close);
        }
        let PopupView::Launcher {
            query,
            selected,
            scroll,
            category,
        } = &mut self.view
        else {
            return (false, PopupAction::None);
        };

        let filtered = render::filter_launcher_apps(apps, query, category.as_deref());
        match keycode {
            36 | 104 => {
                // Return / KP_Enter
                if let Some(app) = filtered.get(*selected) {
                    let _ = app.launch();
                    return (false, PopupAction::Close);
                }
                (false, PopupAction::None)
            }
            22 => {
                // BackSpace
                query.pop();
                *selected = 0;
                *scroll = 0;
                (true, PopupAction::None)
            }
            111 => {
                // Up
                if *selected > 0 {
                    *selected -= 1;
                    if *selected < *scroll {
                        *scroll = *selected;
                    }
                    return (true, PopupAction::None);
                }
                (false, PopupAction::None)
            }
            116 => {
                // Down
                if *selected + 1 < filtered.len() {
                    *selected += 1;
                    let visible = 8usize;
                    if *selected >= *scroll + visible {
                        *scroll = *selected + 1 - visible;
                    }
                    return (true, PopupAction::None);
                }
                (false, PopupAction::None)
            }
            _ => {
                if let Some(ch) = evdev_keycode_to_ascii(keycode, shift) {
                    query.push(ch);
                    *selected = 0;
                    *scroll = 0;
                    return (true, PopupAction::None);
                }
                (false, PopupAction::None)
            }
        }
    }
}

fn popup_dimensions(view: &PopupView) -> (u16, u16) {
    match view {
        PopupView::Launcher { .. } => (440, 404),
        PopupView::WindowMenu { .. } => (220, 198),
        PopupView::Calendar => (256, 260),
        PopupView::PowerMenu { .. } => (220, 258),
    }
}

fn run_session_action(candidates: &[(&str, &[&str])]) {
    for (bin, args) in candidates {
        if Command::new(bin)
            .args(*args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .is_ok()
        {
            return;
        }
    }
}

/// Apply a popup action that targets an EWMH window.
pub fn execute_window_action<C: Connection>(
    conn: &C,
    root: Window,
    atoms: &Atoms,
    workspace_count: u32,
    action: &PopupAction,
) {
    match *action {
        PopupAction::FocusWindow(wid) => {
            let _ = ewmh::activate_window(conn, root, atoms, wid);
        }
        PopupAction::MinimizeWindow(wid) => {
            let _ = ewmh::minimize_window(conn, root, atoms, wid);
        }
        PopupAction::ToggleMaximizeWindow(wid) => {
            let _ = ewmh::toggle_maximize_window(conn, root, atoms, wid);
        }
        PopupAction::MoveWindowNextWorkspace(wid) => {
            let next = if workspace_count > 1 { 1 } else { 0 };
            let _ = ewmh::move_window_to_desktop(conn, root, atoms, wid, next);
        }
        PopupAction::CloseWindow(wid) => {
            let _ = ewmh::close_window(conn, root, atoms, wid);
        }
        _ => {}
    }
}

/// Lightweight US QWERTY Linux evdev keycode -> ASCII mapping for instant launcher filtering.
fn evdev_keycode_to_ascii(kc: u8, shift: bool) -> Option<char> {
    let base = match kc {
        10 => '1', 11 => '2', 12 => '3', 13 => '4', 14 => '5',
        15 => '6', 16 => '7', 17 => '8', 18 => '9', 19 => '0',
        20 => '-', 24 => 'q', 25 => 'w', 26 => 'e', 27 => 'r',
        28 => 't', 29 => 'y', 30 => 'u', 31 => 'i', 32 => 'o',
        33 => 'p', 38 => 'a', 39 => 's', 40 => 'd', 41 => 'f',
        42 => 'g', 43 => 'h', 44 => 'j', 45 => 'k', 46 => 'l',
        52 => 'z', 53 => 'x', 54 => 'c', 55 => 'v', 56 => 'b',
        57 => 'n', 58 => 'm', 60 => '.', 65 => ' ',
        _ => return None,
    };
    Some(if shift { base.to_ascii_uppercase() } else { base })
}
