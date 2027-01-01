//! Pure-Rust 2D vector & CJK-capable text renderer (`tiny-skia` + `cosmic-text`).
//!
//! v0.2.0 memory & smoothness engineering:
//! - Reuses persistent `bar_pixmap`, `popup_pixmap`, `tooltip_pixmap`, and `blit_buf`
//!   (0 large steady-state heap allocations per frame).
//! - Bounded LRU `IconLruCache` (128 entries, `<=32x32` `Arc<RgbaIcon>`, zero pixel cloning).
//! - Periodically compacts `SwashCache` so months-long sessions stay flat on RSS.
//! - Compositor-aware 32-bit ARGB alpha blending (`panel.opacity` + true rounded popup corners)
//!   with automatic 24-bit opaque fallback.
//! - Smooth hover color interpolation, sub-pixel launcher scrolling + scrollbar,
//!   D-Bus SNI tray icons, Hover Tooltip rendering, and Bar right-click menu.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use chrono::{Datelike, Local, NaiveDate};
use cosmic_text::{
    Attrs, Buffer, Color as TextColor, Family, FontSystem, Metrics, Shaping, SwashCache, Weight,
};
use sp_core::desktop_entry::{self, DesktopApp};
use sp_core::settings::{PanelConfig, PanelPosition};
use sp_core::telemetry::{NetworkKind, TelemetrySnapshot};
use tiny_skia::{
    BlendMode, Color, FillRule, FilterQuality, GradientStop, LinearGradient, Paint,
    Path as SkPath, PathBuilder, Pixmap, PixmapPaint, PixmapRef, Point, Rect as SkRect,
    SpreadMode, Stroke, Transform,
};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, Gcontext, ImageFormat, Window};

use crate::ewmh::{DesktopState, ManagedWindow};
use crate::icon_cache::{IconLruCache, RgbaIcon};
use crate::layout::{BarLayout, HitTarget, Rect};
use crate::sni::SniItem;
use crate::theme::{skia_color, Theme};
use crate::visual::WindowVisual;

const ICON_CACHE_CAPACITY: usize = 128;
const SWASH_COMPACT_AFTER_DRAWS: u64 = 4096;

/// Popup contents rendered in a floating override-redirect window.
#[derive(Debug, Clone)]
pub enum PopupView {
    Launcher {
        query: String,
        selected: usize,
        /// Current animated vertical scroll offset in pixels.
        scroll_px: f32,
        /// Target vertical scroll offset in pixels.
        target_scroll_px: f32,
        category: Option<String>,
        hover_cat: Option<usize>,
    },
    WindowMenu {
        window_id: u32,
        title: String,
        app_class: String,
        minimized: bool,
        maximized: bool,
        above: bool,
        workspace_count: u32,
        current_desktop: i32,
        hover_item: Option<usize>,
    },
    Calendar,
    PowerMenu {
        hover_item: Option<usize>,
    },
    BarMenu {
        position: PanelPosition,
        theme_name: String,
        floating: bool,
        hover_item: Option<usize>,
    },
}

/// Persistent font system, bounded glyph/icon caches, and reusable framebuffers.
pub struct Renderer {
    font_system: FontSystem,
    swash_cache: SwashCache,
    glyph_draws: u64,
    icon_cache: IconLruCache,
    bar_pixmap: Option<Pixmap>,
    popup_pixmap: Option<Pixmap>,
    tooltip_pixmap: Option<Pixmap>,
    blit_buf: Vec<u8>,
}

impl Renderer {
    #[must_use]
    pub fn new() -> Self {
        Self {
            font_system: FontSystem::new(),
            swash_cache: SwashCache::new(),
            glyph_draws: 0,
            icon_cache: IconLruCache::new(ICON_CACHE_CAPACITY),
            bar_pixmap: None,
            popup_pixmap: None,
            tooltip_pixmap: None,
            blit_buf: Vec::new(),
        }
    }

    /// Clear transient caches on manual reload so newly installed icon themes appear.
    pub fn clear_caches(&mut self) {
        self.icon_cache.clear();
        self.swash_cache = SwashCache::new();
        self.glyph_draws = 0;
    }

    pub fn load_app_icon(&mut self, icon_name: &str) -> Option<Arc<RgbaIcon>> {
        self.icon_cache.get_or_load(icon_name)
    }

    /// Render the main taskbar bar into the reusable `bar_pixmap` and blit directly to X11.
    #[allow(clippy::too_many_arguments)]
    pub fn render_and_blit_bar<C: Connection>(
        &mut self,
        conn: &C,
        win: Window,
        gc: Gcontext,
        visual: &WindowVisual,
        layout: &BarLayout,
        config: &PanelConfig,
        theme: &Theme,
        desktop: &DesktopState,
        pinned_apps: &[DesktopApp],
        sni_items: &[SniItem],
        telemetry: &TelemetrySnapshot,
        clock_text: &str,
        hover_alphas: &HashMap<HitTarget, f32>,
        launcher_open: bool,
        dump_png: Option<&Path>,
    ) -> Result<()> {
        let mut pixmap = take_or_alloc(
            &mut self.bar_pixmap,
            layout.width as u32,
            layout.height as u32,
        );
        self.paint_bar(
            &mut pixmap,
            layout,
            config,
            theme,
            desktop,
            pinned_apps,
            sni_items,
            telemetry,
            clock_text,
            hover_alphas,
            launcher_open,
            visual.composited,
        );

        if let Some(p) = dump_png {
            save_pixmap_png(&pixmap, p)?;
        }

        let res = blit_to_x11_buf(conn, win, gc, visual, &pixmap, &mut self.blit_buf);
        self.bar_pixmap = Some(pixmap);
        res
    }

    /// Render the active popup into the reusable `popup_pixmap` and blit to X11.
    #[allow(clippy::too_many_arguments)]
    pub fn render_and_blit_popup<C: Connection>(
        &mut self,
        conn: &C,
        win: Window,
        gc: Gcontext,
        visual: &WindowVisual,
        view: &PopupView,
        width: u16,
        height: u16,
        apps: &[DesktopApp],
        telemetry: &TelemetrySnapshot,
        theme: &Theme,
        font_size: u16,
        opacity: f32,
    ) -> Result<()> {
        let mut pixmap = take_or_alloc(&mut self.popup_pixmap, u32::from(width), u32::from(height));
        self.paint_popup(
            &mut pixmap,
            view,
            width,
            height,
            apps,
            telemetry,
            theme,
            font_size,
            visual.composited,
            opacity,
        );
        let res = blit_to_x11_buf(conn, win, gc, visual, &pixmap, &mut self.blit_buf);
        self.popup_pixmap = Some(pixmap);
        res
    }

    /// Render the hover tooltip into the reusable `tooltip_pixmap` and blit to X11.
    #[allow(clippy::too_many_arguments)]
    pub fn render_and_blit_tooltip<C: Connection>(
        &mut self,
        conn: &C,
        win: Window,
        gc: Gcontext,
        visual: &WindowVisual,
        width: u16,
        height: u16,
        title: &str,
        subtitle: Option<&str>,
        theme: &Theme,
        font_size: u16,
        opacity: f32,
    ) -> Result<()> {
        let mut pixmap =
            take_or_alloc(&mut self.tooltip_pixmap, u32::from(width), u32::from(height));
        self.paint_tooltip(
            &mut pixmap,
            width,
            height,
            title,
            subtitle,
            theme,
            font_size,
            visual.composited,
            opacity,
        );
        let res = blit_to_x11_buf(conn, win, gc, visual, &pixmap, &mut self.blit_buf);
        self.tooltip_pixmap = Some(pixmap);
        res
    }

    /// Pure pixmap render helper (used by tests & PNG previews).
    #[allow(clippy::too_many_arguments)]
    pub fn render_bar_to_pixmap(
        &mut self,
        layout: &BarLayout,
        config: &PanelConfig,
        theme: &Theme,
        desktop: &DesktopState,
        pinned_apps: &[DesktopApp],
        sni_items: &[SniItem],
        telemetry: &TelemetrySnapshot,
        clock_text: &str,
        hover_alphas: &HashMap<HitTarget, f32>,
        launcher_open: bool,
        composited: bool,
    ) -> Pixmap {
        let mut pixmap =
            Pixmap::new(layout.width as u32, layout.height as u32).expect("valid bar dimensions");
        self.paint_bar(
            &mut pixmap,
            layout,
            config,
            theme,
            desktop,
            pinned_apps,
            sni_items,
            telemetry,
            clock_text,
            hover_alphas,
            launcher_open,
            composited,
        );
        pixmap
    }

