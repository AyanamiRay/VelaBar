//! Floating override-redirect X11 popup manager (v0.3.0):
//! - Refresh-rate-independent cubic ease-out slide-in + 75ms smooth fade/slide-out close!
//! - Pre-mapped background + immediate paint (ZERO first-frame black flash)
//! - HiDPI fractional scaling & composited drop-shadow padding coordinate translation
//! - Cached Pinyin App Launcher with dt-independent sub-pixel smooth scrolling
//! - Interactive Lunar Calendar (prev/next month, Today jump, wheel navigation)
//! - Interactive Volume Slider + Mute + Audio Output Sink switcher popup
//! - Live SysMon Sparkline + Top-5 Processes popup & Network live throughput popup
//! - Live-preview BarMenu (click-to-cycle Theme, Auto-Hide, Indicator, Floating, Height!)

use std::process::{Command, Stdio};
use std::time::Instant;

use anyhow::Result;
use chrono::{Datelike, Local};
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
use crate::render::{self, PopupView, Renderer, POPUP_SHADOW_PAD};
use crate::theme::Theme;
use crate::visual::WindowVisual;

const SLIDE_ANIM_MS: f32 = 115.0;
const CLOSE_ANIM_MS: f32 = 75.0;
const SLIDE_OFFSET_PX: f32 = 12.0;
const SCROLL_RATE: f32 = 24.0;

