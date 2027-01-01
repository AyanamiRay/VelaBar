//! Reusable, smooth-gliding X11 Hover Tooltip window.
//!
//! - 200ms hover debounce prevents noisy flicker when crossing the taskbar.
//! - Once visible, moving horizontally between taskbar buttons smoothly glides
//!   the tooltip `x` position at 60fps without unmapping or recreating the window.
//! - Pre-renders before `map_window` to eliminate first-frame black flash.

use std::time::{Duration, Instant};

use anyhow::Result;
use sp_core::settings::PanelPosition;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ConfigureWindowAux, ConnectionExt, CreateWindowAux, EventMask, Gcontext, PropMode, Window,
    WindowClass,
};
use x11rb::wrapper::ConnectionExt as WrapperExt;

use crate::atoms::Atoms;
use crate::ewmh::MonitorGeometry;
use crate::layout::HitTarget;
use crate::render::Renderer;
use crate::theme::Theme;
use crate::visual::WindowVisual;

const DEBOUNCE: Duration = Duration::from_millis(200);
const POP_IN_MS: f32 = 110.0;

/// Content displayed inside the hover tooltip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TooltipContent {
    pub title: String,
    pub subtitle: Option<String>,
}

/// Manages a single reusable override-redirect tooltip window across all monitors.
pub struct TooltipController {
    window: Option<Window>,
    gc: Option<Gcontext>,
    visible: bool,
    pending_target: Option<(usize, HitTarget, Instant)>,
    active_target: Option<(usize, HitTarget)>,
    content: Option<TooltipContent>,
    current_x: f32,
    target_x: f32,
    anchor_y: i32,
    width: u16,
    height: u16,
    shown_at: Instant,
    position: PanelPosition,
    dirty: bool,
}

impl Default for TooltipController {
    fn default() -> Self {
        Self::new()
    }
}

impl TooltipController {
    #[must_use]
    pub fn new() -> Self {
        Self {
            window: None,
            gc: None,
            visible: false,
            pending_target: None,
            active_target: None,
            content: None,
            current_x: 0.0,
            target_x: 0.0,
            anchor_y: 0,
            width: 160,
            height: 36,
            shown_at: Instant::now(),
            position: PanelPosition::Bottom,
            dirty: false,
        }
    }

    #[must_use]
    pub fn window(&self) -> Option<Window> {
        self.window
    }

    #[must_use]
    pub fn is_animating(&self, animations_enabled: bool) -> bool {
        if !self.visible || !animations_enabled {
            return false;
        }
        let sliding_x = (self.current_x - self.target_x).abs() > 0.6;
        let popping_in = (self.shown_at.elapsed().as_secs_f32() * 1000.0) < POP_IN_MS;
        sliding_x || popping_in
    }

    /// Time remaining until the hover debounce triggers (used for exact `poll` timeout!).
    #[must_use]
    pub fn next_debounce_timeout(&self) -> Option<Duration> {
        let (_, _, started) = self.pending_target?;
        let elapsed = started.elapsed();
        if elapsed >= DEBOUNCE {
            Some(Duration::ZERO)
        } else {
            Some(DEBOUNCE - elapsed)
        }
    }

    /// Notify controller that the mouse moved onto `(monitor_idx, target)` or left (`None`).
    #[allow(clippy::too_many_arguments)]
    pub fn set_hover(
        &mut self,
        enabled: bool,
        popup_open: bool,
        monitor_idx: usize,
        mon: &MonitorGeometry,
        target: Option<(HitTarget, i32, TooltipContent)>,
        position: PanelPosition,
        bar_height: u16,
        floating: bool,
    ) {
        if !enabled || popup_open {
            self.pending_target = None;
            self.active_target = None;
            return;
        }

        let Some((hit, anchor_center_x, content)) = target else {
            self.pending_target = None;
            self.active_target = None;
            return;
        };

        let (w, h) = measure_tooltip(&content);
        let desired_x = (anchor_center_x - i32::from(w) / 2)
            .clamp(mon.x + 6, mon.x + i32::from(mon.width) - i32::from(w) - 6) as f32;
        let (_, bar_y, _) = mon.bar_geometry(position, bar_height, floating);
        let y = match position {
            PanelPosition::Top => bar_y + i32::from(bar_height) + 6,
            PanelPosition::Bottom => bar_y - i32::from(h) - 6,
        };

        self.position = position;
        self.anchor_y = y;

        // If already visible, smoothly glide directly to the new target without debounce!
        if self.visible {
            let changed = self.active_target != Some((monitor_idx, hit))
                || self.content.as_ref() != Some(&content)
                || self.width != w
                || self.height != h;
            self.active_target = Some((monitor_idx, hit));
            self.pending_target = None;
            self.target_x = desired_x;
            if changed {
                self.content = Some(content);
                self.width = w;
                self.height = h;
                self.dirty = true;
            }
            return;
        }

        // Not visible yet: start or continue 200ms debounce timer
        if self.pending_target.as_ref().map(|(m, t, _)| (*m, *t)) != Some((monitor_idx, hit)) {
            self.pending_target = Some((monitor_idx, hit, Instant::now()));
        }
        self.active_target = Some((monitor_idx, hit));
        self.content = Some(content);
        self.width = w;
        self.height = h;
        self.current_x = desired_x;
        self.target_x = desired_x;
    }

    /// Hide tooltip immediately (e.g. when mouse leaves the taskbar or user clicks).
    pub fn hide<C: Connection>(&mut self, conn: &C) {
        self.pending_target = None;
        self.active_target = None;
        if self.visible {
            if let Some(win) = self.window {
                let _ = conn.unmap_window(win);
                let _ = conn.flush();
            }
            self.visible = false;
        }
    }