    /// Pure popup pixmap render helper (used by tests & PNG previews).
    #[allow(clippy::too_many_arguments)]
    pub fn render_popup_to_pixmap(
        &mut self,
        view: &PopupView,
        width: u16,
        height: u16,
        apps: &[DesktopApp],
        telemetry: &TelemetrySnapshot,
        theme: &Theme,
        font_size: u16,
        composited: bool,
    ) -> Pixmap {
        let mut pixmap =
            Pixmap::new(u32::from(width), u32::from(height)).expect("valid popup dimensions");
        self.paint_popup(
            &mut pixmap,
            view,
            width,
            height,
            apps,
            telemetry,
            theme,
            font_size,
            composited,
            1.0,
        );
        pixmap
    }

    /// Pure tooltip pixmap render helper (used by tests & PNG previews).
    #[allow(clippy::too_many_arguments)]
    pub fn render_tooltip_to_pixmap(
        &mut self,
        width: u16,
        height: u16,
        title: &str,
        subtitle: Option<&str>,
        theme: &Theme,
        font_size: u16,
        composited: bool,
    ) -> Pixmap {
        let mut pixmap =
            Pixmap::new(u32::from(width), u32::from(height)).expect("valid tooltip dimensions");
        self.paint_tooltip(
            &mut pixmap,
            width,
            height,
            title,
            subtitle,
            theme,
            font_size,
            composited,
            1.0,
        );
        pixmap
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_bar(
        &mut self,
        pixmap: &mut Pixmap,
        layout: &BarLayout,
        config: &PanelConfig,
        theme: &Theme,
        desktop: &DesktopState,
        pinned_apps: &[DesktopApp],
        sni_items: &[SniItem],
        telemetry: &TelemetrySnapshot,
        clock_text: &str,
        hover_alphas: &HashMap<HitTarget, f32>,
        launcher_open: bool,
        composited: bool,
    ) {
        let bar_alpha = if composited {
            ((f32::from(config.opacity.clamp(50, 100)) / 100.0) * 255.0).round() as u8
        } else {
            255
        };

        if config.floating && composited {
            pixmap.fill(Color::TRANSPARENT);
            let full = Rect::new(0, 0, layout.width, layout.height);
            fill_round_rect(pixmap, full, 10.0, with_alpha(theme.bar_bg, bar_alpha));
            stroke_round_rect(pixmap, full, 10.0, 1.2, theme.bar_border);
        } else {
            pixmap.fill(skia_color(with_alpha(theme.bar_bg, bar_alpha)));
            if config.floating {
                stroke_round_rect(
                    pixmap,
                    Rect::new(0, 0, layout.width, layout.height),
                    8.0,
                    1.0,
                    theme.bar_border,
                );
            } else {
                let border_y = match config.position {
                    PanelPosition::Top => (layout.height - 1) as f32,
                    PanelPosition::Bottom => 0.0,
                };
                fill_rect(pixmap, 0.0, border_y, layout.width as f32, 1.0, theme.bar_border);
            }
        }

        let font_sz = f32::from(config.font_size);
        let hover_of = |t: HitTarget| hover_alphas.get(&t).copied().unwrap_or(0.0).clamp(0.0, 1.0);

        // 1. Launcher pill ("Apps") with smooth hover blend
        let l = layout.launcher;
        let l_hover = if launcher_open {
            1.0
        } else {
            hover_of(HitTarget::Launcher)
        };
        if l_hover >= 0.5 {
            fill_gradient_round_rect(pixmap, l, 7.0, theme.accent_start, theme.accent_end);
            draw_launcher_glyph(
                pixmap,
                l.x as f32 + 11.0,
                l.y as f32 + (l.h as f32 - 12.0) / 2.0,
                theme.text_on_accent,
            );
            self.draw_text(
                pixmap,
                "Apps",
                l.x + 28,
                l.y,
                l.w - 32,
                l.h,
                font_sz,
                theme.text_on_accent,
                true,
                false,
            );
        } else {
            let bg = lerp_rgba(theme.surface, theme.surface_hover, l_hover * 2.0);
            fill_round_rect(pixmap, l, 7.0, bg);
            draw_launcher_glyph(
                pixmap,
                l.x as f32 + 11.0,
                l.y as f32 + (l.h as f32 - 12.0) / 2.0,
                theme.accent_start,
            );
            self.draw_text(
                pixmap,
                "Apps",
                l.x + 28,
                l.y,
                l.w - 32,
                l.h,
                font_sz,
                theme.text_primary,
                true,
                false,
            );
        }

        // 2. Pinned quick-launch apps
        for (idx, &r) in layout.pinned.iter().enumerate() {
            let ha = hover_of(HitTarget::PinnedApp(idx));
            if ha > 0.01 {
                let bg = with_alpha(theme.surface_hover, (ha * 255.0).round() as u8);
                fill_round_rect(pixmap, r, 6.0, bg);
            }
            if let Some(app) = pinned_apps.get(idx) {
                let icon_size = (r.h - 8).clamp(14, 22);
                let ix = r.x + (r.w - icon_size) / 2;
                let iy = r.y + (r.h - icon_size) / 2;
                let drew_icon = app
                    .icon
                    .as_deref()
                    .and_then(|name| self.load_app_icon(name))
                    .is_some_and(|icon| {
                        draw_rgba_icon(pixmap, &icon, ix as f32, iy as f32, icon_size as f32);
                        true
                    });
                if !drew_icon {
                    draw_badge_letter(
                        pixmap,
                        self,
                        r,
                        &app.name,
                        theme.accent_end,
                        theme.text_on_accent,
                    );
                }
            }
        }

        // Separator before workspaces
        if let Some(first_ws) = layout.workspaces.first().map(|(_, r)| *r) {
            fill_rect(
                pixmap,
                (first_ws.x - 4) as f32,
                7.0,
                1.0,
                (layout.height - 14) as f32,
                theme.separator,
            );
        }

        // 3. Workspace switcher pills
        let summaries = desktop.workspace_summaries();
        for &(ws_idx, r) in &layout.workspaces {
            let active = ws_idx == desktop.current_workspace;
            let ha = hover_of(HitTarget::Workspace(ws_idx));
            let has_windows = summaries
                .get(ws_idx as usize)
                .is_some_and(|s| s.window_count > 0);
            if active {
                fill_gradient_round_rect(pixmap, r, 6.0, theme.accent_start, theme.accent_end);
            } else {
                fill_round_rect(pixmap, r, 6.0, lerp_rgba(theme.surface, theme.surface_hover, ha));
            }
            let label = summaries
                .get(ws_idx as usize)
                .map(|s| s.name.chars().take(2).collect::<String>())
                .unwrap_or_else(|| (ws_idx + 1).to_string());
            let txt_col = if active {
                theme.text_on_accent
            } else if has_windows {
                theme.text_primary
            } else {
                theme.text_muted
            };
            self.draw_text(
                pixmap,
                &label,
                r.x,
                r.y,
                r.w,
                r.h,
                font_sz - 1.0,
                txt_col,
                active,
                true,
            );
            if has_windows && !active {
                fill_rect(
                    pixmap,
                    (r.x + r.w / 2 - 3) as f32,
                    (r.y + r.h - 3) as f32,
                    6.0,
                    2.0,
                    theme.accent_start,
                );
            }
        }

        // 4. Center taskbar window buttons
        let win_map: HashMap<u32, &ManagedWindow> =
            desktop.windows.iter().map(|w| (w.id, w)).collect();
        for &(wid, r) in &layout.windows {
            let Some(&win) = win_map.get(&wid) else {
                continue;
            };
            let ha = hover_of(HitTarget::Window(wid));
            let bg = if win.urgent {
                theme.urgent
            } else if win.active {
                lerp_rgba(theme.surface_active, theme.surface_hover, ha * 0.45)
            } else {
                lerp_rgba(theme.surface, theme.surface_hover, ha)
            };
            fill_round_rect(pixmap, r, 6.0, bg);

            if win.active {
                let bar_y = (r.y + r.h - 3) as f32;
                let bar_r = Rect::new(r.x + 8, bar_y as i32, (r.w - 16).max(8), 2);
                fill_gradient_round_rect(pixmap, bar_r, 1.0, theme.accent_start, theme.accent_end);
            } else if ha > 0.05 {
                let bar_y = (r.y + r.h - 3) as f32;
                let bar_w = (((r.w - 28).max(6) as f32) * ha).round() as i32;
                let bx = r.x + (r.w - bar_w) / 2;
                fill_rect(
                    pixmap,
                    bx as f32,
                    bar_y,
                    bar_w as f32,
                    2.0,
                    with_alpha(theme.accent_start, (ha * 190.0).round() as u8),
                );
            }

            let mut text_x = r.x + 8;
            if config.show_window_icons {
                let icon_sz = (r.h - 10).clamp(14, 18);
                let iy = r.y + (r.h - icon_sz) / 2;
                if let Some(icon) = &win.icon {
                    draw_rgba_icon(pixmap, icon, text_x as f32, iy as f32, icon_sz as f32);
                } else {
                    draw_mini_window_icon(
                        pixmap,
                        text_x as f32,
                        iy as f32,
                        icon_sz as f32,
                        if win.active {
                            theme.accent_start
                        } else {
                            theme.text_muted
                        },
                    );
                }
                text_x += icon_sz + 7;
            }

            let txt_col = if win.urgent {
                theme.text_on_accent
            } else if win.minimized {
                theme.text_muted
            } else {
                theme.text_primary
            };
            let avail_w = (r.right() - text_x - 6).max(16);
            self.draw_text(
                pixmap,
                &win.title,
                text_x,
                r.y,
                avail_w,
                r.h,
                font_sz - 0.5,
                txt_col,
                win.active,
                false,
            );
        }

        if layout.overflow_count > 0 {
            if let Some((_, last_r)) = layout.windows.last() {
                let ov = Rect::new(last_r.right() + 6, last_r.y, 32, last_r.h);
                fill_round_rect(pixmap, ov, 6.0, theme.surface);
                self.draw_text(
                    pixmap,
                    &format!("+{}", layout.overflow_count),
                    ov.x,
                    ov.y,
                    ov.w,
                    ov.h,
                    font_sz - 1.5,
                    theme.text_muted,
                    true,
                    true,
                );
            }
        }

        // 5. Right zone widgets
        if let Some(tray_r) = layout.tray_pill {
            fill_round_rect(pixmap, tray_r, 6.0, theme.surface);
            for &(sni_idx, sr) in &layout.sni_items {
                let ha = hover_of(HitTarget::SniItem(sni_idx));
                if ha > 0.01 {
                    fill_round_rect(
                        pixmap,
                        Rect::new(sr.x + 1, sr.y + 2, sr.w - 2, sr.h - 4),
                        5.0,
                        with_alpha(theme.surface_hover, (ha * 255.0).round() as u8),
                    );
                }
                if let Some(item) = sni_items.get(sni_idx) {
                    let isz = (sr.h - 10).clamp(14, 18);
                    let ix = sr.x + (sr.w - isz) / 2;
                    let iy = sr.y + (sr.h - isz) / 2;
                    if let Some(icon) = &item.icon {
                        draw_rgba_icon(pixmap, icon, ix as f32, iy as f32, isz as f32);
                    } else {
                        draw_badge_letter(
                            pixmap,
                            self,
                            sr,
                            &item.title,
                            theme.accent_start,
                            theme.text_on_accent,
                        );
                    }
                }
            }
        }

        if let Some(r) = layout.sysmon {
            let bg = lerp_rgba(theme.surface, theme.surface_hover, hover_of(HitTarget::SysMon));
            fill_round_rect(pixmap, r, 6.0, bg);
            self.draw_sysmon(pixmap, r, telemetry, theme, font_sz - 2.0);
        }

        if let Some(r) = layout.network {
            let bg = lerp_rgba(theme.surface, theme.surface_hover, hover_of(HitTarget::Network));
            fill_round_rect(pixmap, r, 6.0, bg);
            draw_network_icon(
                pixmap,
                r,
                &telemetry.network.kind,
                telemetry.network.connected,
                theme,
            );
        }

        if let Some(r) = layout.volume {
            if let Some(vol) = telemetry.volume {
                let bg = lerp_rgba(theme.surface, theme.surface_hover, hover_of(HitTarget::Volume));
                fill_round_rect(pixmap, r, 6.0, bg);
                draw_volume_icon(
                    pixmap,
                    r.x as f32 + 8.0,
                    r.y as f32 + (r.h as f32 - 12.0) / 2.0,
                    vol.muted,
                    if vol.muted {
                        theme.danger
                    } else {
                        theme.accent_start
                    },
                );
                let label = if vol.muted {
                    "M".to_string()
                } else {
                    format!("{}%", vol.percent)
                };
                self.draw_text(
                    pixmap,
                    &label,
                    r.x + 24,
                    r.y,
                    r.w - 26,
                    r.h,
                    font_sz - 1.5,
                    if vol.muted {
                        theme.danger
                    } else {
                        theme.text_primary
                    },
                    false,
                    false,
                );
            }
        }

        if let Some(r) = layout.battery {
            if let Some(bat) = &telemetry.battery {
                let bg = lerp_rgba(theme.surface, theme.surface_hover, hover_of(HitTarget::Battery));
                fill_round_rect(pixmap, r, 6.0, bg);
                let col = if bat.charging {
                    theme.ok
                } else if bat.percent <= 20 {
                    theme.danger
                } else if bat.percent <= 40 {
                    theme.warn
                } else {
                    theme.text_primary
                };
                draw_battery_icon(
                    pixmap,
                    r.x as f32 + 7.0,
                    r.y as f32 + (r.h as f32 - 10.0) / 2.0,
                    bat.percent,
                    col,
                );
                self.draw_text(
                    pixmap,
                    &format!("{}%", bat.percent),
                    r.x + 26,
                    r.y,
                    r.w - 28,
                    r.h,
                    font_sz - 1.5,
                    col,
                    false,
                    false,
                );
            }
        }

        // Clock pill
        {
            let r = layout.clock;
            let bg = lerp_rgba(theme.surface, theme.surface_hover, hover_of(HitTarget::Clock));
            fill_round_rect(pixmap, r, 6.0, bg);
            self.draw_text(
                pixmap,
                clock_text,
                r.x + 4,
                r.y,
                r.w - 8,
                r.h,
                font_sz - 0.5,
                theme.text_primary,
                true,
                true,
            );
        }

        // Power button
        if let Some(r) = layout.power {
            let ha = hover_of(HitTarget::Power);
            let bg = lerp_rgba(theme.surface, theme.danger, ha);
            fill_round_rect(pixmap, r, 6.0, bg);
            let icon_col = lerp_rgba(theme.text_primary, [255, 255, 255, 255], ha);
            draw_power_icon(pixmap, r, icon_col);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_popup(
        &mut self,
        pixmap: &mut Pixmap,
        view: &PopupView,
        width: u16,
        height: u16,
        apps: &[DesktopApp],
        telemetry: &TelemetrySnapshot,
        theme: &Theme,
        font_size: u16,
        composited: bool,
        opacity: f32,
    ) {
        let w = i32::from(width);
        let h = i32::from(height);
        let a = if composited {
            (opacity.clamp(0.0, 1.0) * 248.0).round() as u8
        } else {
            255
        };

        if composited {
            pixmap.fill(Color::TRANSPARENT);
            fill_round_rect(pixmap, Rect::new(0, 0, w, h), 10.0, with_alpha(theme.popup_bg, a));
            stroke_round_rect(
                pixmap,
                Rect::new(0, 0, w, h),
                10.0,
                1.5,
                with_alpha(theme.popup_border, a),
            );
        } else {
            pixmap.fill(skia_color(theme.popup_bg));
            stroke_round_rect(pixmap, Rect::new(0, 0, w, h), 8.0, 1.5, theme.popup_border);
        }

        let fs = f32::from(font_size);

        match view {
            PopupView::Launcher {
                query,
                selected,
                scroll_px,
                category,
                hover_cat,
                ..
            } => {
                // Search header
                let hdr = Rect::new(12, 12, w - 24, 34);
                fill_round_rect(pixmap, hdr, 7.0, theme.surface);
                stroke_round_rect(pixmap, hdr, 7.0, 1.2, theme.accent_start);
                let prompt = if query.is_empty() {
                    "Search applications… (Tab: category, Ctrl+U: clear)"
                } else {
                    query.as_str()
                };
                let pcol = if query.is_empty() {
                    theme.text_muted
                } else {
                    theme.text_primary
                };
                self.draw_text(
                    pixmap,
                    prompt,
                    hdr.x + 12,
                    hdr.y,
                    hdr.w - 24,
                    hdr.h,
                    fs,
                    pcol,
                    false,
                    false,
                );

                // Category tabs with hover feedback
                let cats = launcher_categories();
                let mut cx = 12;
                let cy = 54;
                for (ci, &cat) in cats.iter().enumerate() {
                    let is_active = match category.as_deref() {
                        None => cat == "All",
                        Some(c) => c == cat,
                    };
                    let cw = (cat.len() as i32 * 7 + 16).max(40);
                    if cx + cw > w - 12 {
                        break;
                    }
                    let cr = Rect::new(cx, cy, cw, 24);
                    if is_active {
                        fill_gradient_round_rect(pixmap, cr, 5.0, theme.accent_start, theme.accent_end);
                    } else if *hover_cat == Some(ci) {
                        fill_round_rect(pixmap, cr, 5.0, theme.surface_hover);
                    } else {
                        fill_round_rect(pixmap, cr, 5.0, theme.surface);
                    }
                    self.draw_text(
                        pixmap,
                        cat,
                        cr.x,
                        cr.y,
                        cr.w,
                        cr.h,
                        fs - 2.0,
                        if is_active {
                            theme.text_on_accent
                        } else if *hover_cat == Some(ci) {
                            theme.text_primary
                        } else {
                            theme.text_muted
                        },
                        is_active,
                        true,
                    );
                    cx = cr.right() + 6;
                }

                // Smooth sub-pixel scrolled app list
                let filtered = filter_launcher_apps(apps, query, category.as_deref());
                let list_top = 86;
                let list_bottom = h - 28;
                let list_h = (list_bottom - list_top).max(36);
                let row_h = 36i32;

                if filtered.is_empty() {
                    self.draw_text(
                        pixmap,
                        "No matching applications",
                        16,
                        list_top + 12,
                        w - 32,
                        30,
                        fs,
                        theme.text_muted,
                        false,
                        true,
                    );
                } else {
                    let total_h = (filtered.len() as i32) * row_h;
                    let scroll_i = scroll_px.round() as i32;
                    let first_idx = (scroll_i / row_h).max(0) as usize;
                    let visible_slots = (list_h / row_h + 2) as usize;
                    let has_scrollbar = total_h > list_h;
                    let row_w = if has_scrollbar { w - 32 } else { w - 24 };

                    for (abs_idx, app) in filtered
                        .iter()
                        .enumerate()
                        .skip(first_idx)
                        .take(visible_slots)
                    {
                        let ry = list_top + (abs_idx as i32) * row_h - scroll_i;
                        if ry + row_h - 4 <= list_top || ry >= list_bottom {
                            continue;
                        }
                        let clipped_top = ry.max(list_top);
                        let clipped_bot = (ry + row_h - 4).min(list_bottom);
                        let clipped_h = clipped_bot - clipped_top;
                        if clipped_h < 12 {
                            continue;
                        }

                        let rr = Rect::new(12, clipped_top, row_w, clipped_h);
                        if abs_idx == *selected {
                            fill_round_rect(pixmap, rr, 6.0, theme.surface_active);
                            fill_rect(
                                pixmap,
                                rr.x as f32 + 2.0,
                                rr.y as f32 + 5.0,
                                3.0,
                                (rr.h - 10).max(4) as f32,
                                theme.accent_start,
                            );
                        }

                        if ry >= list_top - 4 && ry + row_h <= list_bottom + 6 {
                            let icon_r = Rect::new(12 + 10, ry + 4, 24, 24);
                            let drew = app
                                .icon
                                .as_deref()
                                .and_then(|n| self.load_app_icon(n))
                                .is_some_and(|icon| {
                                    draw_rgba_icon(
                                        pixmap,
                                        &icon,
                                        icon_r.x as f32,
                                        icon_r.y as f32,
                                        22.0,
                                    );
                                    true
                                });
                            if !drew {
                                draw_badge_letter(
                                    pixmap,
                                    self,
                                    icon_r,
                                    &app.name,
                                    theme.accent_end,
                                    theme.text_on_accent,
                                );
                            }
                            self.draw_text(
                                pixmap,
                                &app.name,
                                rr.x + 42,
                                rr.y,
                                rr.w - 132,
                                rr.h,
                                fs,
                                theme.text_primary,
                                abs_idx == *selected,
                                false,
                            );
                            self.draw_text(
                                pixmap,
                                app.primary_category(),
                                rr.right() - 84,
                                rr.y,
                                78,
                                rr.h,
                                fs - 2.0,
                                theme.text_muted,
                                false,
                                false,
                            );
                        }
                    }

                    // Crisp slim scrollbar thumb when list overflows
                    if has_scrollbar {
                        let track_x = w - 13;
                        fill_round_rect(
                            pixmap,
                            Rect::new(track_x, list_top + 2, 4, list_h - 4),
                            2.0,
                            theme.surface,
                        );
                        let thumb_h =
                            ((list_h as f32 / total_h as f32) * (list_h - 4) as f32).clamp(24.0, (list_h - 4) as f32);
                        let max_scroll = (total_h - list_h).max(1) as f32;
                        let frac = (*scroll_px / max_scroll).clamp(0.0, 1.0);
                        let thumb_y = list_top + 2 + (frac * ((list_h - 4) as f32 - thumb_h)).round() as i32;
                        fill_round_rect(
                            pixmap,
                            Rect::new(track_x, thumb_y, 4, thumb_h.round() as i32),
                            2.0,
                            theme.accent_start,
                        );
                    }
                }

                // Footer count
                self.draw_text(
                    pixmap,
                    &format!("{} apps · ↑/↓ select · Enter launch · Esc close", filtered.len()),
                    14,
                    h - 24,
                    w - 28,
                    20,
                    fs - 2.5,
                    theme.text_muted,
                    false,
                    false,
                );
            }
            PopupView::WindowMenu {
                title,
                minimized,
                maximized,
                above,
                workspace_count,
                current_desktop,
                hover_item,
                ..
            } => {
                self.draw_text(
                    pixmap,
                    title,
                    12,
                    8,
                    w - 24,
                    22,
                    fs - 1.0,
                    theme.text_muted,
                    true,
                    false,
                );
                fill_rect(pixmap, 10.0, 32.0, (w - 20) as f32, 1.0, theme.separator);

                let next_ws =
                    (((*current_desktop).max(0) as u32 + 1) % (*workspace_count).max(1)) + 1;
                let items = window_menu_labels(*minimized, *maximized, *above, next_ws);
                for (i, label) in items.iter().enumerate() {
                    let r = Rect::new(8, 38 + (i as i32) * 30, w - 16, 26);
                    let is_close = i == items.len() - 1;
                    if *hover_item == Some(i) {
                        fill_round_rect(
                            pixmap,
                            r,
                            5.0,
                            if is_close {
                                theme.danger
                            } else {
                                theme.surface_hover
                            },
                        );
                    }
                    let col = if *hover_item == Some(i) && is_close {
                        [255, 255, 255, 255]
                    } else {
                        theme.text_primary
                    };
                    self.draw_text(
                        pixmap,
                        label,
                        r.x + 10,
                        r.y,
                        r.w - 16,
                        r.h,
                        fs - 0.5,
                        col,
                        false,
                        false,
                    );
                }
            }
            PopupView::Calendar => {
                let now = Local::now();
                let header = now.format("%Y-%m  %A").to_string();
                self.draw_text(
                    pixmap,
                    &header,
                    14,
                    10,
                    w - 28,
                    24,
                    fs + 1.0,
                    theme.accent_start,
                    true,
                    true,
                );

                let weekdays = ["Mo", "Tu", "We", "Th", "Fr", "Sa", "Su"];
                let cell_w = (w - 24) / 7;
                for (i, wd) in weekdays.iter().enumerate() {
                    self.draw_text(
                        pixmap,
                        wd,
                        12 + (i as i32) * cell_w,
                        38,
                        cell_w,
                        20,
                        fs - 2.0,
                        theme.text_muted,
                        true,
                        true,
                    );
                }

                let year = now.year();
                let month = now.month();
                let today = now.day();
                if let Some(first) = NaiveDate::from_ymd_opt(year, month, 1) {
                    let offset = first.weekday().num_days_from_monday() as i32;
                    let days = days_in_month(year, month);
                    for day in 1..=days {
                        let pos = offset + (day as i32 - 1);
                        let col = pos % 7;
                        let row = pos / 7;
                        let cr = Rect::new(12 + col * cell_w, 60 + row * 24, cell_w - 2, 22);
                        if day == today {
                            fill_gradient_round_rect(
                                pixmap,
                                cr,
                                5.0,
                                theme.accent_start,
                                theme.accent_end,
                            );
                        }
                        self.draw_text(
                            pixmap,
                            &day.to_string(),
                            cr.x,
                            cr.y,
                            cr.w,
                            cr.h,
                            fs - 1.5,
                            if day == today {
                                theme.text_on_accent
                            } else {
                                theme.text_primary
                            },
                            day == today,
                            true,
                        );
                    }
                }

                fill_rect(
                    pixmap,
                    12.0,
                    (h - 46) as f32,
                    (w - 24) as f32,
                    1.0,
                    theme.separator,
                );
                let up_h = telemetry.uptime_secs / 3600;
                let up_m = (telemetry.uptime_secs % 3600) / 60;
                let foot = format!(
                    "Uptime {}h {}m · RAM {:.1}/{:.1} GiB",
                    up_h, up_m, telemetry.mem_used_gib, telemetry.mem_total_gib
                );
                self.draw_text(
                    pixmap,
                    &foot,
                    12,
                    h - 38,
                    w - 24,
                    24,
                    fs - 2.0,
                    theme.text_muted,
                    false,
                    true,
                );
            }
            PopupView::PowerMenu { hover_item } => {
                self.draw_text(
                    pixmap,
                    "Session & Panel",
                    12,
                    8,
                    w - 24,
                    22,
                    fs - 1.0,
                    theme.accent_start,
                    true,
                    false,
                );
                fill_rect(pixmap, 10.0, 32.0, (w - 20) as f32, 1.0, theme.separator);

                let items = power_menu_labels();
                for (i, label) in items.iter().enumerate() {
                    let r = Rect::new(8, 38 + (i as i32) * 30, w - 16, 26);
                    let is_danger = matches!(i, 3 | 4);
                    if *hover_item == Some(i) {
                        fill_round_rect(
                            pixmap,
                            r,
                            5.0,
                            if is_danger {
                                theme.danger
                            } else {
                                theme.surface_hover
                            },
                        );
                    }
                    let col = if *hover_item == Some(i) && is_danger {
                        [255, 255, 255, 255]
                    } else {
                        theme.text_primary
                    };
                    self.draw_text(
                        pixmap,
                        label,
                        r.x + 10,
                        r.y,
                        r.w - 16,
                        r.h,
                        fs - 0.5,
                        col,
                        false,
                        false,
                    );
                }
            }
            PopupView::BarMenu {
                position,
                theme_name,
                floating,
                hover_item,
            } => {
                self.draw_text(
                    pixmap,
                    "Smooth Panel Settings",
                    12,
                    8,
                    w - 24,
                    22,
                    fs - 1.0,
                    theme.accent_start,
                    true,
                    false,
                );
                fill_rect(pixmap, 10.0, 32.0, (w - 20) as f32, 1.0, theme.separator);

                let items = bar_menu_labels(*position, theme_name, *floating);
                for (i, label) in items.iter().enumerate() {
                    let r = Rect::new(8, 38 + (i as i32) * 30, w - 16, 26);
                    if *hover_item == Some(i) {
                        fill_round_rect(pixmap, r, 5.0, theme.surface_hover);
                    }
                    self.draw_text(
                        pixmap,
                        label,
                        r.x + 10,
                        r.y,
                        r.w - 16,
                        r.h,
                        fs - 0.5,
                        theme.text_primary,
                        false,
                        false,
                    );
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_tooltip(
        &mut self,
        pixmap: &mut Pixmap,
        width: u16,
        height: u16,
        title: &str,
        subtitle: Option<&str>,
        theme: &Theme,
        font_size: u16,
        composited: bool,
        opacity: f32,
    ) {
        let w = i32::from(width);
        let h = i32::from(height);
        let a = if composited {
            (opacity.clamp(0.0, 1.0) * 246.0).round() as u8
        } else {
            255
        };

        if composited {
            pixmap.fill(Color::TRANSPARENT);
            fill_round_rect(pixmap, Rect::new(0, 0, w, h), 8.0, with_alpha(theme.popup_bg, a));
            stroke_round_rect(
                pixmap,
                Rect::new(0, 0, w, h),
                8.0,
                1.2,
                with_alpha(theme.popup_border, a),
            );
        } else {
            pixmap.fill(skia_color(theme.popup_bg));
            stroke_round_rect(pixmap, Rect::new(0, 0, w, h), 6.0, 1.2, theme.popup_border);
        }

        // Accent bar on left edge for Smooth visual polish
        fill_gradient_round_rect(
            pixmap,
            Rect::new(4, 6, 3, (h - 12).max(6)),
            1.5,
            with_alpha(theme.accent_start, a),
            with_alpha(theme.accent_end, a),
        );

        let fs = f32::from(font_size) - 1.0;
        let title_col = with_alpha(theme.text_primary, a);
        let sub_col = with_alpha(theme.text_muted, a);

        if let Some(sub) = subtitle {
            self.draw_text(pixmap, title, 13, 4, w - 20, 20, fs, title_col, true, false);
            self.draw_text(pixmap, sub, 13, 24, w - 20, 18, fs - 1.2, sub_col, false, false);
        } else {
            self.draw_text(pixmap, title, 13, 0, w - 20, h, fs, title_col, true, false);
        }
    }

    fn draw_sysmon(
        &mut self,
        pixmap: &mut Pixmap,
        r: Rect,
        tel: &TelemetrySnapshot,
        theme: &Theme,
        font_sz: f32,
    ) {
        let cpu_str = format!("C {:.0}%", tel.cpu_percent.round());
        let mem_str = format!("M {:.0}%", tel.mem_percent.round());
        let half = r.w / 2;

        let cpu_col = usage_color(tel.cpu_percent, theme);
        let mem_col = usage_color(tel.mem_percent, theme);

        self.draw_text(
            pixmap,
            &cpu_str,
            r.x + 2,
            r.y - 2,
            half - 2,
            r.h - 4,
            font_sz,
            theme.text_primary,
            false,
            true,
        );
        self.draw_text(
            pixmap,
            &mem_str,
            r.x + half,
            r.y - 2,
            half - 2,
            r.h - 4,
            font_sz,
            theme.text_primary,
            false,
            true,
        );

        let bar_y = (r.y + r.h - 5) as f32;
        let bar_w = (half - 10).max(16) as f32;
        fill_rect(pixmap, (r.x + 6) as f32, bar_y, bar_w, 2.5, theme.bar_border);
        fill_rect(
            pixmap,
            (r.x + 6) as f32,
            bar_y,
            bar_w * (tel.cpu_percent / 100.0).clamp(0.0, 1.0),
            2.5,
            cpu_col,
        );

        fill_rect(pixmap, (r.x + half + 4) as f32, bar_y, bar_w, 2.5, theme.bar_border);
        fill_rect(
            pixmap,
            (r.x + half + 4) as f32,
            bar_y,
            bar_w * (tel.mem_percent / 100.0).clamp(0.0, 1.0),
            2.5,
            mem_col,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_text(
        &mut self,
        pixmap: &mut Pixmap,
        text: &str,
        x: i32,
        y: i32,
        max_w: i32,
        box_h: i32,
        size: f32,
        rgba: [u8; 4],
        bold: bool,
        center_x: bool,
    ) {
        if max_w <= 2 || box_h <= 2 || text.is_empty() {
            return;
        }
        // Compact SwashCache periodically so multi-week uptime never leaks glyph memory
        self.glyph_draws += 1;
        if self.glyph_draws >= SWASH_COMPACT_AFTER_DRAWS {
            self.swash_cache = SwashCache::new();
            self.glyph_draws = 0;
        }

        let line_h = (size * 1.25).ceil();
        let mut buffer = Buffer::new(&mut self.font_system, Metrics::new(size, line_h));
        buffer.set_size(&mut self.font_system, Some(max_w as f32), Some(line_h + 2.0));
        let mut attrs = Attrs::new().family(Family::SansSerif);
        if bold {
            attrs = attrs.weight(Weight::SEMIBOLD);
        }
        buffer.set_text(&mut self.font_system, text, attrs, Shaping::Advanced);
        buffer.shape_until_scroll(&mut self.font_system, false);

        let text_w = buffer.layout_runs().next().map(|r| r.line_w).unwrap_or(0.0);
        let draw_x = if center_x {
            x + ((max_w as f32 - text_w).max(0.0) / 2.0) as i32
        } else {
            x
        };
        let draw_y = y + ((box_h as f32 - line_h) / 2.0).round() as i32;

        let pw = pixmap.width() as i32;
        let ph = pixmap.height() as i32;
        let clip_right = (x + max_w).min(pw);
        let clip_bottom = (y + box_h).min(ph);
        let data = pixmap.data_mut();

        let tc = TextColor::rgba(rgba[0], rgba[1], rgba[2], rgba[3]);
        buffer.draw(&mut self.font_system, &mut self.swash_cache, tc, |gx, gy, gw, gh, col| {
            let sa = col.a() as u32;
            if sa == 0 {
                return;
            }
            let sr = col.r() as u32;
            let sg = col.g() as u32;
            let sb = col.b() as u32;
            for dy in 0..gh as i32 {
                let py = draw_y + gy + dy;
                if py < y.max(0) || py >= clip_bottom {
                    continue;
                }
                for dx in 0..gw as i32 {
                    let px = draw_x + gx + dx;
                    if px < x.max(0) || px >= clip_right {
                        continue;
                    }
                    let off = ((py * pw + px) * 4) as usize;
                    let inv = 255 - sa;
                    data[off] = ((sr * sa + u32::from(data[off]) * inv + 127) / 255) as u8;
                    data[off + 1] = ((sg * sa + u32::from(data[off + 1]) * inv + 127) / 255) as u8;
                    data[off + 2] = ((sb * sa + u32::from(data[off + 2]) * inv + 127) / 255) as u8;
                    data[off + 3] = (sa + (u32::from(data[off + 3]) * inv + 127) / 255) as u8;
                }
            }
        });
    }
}

impl Default for Renderer {
    fn default() -> Self {
        Self::new()
    }
}

fn take_or_alloc(slot: &mut Option<Pixmap>, w: u32, h: u32) -> Pixmap {
    if let Some(p) = slot.take() {
        if p.width() == w && p.height() == h {
            return p;
        }
    }
    Pixmap::new(w.max(1), h.max(1)).expect("valid pixmap dimensions")
}

#[must_use]
pub const fn launcher_categories() -> [&'static str; 6] {
    ["All", "Internet", "Development", "System", "Utilities", "Settings"]
}

#[must_use]
pub fn filter_launcher_apps<'a>(
    apps: &'a [DesktopApp],
    query: &str,
    category: Option<&str>,
) -> Vec<&'a DesktopApp> {
    let base: Vec<&DesktopApp> = desktop_entry::filter_apps(apps, query);
    match category {
        None | Some("All") => base,
        Some(cat) => base
            .into_iter()
            .filter(|a| a.primary_category() == cat)
            .collect(),
    }
}

#[must_use]
pub fn window_menu_labels(
    minimized: bool,
    maximized: bool,
    above: bool,
    next_workspace_1based: u32,
) -> [String; 7] {
    [
        "Focus / Raise".to_string(),
        if minimized {
            "Restore".to_string()
        } else {
            "Minimize".to_string()
        },
        if maximized {
            "Unmaximize".to_string()
        } else {
            "Maximize".to_string()
        },
        if above {
            "✓ Always on Top".to_string()
        } else {
            "Always on Top".to_string()
        },
        format!("Move to Workspace {next_workspace_1based}"),
        "Pin App to Taskbar".to_string(),
        "Close Window".to_string(),
    ]
}

#[must_use]
pub fn power_menu_labels() -> [&'static str; 7] {
    [
        "Lock Screen",
        "Suspend",
        "Log Out",
        "Reboot",
        "Shut Down",
        "Reload Config",
        "Quit Smooth Panel",
    ]
}

#[must_use]
pub fn bar_menu_labels(position: PanelPosition, theme_name: &str, floating: bool) -> [String; 6] {
    let next_pos = match position {
        PanelPosition::Top => "Bottom",
        PanelPosition::Bottom => "Top",
    };
    [
        format!("Move Panel to {next_pos}"),
        format!("Switch Theme ({theme_name})"),
        if floating {
            "✓ Floating Dock Style".to_string()
        } else {
            "Floating Dock Style".to_string()
        },
        "Refresh App Catalog".to_string(),
        "Reload Config".to_string(),
        "Quit Smooth Panel".to_string(),
    ]
}

/// Blit a `tiny_skia::Pixmap` to an X11 window using a reusable buffer & safe chunked strips.
/// Supports both 32-bit premultiplied BGRA (composited transparency) and 24-bit opaque BGRX.
pub fn blit_to_x11_buf<C: Connection>(
    conn: &C,
    win: Window,
    gc: Gcontext,
    visual: &WindowVisual,
    pixmap: &Pixmap,
    buf: &mut Vec<u8>,
) -> Result<()> {
    let w = pixmap.width() as usize;
    let h = pixmap.height() as usize;
    if w == 0 || h == 0 {
        return Ok(());
    }
    let row_bytes = w * 4;
    let max_chunk_bytes = 200_000usize;
    let strip_rows = (max_chunk_bytes / row_bytes).max(1);
    let needed = strip_rows.min(h) * row_bytes;
    if buf.len() < needed {
        buf.resize(needed, 0);
    }

    let src = pixmap.data();
    let preserve_alpha = visual.composited && visual.depth == 32;

    let mut y = 0usize;
    while y < h {
        let rows = (h - y).min(strip_rows);
        let slice_len = rows * row_bytes;
        let out = &mut buf[..slice_len];
        let src_start = y * row_bytes;
        for px in 0..(rows * w) {
            let si = src_start + px * 4;
            let di = px * 4;
            out[di] = src[si + 2];     // B
            out[di + 1] = src[si + 1]; // G
            out[di + 2] = src[si];     // R
            out[di + 3] = if preserve_alpha { src[si + 3] } else { 255 };
        }
        conn.put_image(
            ImageFormat::Z_PIXMAP,
            win,
            gc,
            w as u16,
            rows as u16,
            0,
            y as i16,
            0,
            visual.depth,
            out,
        )?;
        y += rows;
    }
    conn.flush()?;
    Ok(())
}

/// Write a `Pixmap` out as a PNG file (for `--dump-png` automated visual verification).
pub fn save_pixmap_png(pixmap: &Pixmap, path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    pixmap
        .save_png(path)
        .with_context(|| format!("saving PNG to {}", path.display()))
}

// ---- Color & vector drawing primitives ----

#[must_use]
fn with_alpha(mut rgba: [u8; 4], alpha: u8) -> [u8; 4] {
    rgba[3] = ((u16::from(rgba[3]) * u16::from(alpha) + 127) / 255) as u8;
    rgba
}

#[must_use]
fn lerp_rgba(a: [u8; 4], b: [u8; 4], t: f32) -> [u8; 4] {
    let t = t.clamp(0.0, 1.0);
    let mix = |x: u8, y: u8| (f32::from(x) + (f32::from(y) - f32::from(x)) * t).round() as u8;
    [mix(a[0], b[0]), mix(a[1], b[1]), mix(a[2], b[2]), mix(a[3], b[3])]
}

fn usage_color(pct: f32, theme: &Theme) -> [u8; 4] {
    if pct >= 85.0 {
        theme.danger
    } else if pct >= 65.0 {
        theme.warn
    } else {
        theme.accent_start
    }
}

fn fill_rect(pixmap: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, rgba: [u8; 4]) {
    let Some(rect) = SkRect::from_xywh(x, y, w, h) else {
        return;
    };
    let mut paint = Paint::default();
    paint.set_color(skia_color(rgba));
    paint.anti_alias = false;
    pixmap.fill_rect(rect, &paint, Transform::identity(), None);
}

fn rounded_rect_path(r: Rect, radius: f32) -> Option<SkPath> {
    let x = r.x as f32;
    let y = r.y as f32;
    let w = r.w as f32;
    let h = r.h as f32;
    let rad = radius.min(w / 2.0).min(h / 2.0);
    let mut pb = PathBuilder::new();
    pb.move_to(x + rad, y);
    pb.line_to(x + w - rad, y);
    pb.quad_to(x + w, y, x + w, y + rad);
    pb.line_to(x + w, y + h - rad);
    pb.quad_to(x + w, y + h, x + w - rad, y + h);
    pb.line_to(x + rad, y + h);
    pb.quad_to(x, y + h, x, y + h - rad);
    pb.line_to(x, y + rad);
    pb.quad_to(x, y, x + rad, y);
    pb.close();
    pb.finish()
}

fn fill_round_rect(pixmap: &mut Pixmap, r: Rect, radius: f32, rgba: [u8; 4]) {
    let Some(path) = rounded_rect_path(r, radius) else {
        return;
    };
    let mut paint = Paint::default();
    paint.set_color(skia_color(rgba));
    paint.anti_alias = true;
    pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
}

fn stroke_round_rect(pixmap: &mut Pixmap, r: Rect, radius: f32, width: f32, rgba: [u8; 4]) {
    let inset = Rect::new(r.x + 1, r.y + 1, (r.w - 2).max(1), (r.h - 2).max(1));
    let Some(path) = rounded_rect_path(inset, radius) else {
        return;
    };
    let mut paint = Paint::default();
    paint.set_color(skia_color(rgba));
    paint.anti_alias = true;
    let stroke = Stroke {
        width,
        ..Stroke::default()
    };
    pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
}

fn fill_gradient_round_rect(
    pixmap: &mut Pixmap,
    r: Rect,
    radius: f32,
    start: [u8; 4],
    end: [u8; 4],
) {
    let Some(path) = rounded_rect_path(r, radius) else {
        return;
    };
    let Some(shader) = LinearGradient::new(
        Point::from_xy(r.x as f32, r.y as f32),
        Point::from_xy(r.right() as f32, (r.y + r.h) as f32),
        vec![
            GradientStop::new(0.0, skia_color(start)),
            GradientStop::new(1.0, skia_color(end)),
        ],
        SpreadMode::Pad,
        Transform::identity(),
    ) else {
        fill_round_rect(pixmap, r, radius, start);
        return;
    };
    let paint = Paint {
        shader,
        anti_alias: true,
        ..Paint::default()
    };
    pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
}

fn draw_rgba_icon(pixmap: &mut Pixmap, icon: &RgbaIcon, x: f32, y: f32, target_size: f32) {
    let Some(src) = PixmapRef::from_bytes(&icon.premul_rgba, icon.width, icon.height) else {
        return;
    };
    let sx = target_size / icon.width as f32;
    let sy = target_size / icon.height as f32;
    let paint = PixmapPaint {
        opacity: 1.0,
        blend_mode: BlendMode::SourceOver,
        quality: FilterQuality::Bilinear,
    };
    let tf = Transform::from_scale(sx, sy).post_translate(x, y);
    pixmap.draw_pixmap(0, 0, src, &paint, tf, None);
}

fn draw_badge_letter(
    pixmap: &mut Pixmap,
    renderer: &mut Renderer,
    r: Rect,
    name: &str,
    bg: [u8; 4],
    fg: [u8; 4],
) {
    let size = (r.w.min(r.h) - 6).clamp(16, 22);
    let br = Rect::new(r.x + (r.w - size) / 2, r.y + (r.h - size) / 2, size, size);
    fill_round_rect(pixmap, br, 5.0, bg);
    let ch = name
        .chars()
        .next()
        .unwrap_or('A')
        .to_uppercase()
        .to_string();
    renderer.draw_text(pixmap, &ch, br.x, br.y, br.w, br.h, 11.5, fg, true, true);
}

fn draw_launcher_glyph(pixmap: &mut Pixmap, x: f32, y: f32, col: [u8; 4]) {
    for row in 0..2 {
        for c in 0..2 {
            let rx = (x + c as f32 * 7.0) as i32;
            let ry = (y + row as f32 * 7.0) as i32;
            fill_round_rect(pixmap, Rect::new(rx, ry, 5, 5), 1.5, col);
        }
    }
}

fn draw_mini_window_icon(pixmap: &mut Pixmap, x: f32, y: f32, sz: f32, col: [u8; 4]) {
    let r = Rect::new(x as i32, y as i32, sz as i32, sz as i32);
    stroke_round_rect(pixmap, r, 3.0, 1.4, col);
    fill_rect(pixmap, x + 2.0, y + 4.0, (sz - 4.0).max(2.0), 2.0, col);
}

fn draw_network_icon(
    pixmap: &mut Pixmap,
    r: Rect,
    kind: &NetworkKind,
    connected: bool,
    theme: &Theme,
) {
    let col = if connected { theme.ok } else { theme.danger };
    let cx = r.x as f32 + r.w as f32 / 2.0;
    let cy = r.y as f32 + r.h as f32 / 2.0;
    match kind {
        NetworkKind::Wifi | NetworkKind::Offline => {
            for i in 0..3 {
                let bh = 4.0 + i as f32 * 3.5;
                let bx = cx - 6.5 + i as f32 * 5.0;
                let by = cy + 6.0 - bh;
                let c = if connected { col } else { theme.text_muted };
                fill_rect(pixmap, bx, by, 3.0, bh, c);
            }
        }
        NetworkKind::Ethernet => {
            stroke_round_rect(
                pixmap,
                Rect::new((cx - 7.0) as i32, (cy - 6.0) as i32, 14, 11),
                2.5,
                1.5,
                col,
            );
            fill_rect(pixmap, cx - 4.0, cy - 3.0, 2.0, 3.0, col);
            fill_rect(pixmap, cx - 1.0, cy - 3.0, 2.0, 3.0, col);
            fill_rect(pixmap, cx + 2.0, cy - 3.0, 2.0, 3.0, col);
            fill_rect(pixmap, cx - 2.5, cy + 5.0, 5.0, 2.0, col);
        }
    }
}

fn draw_volume_icon(pixmap: &mut Pixmap, x: f32, y: f32, muted: bool, col: [u8; 4]) {
    let mut pb = PathBuilder::new();
    pb.move_to(x, y + 3.5);
    pb.line_to(x + 3.5, y + 3.5);
    pb.line_to(x + 7.5, y);
    pb.line_to(x + 7.5, y + 12.0);
    pb.line_to(x + 3.5, y + 8.5);
    pb.line_to(x, y + 8.5);
    pb.close();
    if let Some(path) = pb.finish() {
        let mut paint = Paint::default();
        paint.set_color(skia_color(col));
        paint.anti_alias = true;
        pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
    }
    if muted {
        let mut pb = PathBuilder::new();
        pb.move_to(x + 9.5, y + 3.0);
        pb.line_to(x + 13.5, y + 9.0);
        pb.move_to(x + 13.5, y + 3.0);
        pb.line_to(x + 9.5, y + 9.0);
        if let Some(path) = pb.finish() {
            let mut paint = Paint::default();
            paint.set_color(skia_color(col));
            paint.anti_alias = true;
            pixmap.stroke_path(
                &path,
                &paint,
                &Stroke {
                    width: 1.6,
                    ..Stroke::default()
                },
                Transform::identity(),
                None,
            );
        }
    } else {
        fill_rect(pixmap, x + 9.5, y + 4.0, 1.6, 4.0, col);
        fill_rect(pixmap, x + 12.0, y + 2.0, 1.6, 8.0, col);
    }
}

fn draw_battery_icon(pixmap: &mut Pixmap, x: f32, y: f32, percent: u8, col: [u8; 4]) {
    let body = Rect::new(x as i32, y as i32, 15, 10);
    stroke_round_rect(pixmap, body, 2.0, 1.3, col);
    fill_rect(pixmap, x + 15.0, y + 3.0, 2.0, 4.0, col);
    let inner_w = (10.0 * f32::from(percent) / 100.0).clamp(1.0, 10.0);
    fill_rect(pixmap, x + 2.5, y + 2.5, inner_w, 5.0, col);
}

fn draw_power_icon(pixmap: &mut Pixmap, r: Rect, col: [u8; 4]) {
    let cx = r.x as f32 + r.w as f32 / 2.0;
    let cy = r.y as f32 + r.h as f32 / 2.0;
    let rad = 5.5f32;
    let mut pb = PathBuilder::new();
    let steps = 20;
    let start = -0.75f32;
    let end = std::f32::consts::PI * 2.0 - 2.38;
    for i in 0..=steps {
        let a = start + (end - start) * (i as f32 / steps as f32);
        let px = cx + rad * a.cos();
        let py = cy + rad * a.sin();
        if i == 0 {
            pb.move_to(px, py);
        } else {
            pb.line_to(px, py);
        }
    }
    if let Some(path) = pb.finish() {
        let mut paint = Paint::default();
        paint.set_color(skia_color(col));
        paint.anti_alias = true;
        pixmap.stroke_path(
            &path,
            &paint,
            &Stroke {
                width: 1.7,
                ..Stroke::default()
            },
            Transform::identity(),
            None,
        );
    }
    fill_rect(pixmap, cx - 0.9, cy - 7.0, 1.8, 6.0, col);
}

fn days_in_month(year: i32, month: u32) -> u32 {
    let (ny, nm) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    let next = NaiveDate::from_ymd_opt(ny, nm, 1).expect("valid next month");
    let first = NaiveDate::from_ymd_opt(year, month, 1).expect("valid month");
    (next - first).num_days() as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ewmh::ManagedWindow;
    use crate::layout::{self, LayoutInput};
    use sp_core::telemetry::{BatteryInfo, NetworkInfo, VolumeInfo};

    #[test]
    fn renders_populated_cjk_bar_tooltip_and_popups_cleanly() {
        let cfg = PanelConfig {
            floating: true,
            ..PanelConfig::default()
        };
        let theme = Theme::smooth_dark();
        let mut desktop = DesktopState::new();
        desktop.workspace_count = 4;
        desktop.current_workspace = 1;
        desktop.workspace_names = vec!["1".into(), "2".into(), "3".into(), "4".into()];
        desktop.windows = vec![
            ManagedWindow {
                id: 0x101,
                title: "火狐浏览器 — Debian Docs".into(),
                app_class: "Firefox".into(),
                desktop: 1,
                active: true,
                minimized: false,
                maximized: false,
                above: false,
                urgent: false,
                center_x: 500,
                center_y: 400,
                icon: None,
            },
            ManagedWindow {
                id: 0x102,
                title: "终端 — smooth-panel".into(),
                app_class: "Terminal".into(),
                desktop: 1,
                active: false,
                minimized: false,
                maximized: false,
                above: false,
                urgent: false,
                center_x: 600,
                center_y: 400,
                icon: None,
            },
            ManagedWindow {
                id: 0x103,
                title: "系统设置 (最小化)".into(),
                app_class: "Settings".into(),
                desktop: 1,
                active: false,
                minimized: true,
                maximized: false,
                above: false,
                urgent: false,
                center_x: 700,
                center_y: 400,
                icon: None,
            },
        ];

        let pinned: Vec<DesktopApp> = (0..12)
            .map(|i| DesktopApp {
                id: format!("app-{i}"),
                name: match i {
                    0 => "Firefox ESR".into(),
                    1 => "Terminal".into(),
                    2 => "Files".into(),
                    _ => format!("Utility Tool {i}"),
                },
                generic_name: None,
                comment: Some("Desktop application".into()),
                exec: "true".into(),
                icon: None,
                categories: vec!["Utility".into()],
                terminal: false,
                desktop_file: std::path::PathBuf::new(),
            })
            .collect();

        let sni = vec![SniItem {
            service: ":1.50".into(),
            object_path: "/StatusNotifierItem".into(),
            title: "Clash Verge".into(),
            tooltip: "Clash Verge — Rule Mode".into(),
            icon_name: None,
            icon: None,
        }];

        let tel = TelemetrySnapshot {
            cpu_percent: 34.0,
            mem_percent: 58.0,
            mem_used_gib: 9.2,
            mem_total_gib: 16.0,
            battery: Some(BatteryInfo {
                percent: 82,
                charging: true,
            }),
            network: NetworkInfo {
                connected: true,
                kind: NetworkKind::Ethernet,
                interface: "eth0".into(),
            },
            volume: Some(VolumeInfo {
                percent: 65,
                muted: false,
            }),
            uptime_secs: 12_340,
        };

        let visible: Vec<u32> = desktop.visible_windows(false).into_iter().map(|w| w.id).collect();
        let layout = layout::compute(&LayoutInput {
            width: 1350,
            height: 36,
            config: &cfg,
            pinned_count: 2,
            workspace_count: desktop.workspace_count,
            window_ids: &visible,
            xembed_tray_count: 0,
            sni_tray_count: sni.len(),
            has_battery: true,
            has_volume: true,
            clock_text_len: 16,
        });

        let mut hovers = HashMap::new();
        hovers.insert(HitTarget::Window(0x102), 0.75);

        let mut renderer = Renderer::new();
        let bar = renderer.render_bar_to_pixmap(
            &layout,
            &cfg,
            &theme,
            &desktop,
            &pinned[..2],
            &sni,
            &tel,
            "01-01 Fri 18:30",
            &hovers,
            false,
            true,
        );
        assert_eq!(bar.width(), 1350);

        let launcher = renderer.render_popup_to_pixmap(
            &PopupView::Launcher {
                query: String::new(),
                selected: 1,
                scroll_px: 18.0,
                target_scroll_px: 18.0,
                category: None,
                hover_cat: Some(2),
            },
            440,
            404,
            &pinned,
            &tel,
            &theme,
            13,
            true,
        );
        assert_eq!(launcher.width(), 440);

        let tooltip = renderer.render_tooltip_to_pixmap(
            260,
            46,
            "火狐浏览器 — Debian Docs",
            Some("Firefox · Workspace 2"),
            &theme,
            13,
            true,
        );
        assert_eq!(tooltip.width(), 260);

        let barmenu = renderer.render_popup_to_pixmap(
            &PopupView::BarMenu {
                position: PanelPosition::Bottom,
                theme_name: "smooth-dark".into(),
                floating: true,
                hover_item: Some(1),
            },
            232,
            228,
            &pinned,
            &tel,
            &theme,
            13,
            true,
        );
        assert_eq!(barmenu.width(), 232);

        if let Ok(dir) = std::env::var("SP_DUMP_PREVIEW_DIR") {
            let p = Path::new(&dir);
            let _ = save_pixmap_png(&bar, &p.join("v02-floating-bar.png"));
            let _ = save_pixmap_png(&launcher, &p.join("v02-launcher-scroll.png"));
            let _ = save_pixmap_png(&tooltip, &p.join("v02-tooltip.png"));
            let _ = save_pixmap_png(&barmenu, &p.join("v02-barmenu.png"));
        }
    }
}