/// Action emitted by a popup click, drag, wheel, or keypress for the main runtime to execute.
#[derive(Debug, Clone)]
pub enum PopupAction {
    None,
    Close,
    ReloadConfig,
    QuitPanel,
    RefreshApps,
    TogglePosition,
    CycleTheme,
    CycleAutoHide,
    CycleIndicatorStyle,
    ToggleFloating,
    AdjustHeight(i16),
    SetVolume(u8),
    AdjustVolume(i8),
    ToggleMute,
    SetAudioSink(String),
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

impl PopupAction {
    /// True if executing this action should keep the popup open for live interactive tweaking.
    #[must_use]
    pub const fn keeps_popup_open(&self) -> bool {
        matches!(
            self,
            Self::None
                | Self::CycleTheme
                | Self::CycleAutoHide
                | Self::CycleIndicatorStyle
                | Self::ToggleFloating
                | Self::AdjustHeight(_)
                | Self::SetVolume(_)
                | Self::AdjustVolume(_)
                | Self::ToggleMute
                | Self::SetAudioSink(_)
        )
    }
}

/// Outcome of one animation tick on an `ActivePopup`.
#[derive(Debug, Clone, Copy, Default)]
pub struct PopupTick {
    pub need_repaint: bool,
    pub finished_closing: bool,
}

/// Active floating popup window on X11 with animation & smooth-scroll state.
pub struct ActivePopup {
    pub window: Window,
    pub gc: Gcontext,
    pub x: i32,
    pub target_y: i32,
    pub width: u16,
    pub height: u16,
    pub scale: f32,
    pub composited: bool,
    pub position: PanelPosition,
    pub view: PopupView,
    opened_at: Instant,
    closing_at: Option<Instant>,
    animations: bool,
    last_anim_done: bool,
    /// Dynamic keyboard mapping fetched once for the popup lifetime.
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
        scale: f32,
        anchor_x: i32,
        mut view: PopupView,
        renderer: &mut Renderer,
        apps: &[DesktopApp],
        telemetry: &TelemetrySnapshot,
        theme: &Theme,
        font_size: u16,
        animations: bool,
    ) -> Result<Self> {
        view.ensure_launcher_cache(apps);
        let s = scale.clamp(0.75, 3.0);
        let (width, height) = popup_dimensions(&view, s, visual.composited);
        let shadow_pad = if visual.composited { POPUP_SHADOW_PAD } else { 0 };
        let x = (anchor_x - shadow_pad).clamp(
            mon.x + 2,
            mon.x + i32::from(mon.width) - i32::from(width) - 2,
        );
        let (_, bar_y, _) = mon.bar_geometry(position, bar_height, floating);
        let target_y = match position {
            PanelPosition::Top => bar_y + i32::from(bar_height) + 4 - shadow_pad,
            PanelPosition::Bottom => bar_y - i32::from(height) - 4 + shadow_pad,
        };
        let initial_y = if animations {
            let off = (SLIDE_OFFSET_PX * s).round() as i32;
            match position {
                PanelPosition::Top => target_y - off,
                PanelPosition::Bottom => target_y + off,
            }
        } else {
            target_y
        };

        let win = conn.generate_id()?;
        let mask = EventMask::EXPOSURE
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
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
            s,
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
            scale: s,
            composited: visual.composited,
            position,
            view,
            opened_at: Instant::now(),
            closing_at: None,
            animations,
            last_anim_done: !animations,
            keymap,
        })
    }

    #[must_use]
    pub fn is_closing(&self) -> bool {
        self.closing_at.is_some()
    }

    /// Initiate smooth 75ms fade/slide-out close when animations+compositor are active.
    /// Returns `true` if the popup should be closed immediately without animating.
    pub fn begin_close(&mut self) -> bool {
        if !self.animations || !self.composited {
            return true;
        }
        if self.closing_at.is_none() {
            self.closing_at = Some(Instant::now());
        }
        false
    }

    #[must_use]
    pub fn is_animating(&self) -> bool {
        if self.closing_at.is_some() || !self.last_anim_done {
            return true;
        }
        if let PopupView::Launcher {
            scroll_px,
            target_scroll_px,
            ..
        } = &self.view
        {
            return (scroll_px - target_scroll_px).abs() > 0.4;
        }
        false
    }

    /// Advance refresh-rate-independent slide-in, close fade-out, and smooth scroll animations.
    pub fn tick_animation<C: Connection>(
        &mut self,
        conn: &C,
        visual: &WindowVisual,
        dt_secs: f32,
    ) -> PopupTick {
        let mut out = PopupTick::default();

        // Smooth 75ms fade/slide-out close
        if let Some(started) = self.closing_at {
            let t = ((started.elapsed().as_secs_f32() * 1000.0) / CLOSE_ANIM_MS).clamp(0.0, 1.0);
            if t >= 1.0 {
                out.finished_closing = true;
                return out;
            }
            let off = (t * 6.0 * self.scale).round() as i32;
            let y = match self.position {
                PanelPosition::Top => self.target_y - off,
                PanelPosition::Bottom => self.target_y + off,
            };
            let _ = conn.configure_window(self.window, &ConfigureWindowAux::new().y(y));
            let _ = conn.flush();
            out.need_repaint = true;
            return out;
        }

        if !self.last_anim_done {
            let t = ((self.opened_at.elapsed().as_secs_f32() * 1000.0) / SLIDE_ANIM_MS)
                .clamp(0.0, 1.0);
            let ease = 1.0 - (1.0 - t).powi(3);
            let off = ((1.0 - ease) * SLIDE_OFFSET_PX * self.scale).round() as i32;
            let y = match self.position {
                PanelPosition::Top => self.target_y - off,
                PanelPosition::Bottom => self.target_y + off,
            };
            let _ = conn.configure_window(self.window, &ConfigureWindowAux::new().y(y));
            let _ = conn.flush();
            if visual.composited {
                out.need_repaint = true;
            }
            if t >= 1.0 {
                self.last_anim_done = true;
                out.need_repaint = true;
            }
        }

        if let PopupView::Launcher {
            scroll_px,
            target_scroll_px,
            ..
        } = &mut self.view
        {
            let diff = *target_scroll_px - *scroll_px;
            if diff.abs() > 0.4 {
                let factor = 1.0 - (-SCROLL_RATE * dt_secs).exp();
                *scroll_px += diff * factor;
                out.need_repaint = true;
            } else if (*scroll_px - *target_scroll_px).abs() > 0.0 {
                *scroll_px = *target_scroll_px;
                out.need_repaint = true;
            }
        }

        out
    }

    /// True if root coordinate `(rx, ry)` lies inside this popup's visible card.
    #[must_use]
    pub const fn contains_root_point(&self, rx: i32, ry: i32) -> bool {
        let pad = if self.composited { POPUP_SHADOW_PAD } else { 0 };
        rx >= self.x + pad
            && rx < self.x + self.width as i32 - pad
            && ry >= self.target_y + pad
            && ry < self.target_y + self.height as i32 - pad
    }

    /// Convert raw X11 event coordinates inside the popup window to logical unscaled card coords.
    fn to_logical(&self, x: i32, y: i32) -> (i32, i32, i32, i32) {
        let pad = if self.composited { POPUP_SHADOW_PAD } else { 0 };
        let lx = ((x - pad) as f32 / self.scale).round() as i32;
        let ly = ((y - pad) as f32 / self.scale).round() as i32;
        let lw = ((i32::from(self.width) - pad * 2) as f32 / self.scale).round() as i32;
        let lh = ((i32::from(self.height) - pad * 2) as f32 / self.scale).round() as i32;
        (lx, ly, lw, lh)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render<C: Connection>(
        &mut self,
        conn: &C,
        visual: &WindowVisual,
        renderer: &mut Renderer,
        apps: &[DesktopApp],
        telemetry: &TelemetrySnapshot,
        theme: &Theme,
        font_size: u16,
    ) -> Result<()> {
        self.view.ensure_launcher_cache(apps);
        let opacity = if let Some(started) = self.closing_at {
            let t = ((started.elapsed().as_secs_f32() * 1000.0) / CLOSE_ANIM_MS).clamp(0.0, 1.0);
            (1.0 - t).powi(2)
        } else if self.animations && visual.composited && !self.last_anim_done {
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
            self.scale,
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

    /// Handle mouse motion inside the popup. Returns `(dirty, optional_action)` (action used for volume slider drag!).
    pub fn on_motion(&mut self, x: i32, y: i32, telemetry: &TelemetrySnapshot) -> (bool, PopupAction) {
        let (lx, ly, lw, lh) = self.to_logical(x, y);
        match &mut self.view {
            PopupView::Launcher {
                selected,
                scroll_px,
                hover_cat,
                ..
            } => {
                let new_cat = if (54..78).contains(&ly) {
                    hit_category_tab(lx, lw)
                } else {
                    None
                };
                let mut changed = false;
                if new_cat != *hover_cat {
                    *hover_cat = new_cat;
                    changed = true;
                }
                let list_top = 86;
                let list_bottom = lh - 28;
                if ly >= list_top && ly < list_bottom {
                    let idx = ((ly - list_top + scroll_px.round() as i32) / 36).max(0) as usize;
                    if idx != *selected {
                        *selected = idx;
                        changed = true;
                    }
                }
                (changed, PopupAction::None)
            }
            PopupView::WindowMenu { hover_item, .. } => {
                let next = menu_item_at(ly, 7);
                if next != *hover_item {
                    *hover_item = next;
                    return (true, PopupAction::None);
                }
                (false, PopupAction::None)
            }
            PopupView::PowerMenu { hover_item } => {
                let next = menu_item_at(ly, 7);
                if next != *hover_item {
                    *hover_item = next;
                    return (true, PopupAction::None);
                }
                (false, PopupAction::None)
            }
            PopupView::BarMenu { hover_item, .. } => {
                let next = menu_item_at(ly, 9);
                if next != *hover_item {
                    *hover_item = next;
                    return (true, PopupAction::None);
                }
                (false, PopupAction::None)
            }
            PopupView::Calendar { hover_nav, .. } => {
                let next = calendar_nav_at(lx, ly, lw);
                if next != *hover_nav {
                    *hover_nav = next;
                    return (true, PopupAction::None);
                }
                (false, PopupAction::None)
            }
            PopupView::VolumePopup {
                dragging,
                hover_sink,
                hover_mute,
            } => {
                if *dragging {
                    let pct = volume_slider_percent(lx, lw);
                    return (true, PopupAction::SetVolume(pct));
                }
                let next_mute = (14..46).contains(&lx) && (44..72).contains(&ly);
                let next_sink = if ly >= 112 {
                    let idx = ((ly - 112) / 28) as usize;
                    (idx < telemetry.audio_sinks.len().min(4)).then_some(idx)
                } else {
                    None
                };
                if next_mute != *hover_mute || next_sink != *hover_sink {
                    *hover_mute = next_mute;
                    *hover_sink = next_sink;
                    return (true, PopupAction::None);
                }
                (false, PopupAction::None)
            }
            PopupView::SysMonPopup | PopupView::NetworkPopup => (false, PopupAction::None),
        }
    }

    pub fn on_button_release(&mut self) {
        if let PopupView::VolumePopup { dragging, .. } = &mut self.view {
            *dragging = false;
        }
    }

    /// Handle mouse click or scroll wheel inside the popup.
    pub fn on_button(
        &mut self,
        button: u8,
        x: i32,
        y: i32,
        apps: &[DesktopApp],
        telemetry: &TelemetrySnapshot,
    ) -> PopupAction {
        let (lx, ly, lw, lh) = self.to_logical(x, y);
        self.view.ensure_launcher_cache(apps);

        match &mut self.view {
            PopupView::Launcher {
                selected,
                scroll_px,
                target_scroll_px,
                category,
                cached_indices,
                cache_valid,
                ..
            } => {
                let list_h = (lh - 86 - 28).max(36);
                let max_scroll = ((cached_indices.len() as i32) * 36 - list_h).max(0) as f32;

                if button == 4 {
                    *target_scroll_px = (*target_scroll_px - 72.0).clamp(0.0, max_scroll);
                    return PopupAction::None;
                }
                if button == 5 {
                    *target_scroll_px = (*target_scroll_px + 72.0).clamp(0.0, max_scroll);
                    return PopupAction::None;
                }
                if button != 1 {
                    return PopupAction::None;
                }
                if (54..78).contains(&ly) {
                    if let Some(ci) = hit_category_tab(lx, lw) {
                        let cats = render::launcher_categories();
                        if let Some(&cat) = cats.get(ci) {
                            *category = if cat == "All" {
                                None
                            } else {
                                Some(cat.to_string())
                            };
                            *selected = 0;
                            *scroll_px = 0.0;
                            *target_scroll_px = 0.0;
                            *cache_valid = false;
                        }
                    }
                    return PopupAction::None;
                }
                let list_top = 86;
                let list_bottom = lh - 28;
                if ly >= list_top && ly < list_bottom {
                    let idx = ((ly - list_top + scroll_px.round() as i32) / 36).max(0) as usize;
                    if let Some(&app_idx) = cached_indices.get(idx) {
                        if let Some(app) = apps.get(app_idx) {
                            let _ = app.launch();
                            return PopupAction::Close;
                        }
                    }
                }
                PopupAction::None
            }
            PopupView::WindowMenu {
                window_id,
                app_class,
                current_desktop,
                ..
            } => {
                if button != 1 {
                    return PopupAction::None;
                }
                let Some(idx) = menu_item_at(ly, 7) else {
                    return PopupAction::None;
                };
                let wid = *window_id;
                let cls = app_class.clone();
                let cur_desk = *current_desktop;
                match idx {
                    0 => PopupAction::FocusWindow(wid),
                    1 => PopupAction::MinimizeWindow(wid),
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
            PopupView::Calendar { year, month, .. } => {
                let delta = match button {
                    4 => Some(-1),
                    5 => Some(1),
                    1 => calendar_nav_at(lx, ly, lw),
                    _ => None,
                };
                match delta {
                    Some(-1) => {
                        if *month == 1 {
                            *year -= 1;
                            *month = 12;
                        } else {
                            *month -= 1;
                        }
                    }
                    Some(1) => {
                        if *month == 12 {
                            *year += 1;
                            *month = 1;
                        } else {
                            *month += 1;
                        }
                    }
                    Some(0) => {
                        let now = Local::now();
                        *year = now.year();
                        *month = now.month();
                    }
                    _ => {}
                }
                PopupAction::None
            }
            PopupView::VolumePopup { dragging, .. } => {
                if button == 4 {
                    return PopupAction::AdjustVolume(5);
                }
                if button == 5 {
                    return PopupAction::AdjustVolume(-5);
                }
                if button != 1 {
                    return PopupAction::None;
                }
                // Mute icon click
                if (14..46).contains(&lx) && (44..72).contains(&ly) {
                    return PopupAction::ToggleMute;
                }
                // Slider click / drag start
                if lx >= 50 && lx <= lw - 10 && (40..76).contains(&ly) {
                    *dragging = true;
                    let pct = volume_slider_percent(lx, lw);
                    return PopupAction::SetVolume(pct);
                }
                // Output sink selection
                if ly >= 112 {
                    let idx = ((ly - 112) / 28) as usize;
                    if let Some(sink) = telemetry.audio_sinks.get(idx) {
                        return PopupAction::SetAudioSink(sink.id.clone());
                    }
                }
                PopupAction::None
            }
            PopupView::PowerMenu { .. } => {
                if button != 1 {
                    return PopupAction::None;
                }
                let Some(idx) = menu_item_at(ly, 7) else {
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
                let Some(idx) = menu_item_at(ly, 9) else {
                    return PopupAction::None;
                };
                match idx {
                    0 => PopupAction::TogglePosition,
                    1 => PopupAction::CycleTheme,
                    2 => PopupAction::CycleAutoHide,
                    3 => PopupAction::CycleIndicatorStyle,
                    4 => PopupAction::ToggleFloating,
                    5 => {
                        if lx >= lw - 58 {
                            PopupAction::AdjustHeight(2)
                        } else {
                            PopupAction::AdjustHeight(-2)
                        }
                    }
                    6 => PopupAction::RefreshApps,
                    7 => PopupAction::ReloadConfig,
                    8 => PopupAction::QuitPanel,
                    _ => PopupAction::None,
                }
            }
            PopupView::SysMonPopup | PopupView::NetworkPopup => PopupAction::None,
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

        let (_, _, _, lh) = self.to_logical(0, 0);
        self.view.ensure_launcher_cache(apps);

        let PopupView::Launcher {
            query,
            selected,
            scroll_px,
            target_scroll_px,
            category,
            cached_indices,
            cache_valid,
            ..
        } = &mut self.view
        else {
            return (false, PopupAction::None);
        };

        let list_h = (lh - 86 - 28).max(36);
        let max_scroll = ((cached_indices.len() as i32) * 36 - list_h).max(0) as f32;

        // Ctrl+U clears search query
        if ctrl && (keysym == b'u' as u32 || keysym == b'U' as u32) {
            if !query.is_empty() {
                query.clear();
                *selected = 0;
                *scroll_px = 0.0;
                *target_scroll_px = 0.0;
                *cache_valid = false;
                return (true, PopupAction::None);
            }
            return (false, PopupAction::None);
        }

        match keysym {
            // Return / KP_Enter
            0xFF0D | 0xFF8D => {
                if let Some(&app_idx) = cached_indices.get(*selected) {
                    if let Some(app) = apps.get(app_idx) {
                        let _ = app.launch();
                        return (false, PopupAction::Close);
                    }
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
                *cache_valid = false;
                (true, PopupAction::None)
            }
            // BackSpace
            0xFF08 => {
                if query.pop().is_some() {
                    *selected = 0;
                    *scroll_px = 0.0;
                    *target_scroll_px = 0.0;
                    *cache_valid = false;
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
                if *selected + 1 < cached_indices.len() {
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
            0xFF57 if !cached_indices.is_empty() => {
                *selected = cached_indices.len() - 1;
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
            0xFF56 if !cached_indices.is_empty() => {
                *selected = (*selected + 6).min(cached_indices.len() - 1);
                ensure_selected_visible(*selected, list_h, max_scroll, target_scroll_px);
                (true, PopupAction::None)
            }
            // Printable ASCII/Latin-1 (0x0020..=0x007E) OR X11 Unicode keysym (0x0100_0000 | codepoint)
            0x0020..=0x007E if !ctrl => {
                if let Some(ch) = char::from_u32(keysym) {
                    query.push(ch);
                    *selected = 0;
                    *scroll_px = 0.0;
                    *target_scroll_px = 0.0;
                    *cache_valid = false;
                    return (true, PopupAction::None);
                }
                (false, PopupAction::None)
            }
            0x0100_0100..=0x0110_FFFF if !ctrl => {
                if let Some(ch) = char::from_u32(keysym & 0x00FF_FFFF) {
                    query.push(ch);
                    *selected = 0;
                    *scroll_px = 0.0;
                    *target_scroll_px = 0.0;
                    *cache_valid = false;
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

fn calendar_nav_at(lx: i32, ly: i32, lw: i32) -> Option<i8> {
    if !(10..34).contains(&ly) {
        return None;
    }
    if (12..38).contains(&lx) {
        Some(-1)
    } else if lx >= lw - 38 && lx < lw - 12 {
        Some(1)
    } else if lx >= lw - 92 && lx < lw - 44 {
        Some(0)
    } else {
        None
    }
}

fn volume_slider_percent(lx: i32, lw: i32) -> u8 {
    let track_x = 56;
    let track_w = (lw - 72).max(80);
    let frac = ((lx - track_x) as f32 / track_w as f32).clamp(0.0, 1.0);
    (frac * 150.0).round().clamp(0.0, 150.0) as u8
}

fn menu_item_at(y: i32, count: usize) -> Option<usize> {
    if y < 38 {
        return None;
    }
    let idx = ((y - 38) / 30) as usize;
    (idx < count).then_some(idx)
}

fn popup_dimensions(view: &PopupView, scale: f32, composited: bool) -> (u16, u16) {
    let (lw, lh): (i32, i32) = match view {
        PopupView::Launcher { .. } => (440, 404),
        PopupView::WindowMenu { .. } => (232, 258),
        PopupView::Calendar { .. } => (294, 310),
        PopupView::VolumePopup { .. } => (270, 232),
        PopupView::SysMonPopup => (300, 266),
        PopupView::NetworkPopup => (260, 156),
        PopupView::PowerMenu { .. } => (224, 258),
        PopupView::BarMenu { .. } => (256, 318),
    };
    let pad = if composited { POPUP_SHADOW_PAD * 2 } else { 0 };
    let w = ((lw as f32 * scale).round() as i32 + pad) as u16;
    let h = ((lh as f32 * scale).round() as i32 + pad) as u16;
    (w, h)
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

/// Apply a popup action targeting an EWMH window (including Next Workspace wrap-around).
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
