//! Floating override-redirect X11 popup manager with:
//! - 60fps cubic ease-out slide-in animation
//! - Pre-mapped background color + immediate paint (ZERO first-frame black flash!)
//! - Sub-pixel smooth scrolling in App Launcher
//! - Dynamic X11 keysym mapping + Tab/Ctrl+U/Home/End/PgUp/PgDn shortcuts
//! - Full window context menu (Always on Top, real Next Workspace wrap-around, Pin App)
//! - Taskbar empty-area right-click quick settings menu (`BarMenu`)

use std::process::{Command, Stdio};
use std::time::Instant;

use anyhow::Result;
use sp_core::desktop_entry::DesktopApp;
use sp_core::settings::PanelPosition;
use sp_core::telemetry::TelemetrySnapshot;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ConfigureWindowAux, ConnectionExt, CreateWindowAux, EventMask, Gcontext, InputFocus, PropMode,
    Window, WindowClass,
};
use x11rb::wrapper::ConnectionExt as WrapperExt;

use crate::atoms::Atoms;
use crate::ewmh::{self, MonitorGeometry};
use crate::render::{self, PopupView, Renderer};
use crate::theme::Theme;
use crate::visual::WindowVisual;

const SLIDE_ANIM_MS: f32 = 120.0;
const SLIDE_OFFSET_PX: f32 = 12.0;

/// Action emitted by a popup click or keypress for the main runtime to execute.
#[derive(Debug, Clone)]
pub enum PopupAction {
    None,
    Close,
    ReloadConfig,
    QuitPanel,
    RefreshApps,
    TogglePosition,
    CycleTheme,
    ToggleFloating,
    FocusWindow(u32),
    MinimizeWindow(u32),
    ToggleMaximizeWindow(u32),
    ToggleAboveWindow(u32),
    MoveWindowNextWorkspace {
        window_id: u32,
        current_desktop: i32,
    },
    PinWindowApp(String),
    CloseWindow(u32),
}

/// Active floating popup window on X11 with animation & smooth-scroll state.
pub struct ActivePopup {
    pub window: Window,
    pub gc: Gcontext,
    pub x: i32,
    pub target_y: i32,
    pub width: u16,
    pub height: u16,
    pub position: PanelPosition,
    pub view: PopupView,
    opened_at: Instant,
    animations: bool,
    last_anim_done: bool,
    /// Dynamic keyboard mapping fetched once for the popup lifetime (min_keycode, keysyms_per_keycode, keysyms).
    keymap: Option<(u8, u8, Vec<u32>)>,
}