    /// Advance debounce & 60fps glide/pop-in animation, rendering & configuring the X11 window.
    #[allow(clippy::too_many_arguments)]
    pub fn tick<C: Connection>(
        &mut self,
        conn: &C,
        root: Window,
        visual: &WindowVisual,
        atoms: &Atoms,
        renderer: &mut Renderer,
        theme: &Theme,
        font_size: u16,
        animations: bool,
    ) -> Result<()> {
        if self.active_target.is_none() {
            if self.visible {
                self.hide(conn);
            }
            return Ok(());
        }

        // Check debounce readiness
        if !self.visible {
            if let Some((_, _, started)) = self.pending_target {
                if started.elapsed() < DEBOUNCE {
                    return Ok(());
                }
            }
            self.pending_target = None;
            self.shown_at = Instant::now();
            self.dirty = true;
            self.ensure_window(conn, root, visual, atoms, theme)?;
        }

        let Some(win) = self.window else {
            return Ok(());
        };
        let Some(gc) = self.gc else {
            return Ok(());
        };
        let Some(content) = self.content.as_ref() else {
            return Ok(());
        };

        // Smooth horizontal glide interpolation
        let mut geom_changed = false;
        if animations {
            let dx = self.target_x - self.current_x;
            if dx.abs() > 0.6 {
                self.current_x += dx * 0.34;
                geom_changed = true;
            } else if self.current_x != self.target_x {
                self.current_x = self.target_x;
                geom_changed = true;
            }
        } else if self.current_x != self.target_x {
            self.current_x = self.target_x;
            geom_changed = true;
        }

        // Cubic ease-out vertical slide-in (8px)
        let progress = if animations {
            ((self.shown_at.elapsed().as_secs_f32() * 1000.0) / POP_IN_MS).clamp(0.0, 1.0)
        } else {
            1.0
        };
        let ease = 1.0 - (1.0 - progress).powi(3);
        let slide = ((1.0 - ease) * 8.0).round() as i32;
        let render_y = match self.position {
            PanelPosition::Top => self.anchor_y - slide,
            PanelPosition::Bottom => self.anchor_y + slide,
        };
        if progress < 1.0 {
            geom_changed = true;
            if visual.composited {
                self.dirty = true;
            }
        }

        let needs_map = !self.visible;
        if needs_map || geom_changed || self.dirty {
            conn.configure_window(
                win,
                &ConfigureWindowAux::new()
                    .x(self.current_x.round() as i32)
                    .y(render_y)
                    .width(u32::from(self.width))
                    .height(u32::from(self.height)),
            )?;
        }

        if needs_map {
            // Map and paint immediately in the same flush to avoid black flash
            conn.map_window(win)?;
            self.visible = true;
            self.dirty = true;
        }

        if self.dirty {
            let alpha = if visual.composited { ease } else { 1.0 };
            renderer.render_and_blit_tooltip(
                conn,
                win,
                gc,
                visual,
                self.width,
                self.height,
                &content.title,
                content.subtitle.as_deref(),
                theme,
                font_size,
                alpha,
            )?;
            self.dirty = false;
        } else if geom_changed {
            conn.flush()?;
        }

        Ok(())
    }

    pub fn destroy<C: Connection>(&mut self, conn: &C) {
        if let Some(gc) = self.gc.take() {
            let _ = conn.free_gc(gc);
        }
        if let Some(win) = self.window.take() {
            let _ = conn.destroy_window(win);
        }
        self.visible = false;
        let _ = conn.flush();
    }

    fn ensure_window<C: Connection>(
        &mut self,
        conn: &C,
        root: Window,
        visual: &WindowVisual,
        atoms: &Atoms,
        theme: &Theme,
    ) -> Result<()> {
        if self.window.is_some() {
            return Ok(());
        }
        let win = conn.generate_id()?;
        let aux = CreateWindowAux::new()
            .override_redirect(1)
            .background_pixel(visual.background_pixel(theme.popup_bg))
            .border_pixel(0)
            .colormap(visual.colormap)
            .event_mask(EventMask::EXPOSURE);

        conn.create_window(
            visual.depth,
            win,
            root,
            self.current_x.round() as i16,
            self.anchor_y as i16,
            self.width,
            self.height,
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
            &[atoms.net_wm_window_type_tooltip],
        )?;
        let gc = conn.generate_id()?;
        conn.create_gc(gc, win, &Default::default())?;
        self.window = Some(win);
        self.gc = Some(gc);
        Ok(())
    }
}

fn measure_tooltip(content: &TooltipContent) -> (u16, u16) {
    let title_cols = visual_cols(&content.title);
    let sub_cols = content.subtitle.as_deref().map_or(0, visual_cols);
    let max_cols = title_cols.max(sub_cols);
    let w = (max_cols * 8 + 26).clamp(110, 360) as u16;
    let h = if content.subtitle.is_some() { 46 } else { 30 };
    (w, h)
}

/// Approximate character column width (CJK chars count as 2 columns).
fn visual_cols(s: &str) -> usize {
    s.chars()
        .map(|c| if c.is_ascii() { 1 } else { 2 })
        .sum::<usize>()
        .min(44)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measure_tooltip_handles_cjk_and_subtitle() {
        let one_line = TooltipContent {
            title: "Firefox".into(),
            subtitle: None,
        };
        let two_line = TooltipContent {
            title: "火狐浏览器 — Debian 开发者文档".into(),
            subtitle: Some("Firefox · Workspace 2".into()),
        };
        assert_eq!(measure_tooltip(&one_line).1, 30);
        let (w, h) = measure_tooltip(&two_line);
        assert_eq!(h, 46);
        assert!((200..=360).contains(&w), "width={w}");
    }
}