impl ActivePopup {
    /// Open a floating override-redirect popup with zero black flash and smooth slide-in.
    #[allow(clippy::too_many_arguments)]
    pub fn open<C: Connection>(
        conn: &C,
        root: Window,
        visual: &WindowVisual,
        atoms: &Atoms,
        mon: &MonitorGeometry,
        position: PanelPosition,
        bar_height: u16,
        floating: bool,
        anchor_x: i32,
        view: PopupView,
        renderer: &mut Renderer,
        apps: &[DesktopApp],
        telemetry: &TelemetrySnapshot,
        theme: &Theme,
        font_size: u16,
        animations: bool,
    ) -> Result<Self> {
        let (width, height) = popup_dimensions(&view);
        let x = anchor_x.clamp(mon.x + 6, mon.x + i32::from(mon.width) - i32::from(width) - 6);
        let (_, bar_y, _) = mon.bar_geometry(position, bar_height, floating);
        let target_y = match position {
            PanelPosition::Top => bar_y + i32::from(bar_height) + 4,
            PanelPosition::Bottom => bar_y - i32::from(height) - 4,
        };
        let initial_y = if animations {
            match position {
                PanelPosition::Top => target_y - SLIDE_OFFSET_PX as i32,
                PanelPosition::Bottom => target_y + SLIDE_OFFSET_PX as i32,
            }
        } else {
            target_y
        };

        let win = conn.generate_id()?;
        let mask = EventMask::EXPOSURE
            | EventMask::BUTTON_PRESS
            | EventMask::POINTER_MOTION
            | EventMask::KEY_PRESS
            | EventMask::FOCUS_CHANGE
            | EventMask::LEAVE_WINDOW;

        let aux = CreateWindowAux::new()
            .override_redirect(1)
            .background_pixel(visual.background_pixel(theme.popup_bg))
            .border_pixel(0)
            .colormap(visual.colormap)
            .event_mask(mask);

        conn.create_window(
            visual.depth,
            win,
            root,
            x as i16,
            initial_y as i16,
            width,
            height,
            0,
            WindowClass::INPUT_OUTPUT,
            visual.visual_id,
            &aux,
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

        // Paint immediately right after map in the same turn — eliminates black flash!
        let init_opacity = if animations && visual.composited {
            0.25
        } else {
            1.0
        };
        let _ = renderer.render_and_blit_popup(
            conn,
            win,
            gc,
            visual,
            &view,
            width,
            height,
            apps,
            telemetry,
            theme,
            font_size,
            init_opacity,
        );

        let keymap = if matches!(view, PopupView::Launcher { .. }) {
            let _ = conn.set_input_focus(InputFocus::POINTER_ROOT, win, x11rb::CURRENT_TIME);
            fetch_keymap(conn)
        } else {
            None
        };
        conn.flush()?;

        Ok(Self {
            window: win,
            gc,
            x,
            target_y,
            width,
            height,
            position,
            view,
            opened_at: Instant::now(),
            animations,
            last_anim_done: !animations,
            keymap,
        })
    }

    #[must_use]
    pub fn is_animating(&self) -> bool {
        if !self.last_anim_done {
            return true;
        }
        if let PopupView::Launcher {
            scroll_px,
            target_scroll_px,
            ..
        } = &self.view
        {
            return (scroll_px - target_scroll_px).abs() > 0.5;
        }
        false
    }

    /// Advance 60fps slide-in & smooth scroll animations. Returns `true` if a repaint is needed.
    pub fn tick_animation<C: Connection>(&mut self, conn: &C, visual: &WindowVisual) -> bool {
        let mut need_repaint = false;

        if !self.last_anim_done {
            let t = ((self.opened_at.elapsed().as_secs_f32() * 1000.0) / SLIDE_ANIM_MS)
                .clamp(0.0, 1.0);
            let ease = 1.0 - (1.0 - t).powi(3);
            let off = ((1.0 - ease) * SLIDE_OFFSET_PX).round() as i32;
            let y = match self.position {
                PanelPosition::Top => self.target_y - off,
                PanelPosition::Bottom => self.target_y + off,
            };
            let _ = conn.configure_window(self.window, &ConfigureWindowAux::new().y(y));
            let _ = conn.flush();
            if visual.composited {
                need_repaint = true;
            }
            if t >= 1.0 {
                self.last_anim_done = true;
                need_repaint = true;
            }
        }

        if let PopupView::Launcher {
            scroll_px,
            target_scroll_px,
            ..
        } = &mut self.view
        {
            let diff = *target_scroll_px - *scroll_px;
            if diff.abs() > 0.5 {
                *scroll_px += diff * 0.35;
                need_repaint = true;
            } else if (*scroll_px - *target_scroll_px).abs() > 0.0 {
                *scroll_px = *target_scroll_px;
                need_repaint = true;
            }
        }

        need_repaint
    }

    /// True if root coordinate `(rx, ry)` lies inside this popup window.
    #[must_use]
    pub const fn contains_root_point(&self, rx: i32, ry: i32) -> bool {
        rx >= self.x
            && rx < self.x + self.width as i32
            && ry >= self.target_y
            && ry < self.target_y + self.height as i32
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render<C: Connection>(
        &self,
        conn: &C,
        visual: &WindowVisual,
        renderer: &mut Renderer,
        apps: &[DesktopApp],
        telemetry: &TelemetrySnapshot,
        theme: &Theme,
        font_size: u16,
    ) -> Result<()> {
        let opacity = if self.animations && visual.composited && !self.last_anim_done {
            let t = ((self.opened_at.elapsed().as_secs_f32() * 1000.0) / SLIDE_ANIM_MS)
                .clamp(0.0, 1.0);
            0.25 + 0.75 * (1.0 - (1.0 - t).powi(3))
        } else {
            1.0
        };
        renderer.render_and_blit_popup(
            conn,
            self.window,
            self.gc,
            visual,
            &self.view,
            self.width,
            self.height,
            apps,
            telemetry,
            theme,
            font_size,
            opacity,
        )
    }

    pub fn close<C: Connection>(self, conn: &C) {
        let _ = conn.free_gc(self.gc);
        let _ = conn.destroy_window(self.window);
        let _ = conn.flush();
    }

    /// Handle mouse motion inside the popup; returns `true` if redraw is needed.
    pub fn on_motion(&mut self, x: i32, y: i32) -> bool {
        match &mut self.view {
            PopupView::Launcher {
                selected,
                scroll_px,
                hover_cat,
                ..
            } => {
                let mut changed = false;
                let new_cat = if (54..=78).contains(&y) {
                    hit_category_tab(x, i32::from(self.width))
                } else {
                    None
                };
                if *hover_cat != new_cat {
                    *hover_cat = new_cat;
                    changed = true;
                }
                if y >= 86 && y < i32::from(self.height) - 28 {
                    let row = ((y - 86 + scroll_px.round() as i32) / 36).max(0) as usize;
                    if *selected != row {
                        *selected = row;
                        changed = true;
                    }
                }
                changed
            }
            PopupView::WindowMenu { hover_item, .. } => {
                let next = menu_item_at(y, 7);
                if *hover_item != next {
                    *hover_item = next;
                    true
                } else {
                    false
                }
            }
            PopupView::PowerMenu { hover_item } => {
                let next = menu_item_at(y, 7);
                if *hover_item != next {
                    *hover_item = next;
                    true
                } else {
                    false
                }
            }
            PopupView::BarMenu { hover_item, .. } => {
                let next = menu_item_at(y, 6);
                if *hover_item != next {
                    *hover_item = next;
                    true
                } else {
                    false
                }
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
                scroll_px,
                target_scroll_px,
                category,
                ..
            } => {
                let filtered = render::filter_launcher_apps(apps, query, category.as_deref());
                let list_h = (i32::from(self.height) - 86 - 28).max(36);
                let max_scroll = ((filtered.len() as i32) * 36 - list_h).max(0) as f32;
                // Smooth wheel scroll (1.5 rows per notch)
                if button == 4 {
                    *target_scroll_px = (*target_scroll_px - 54.0).clamp(0.0, max_scroll);
                    return PopupAction::None;
                }
                if button == 5 {
                    *target_scroll_px = (*target_scroll_px + 54.0).clamp(0.0, max_scroll);
                    return PopupAction::None;
                }
                if button != 1 {
                    return PopupAction::None;
                }
                if (54..=78).contains(&y) {
                    if let Some(ci) = hit_category_tab(x, i32::from(self.width)) {
                        let cat = render::launcher_categories()[ci];
                        *category = if cat == "All" {
                            None
                        } else {
                            Some(cat.to_string())
                        };
                        *selected = 0;
                        *scroll_px = 0.0;
                        *target_scroll_px = 0.0;
                    }
                    return PopupAction::None;
                }
                if y >= 86 && y < i32::from(self.height) - 28 {
                    let idx = ((y - 86 + scroll_px.round() as i32) / 36).max(0) as usize;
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
                app_class,
                minimized,
                current_desktop,
                ..
            } => {
                if button != 1 {
                    return PopupAction::None;
                }
                let Some(idx) = menu_item_at(y, 7) else {
                    return PopupAction::None;
                };
                let wid = *window_id;
                let was_min = *minimized;
                let cur_desk = *current_desktop;
                let cls = app_class.clone();
                match idx {
                    0 => PopupAction::FocusWindow(wid),
                    1 => {
                        if was_min {
                            PopupAction::FocusWindow(wid)
                        } else {
                            PopupAction::MinimizeWindow(wid)
                        }
                    }
                    2 => PopupAction::ToggleMaximizeWindow(wid),
                    3 => PopupAction::ToggleAboveWindow(wid),
                    4 => PopupAction::MoveWindowNextWorkspace {
                        window_id: wid,
                        current_desktop: cur_desk,
                    },
                    5 => PopupAction::PinWindowApp(cls),
                    6 => PopupAction::CloseWindow(wid),
                    _ => PopupAction::None,
                }
            }
            PopupView::PowerMenu { .. } => {
                if button != 1 {
                    return PopupAction::None;
                }
                let Some(idx) = menu_item_at(y, 7) else {
                    return PopupAction::None;
                };
                match idx {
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
                            (
                                "loginctl",
                                &[
                                    "terminate-user",
                                    &std::env::var("USER").unwrap_or_default(),
                                ],
                            ),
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
            PopupView::BarMenu { .. } => {
                if button != 1 {
                    return PopupAction::None;
                }
                let Some(idx) = menu_item_at(y, 6) else {
                    return PopupAction::None;
                };
                match idx {
                    0 => PopupAction::TogglePosition,
                    1 => PopupAction::CycleTheme,
                    2 => PopupAction::ToggleFloating,
                    3 => PopupAction::RefreshApps,
                    4 => PopupAction::ReloadConfig,
                    5 => PopupAction::QuitPanel,
                    _ => PopupAction::None,
                }
            }
            PopupView::Calendar => PopupAction::None,
        }
    }

    /// Handle X11 `KeyPress` with dynamic keysyms + Tab / Ctrl+U / Home / End / PgUp / PgDn.
    pub fn on_key(
        &mut self,
        keycode: u8,
        state_mask: u16,
        apps: &[DesktopApp],
    ) -> (bool, PopupAction) {
        let shift = (state_mask & 1) != 0;
        let ctrl = (state_mask & 4) != 0;
        let keysym = self
            .lookup_keysym(keycode, shift)
            .unwrap_or_else(|| fallback_keysym(keycode, shift));

        // Escape
        if keysym == 0xFF1B || keycode == 9 {
            return (false, PopupAction::Close);
        }

        let PopupView::Launcher {
            query,
            selected,
            scroll_px,
            target_scroll_px,
            category,
            ..
        } = &mut self.view
        else {
            return (false, PopupAction::None);
        };

        let filtered = render::filter_launcher_apps(apps, query, category.as_deref());
        let list_h = (i32::from(self.height) - 86 - 28).max(36);
        let max_scroll = ((filtered.len() as i32) * 36 - list_h).max(0) as f32;

        // Ctrl+U clears search query
        if ctrl && (keysym == b'u' as u32 || keysym == b'U' as u32) {
            if !query.is_empty() {
                query.clear();
                *selected = 0;
                *scroll_px = 0.0;
                *target_scroll_px = 0.0;
                return (true, PopupAction::None);
            }
            return (false, PopupAction::None);
        }

        match keysym {
            // Return / KP_Enter
            0xFF0D | 0xFF8D => {
                if let Some(app) = filtered.get(*selected) {
                    let _ = app.launch();
                    return (false, PopupAction::Close);
                }
                (false, PopupAction::None)
            }
            // Tab cycles categories
            0xFF09 => {
                let cats = render::launcher_categories();
                let cur_idx = match category.as_deref() {
                    None => 0,
                    Some(c) => cats.iter().position(|&x| x == c).unwrap_or(0),
                };
                let next_idx = (cur_idx + 1) % cats.len();
                *category = if next_idx == 0 {
                    None
                } else {
                    Some(cats[next_idx].to_string())
                };
                *selected = 0;
                *scroll_px = 0.0;
                *target_scroll_px = 0.0;
                (true, PopupAction::None)
            }
            // BackSpace
            0xFF08 => {
                if query.pop().is_some() {
                    *selected = 0;
                    *scroll_px = 0.0;
                    *target_scroll_px = 0.0;
                    (true, PopupAction::None)
                } else {
                    (false, PopupAction::None)
                }
            }
            // Up
            0xFF52 => {
                if *selected > 0 {
                    *selected -= 1;
                    ensure_selected_visible(*selected, list_h, max_scroll, target_scroll_px);
                    return (true, PopupAction::None);
                }
                (false, PopupAction::None)
            }
            // Down
            0xFF54 => {
                if *selected + 1 < filtered.len() {
                    *selected += 1;
                    ensure_selected_visible(*selected, list_h, max_scroll, target_scroll_px);
                    return (true, PopupAction::None);
                }
                (false, PopupAction::None)
            }
            // Home
            0xFF50 => {
                *selected = 0;
                *target_scroll_px = 0.0;
                (true, PopupAction::None)
            }
            // End
            0xFF57 if !filtered.is_empty() => {
                *selected = filtered.len() - 1;
                *target_scroll_px = max_scroll;
                (true, PopupAction::None)
            }
            // PageUp
            0xFF55 => {
                *selected = selected.saturating_sub(6);
                ensure_selected_visible(*selected, list_h, max_scroll, target_scroll_px);
                (true, PopupAction::None)
            }
            // PageDown
            0xFF56 if !filtered.is_empty() => {
                *selected = (*selected + 6).min(filtered.len() - 1);
                ensure_selected_visible(*selected, list_h, max_scroll, target_scroll_px);
                (true, PopupAction::None)
            }
            // Printable Latin-1 / ASCII keysyms (0x0020..=0x007E)
            0x0020..=0x007E if !ctrl => {
                if let Some(ch) = char::from_u32(keysym) {
                    query.push(ch);
                    *selected = 0;
                    *scroll_px = 0.0;
                    *target_scroll_px = 0.0;
                    return (true, PopupAction::None);
                }
                (false, PopupAction::None)
            }
            _ => (false, PopupAction::None),
        }
    }

    fn lookup_keysym(&self, keycode: u8, shift: bool) -> Option<u32> {
        let (min_kc, per_kc, syms) = self.keymap.as_ref()?;
        if keycode < *min_kc || *per_kc == 0 {
            return None;
        }
        let base = usize::from(keycode - *min_kc) * usize::from(*per_kc);
        let col = if shift && *per_kc > 1 { 1 } else { 0 };
        let sym = *syms.get(base + col)?;
        if sym != 0 {
            Some(sym)
        } else {
            syms.get(base).copied().filter(|&s| s != 0)
        }
    }
}

fn fetch_keymap<C: Connection>(conn: &C) -> Option<(u8, u8, Vec<u32>)> {
    let min_kc = conn.setup().min_keycode;
    let max_kc = conn.setup().max_keycode;
    let count = max_kc.saturating_sub(min_kc).saturating_add(1);
    let reply = conn
        .get_keyboard_mapping(min_kc, count)
        .ok()?
        .reply()
        .ok()?;
    Some((min_kc, reply.keysyms_per_keycode, reply.keysyms))
}

fn ensure_selected_visible(
    selected: usize,
    list_h: i32,
    max_scroll: f32,
    target_scroll_px: &mut f32,
) {
    let row_top = (selected as i32 * 36) as f32;
    let row_bot = row_top + 36.0;
    if row_top < *target_scroll_px {
        *target_scroll_px = row_top.clamp(0.0, max_scroll);
    } else if row_bot > *target_scroll_px + list_h as f32 {
        *target_scroll_px = (row_bot - list_h as f32).clamp(0.0, max_scroll);
    }
}

fn hit_category_tab(x: i32, width: i32) -> Option<usize> {
    let cats = render::launcher_categories();
    let mut cx = 12;
    for (ci, &cat) in cats.iter().enumerate() {
        let cw = (cat.len() as i32 * 7 + 16).max(40);
        if cx + cw > width - 12 {
            break;
        }
        if x >= cx && x < cx + cw {
            return Some(ci);
        }
        cx += cw + 6;
    }
    None
}

fn menu_item_at(y: i32, count: usize) -> Option<usize> {
    if y < 38 {
        return None;
    }
    let idx = ((y - 38) / 30) as usize;
    (idx < count).then_some(idx)
}

fn popup_dimensions(view: &PopupView) -> (u16, u16) {
    match view {
        PopupView::Launcher { .. } => (440, 404),
        PopupView::WindowMenu { .. } => (232, 258),
        PopupView::Calendar => (256, 260),
        PopupView::PowerMenu { .. } => (224, 258),
        PopupView::BarMenu { .. } => (236, 228),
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

/// Apply a popup action targeting an EWMH window (including fixed Next Workspace wrap-around!).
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
        PopupAction::ToggleAboveWindow(wid) => {
            let _ = ewmh::toggle_above_window(conn, root, atoms, wid);
        }
        PopupAction::MoveWindowNextWorkspace {
            window_id,
            current_desktop,
        } => {
            let count = workspace_count.max(1);
            let next = (current_desktop.max(0) as u32 + 1) % count;
            let _ = ewmh::move_window_to_desktop(conn, root, atoms, window_id, next);
        }
        PopupAction::CloseWindow(wid) => {
            let _ = ewmh::close_window(conn, root, atoms, wid);
        }
        _ => {}
    }
}

fn fallback_keysym(kc: u8, shift: bool) -> u32 {
    match kc {
        9 => 0xFF1B,
        22 => 0xFF08,
        23 => 0xFF09,
        36 | 104 => 0xFF0D,
        110 => 0xFF50,
        111 => 0xFF52,
        112 => 0xFF55,
        115 => 0xFF57,
        116 => 0xFF54,
        117 => 0xFF56,
        _ => {
            let ch = match kc {
                10 => '1', 11 => '2', 12 => '3', 13 => '4', 14 => '5',
                15 => '6', 16 => '7', 17 => '8', 18 => '9', 19 => '0',
                20 => '-', 24 => 'q', 25 => 'w', 26 => 'e', 27 => 'r',
                28 => 't', 29 => 'y', 30 => 'u', 31 => 'i', 32 => 'o',
                33 => 'p', 38 => 'a', 39 => 's', 40 => 'd', 41 => 'f',
                42 => 'g', 43 => 'h', 44 => 'j', 45 => 'k', 46 => 'l',
                52 => 'z', 53 => 'x', 54 => 'c', 55 => 'v', 56 => 'b',
                57 => 'n', 58 => 'm', 60 => '.', 65 => ' ',
                _ => return 0,
            };
            (if shift { ch.to_ascii_uppercase() } else { ch }) as u32
        }
    }
}
