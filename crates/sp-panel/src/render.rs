//! Pure-Rust 2D vector & CJK-capable text renderer (`tiny-skia` + `cosmic-text`).
//!
//! Draws:
//! - The main taskbar bar (Smooth teal->blue launcher, pinned apps, workspaces,
//!   EWMH windows with `_NET_WM_ICON`, CPU/RAM bars, Network, Volume, Battery,
//!   Clock, and Power button)
//! - Floating interactive popups (Application Launcher with fuzzy search,
//!   Window Right-Click Context Menu, Calendar & System Info, Power & Session Menu)
//! - Chunked X11 `put_image` blitting safe even at 4K/8K resolutions
//! - PNG export (`--dump-png`) for headless Xvfb visual verification

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result};
use chrono::{Datelike, Local, NaiveDate};
use cosmic_text::{Attrs, Buffer, Color as TextColor, Family, FontSystem, Metrics, Shaping, SwashCache, Weight};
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

use crate::ewmh::{DesktopState, ManagedWindow, RgbaIcon};
use crate::layout::{BarLayout, HitTarget, Rect};
use crate::theme::{skia_color, Theme};

/// Popup contents rendered in a floating override-redirect window.
#[derive(Debug, Clone)]
pub enum PopupView {
    Launcher {
        query: String,
        selected: usize,
        scroll: usize,
        category: Option<String>,
    },
    WindowMenu {
        window_id: u32,
        title: String,
        minimized: bool,
        maximized: bool,
        workspace_count: u32,
        current_desktop: i32,
        hover_item: Option<usize>,
    },
    Calendar,
    PowerMenu {
        hover_item: Option<usize>,
    },
}

/// Persistent font system, glyph rasterizer, and cached PNG icons.
pub struct Renderer {
    font_system: FontSystem,
    swash_cache: SwashCache,
    png_cache: HashMap<String, Option<RgbaIcon>>,
}

impl Renderer {
    #[must_use]
    pub fn new() -> Self {
        Self {
            font_system: FontSystem::new(),
            swash_cache: SwashCache::new(),
            png_cache: HashMap::new(),
        }
    }

    pub fn load_app_icon(&mut self, icon_name: &str) -> Option<&RgbaIcon> {
        if !self.png_cache.contains_key(icon_name) {
            let loaded = desktop_entry::resolve_icon_png(icon_name)
                .and_then(|p| decode_png_icon(&p));
            self.png_cache.insert(icon_name.to_string(), loaded);
        }
        self.png_cache.get(icon_name).and_then(Option::as_ref)
    }

    /// Render the main taskbar bar into a fresh `Pixmap`.
    #[allow(clippy::too_many_arguments)]
    pub fn render_bar(
        &mut self,
        layout: &BarLayout,
        config: &PanelConfig,
        theme: &Theme,
        desktop: &DesktopState,
        pinned_apps: &[DesktopApp],
        telemetry: &TelemetrySnapshot,
        clock_text: &str,
        hovered: Option<HitTarget>,
        launcher_open: bool,
    ) -> Pixmap {
        let mut pixmap = Pixmap::new(layout.width as u32, layout.height as u32)
            .expect("valid panel dimensions");
        pixmap.fill(skia_color(theme.bar_bg));

        // Hairline border on the edge facing the desktop
        let border_y = match config.position {
            PanelPosition::Top => (layout.height - 1) as f32,
            PanelPosition::Bottom => 0.0,
        };
        fill_rect(
            &mut pixmap,
            0.0,
            border_y,
            layout.width as f32,
            1.0,
            theme.bar_border,
        );

        let font_sz = f32::from(config.font_size);

        // 1. Launcher pill ("Apps" with Smooth teal->blue gradient accent)
        let l = layout.launcher;
        if launcher_open || hovered == Some(HitTarget::Launcher) {
            fill_gradient_round_rect(&mut pixmap, l, 7.0, theme.accent_start, theme.accent_end);
            draw_launcher_glyph(&mut pixmap, l.x as f32 + 11.0, l.y as f32 + (l.h as f32 - 12.0) / 2.0, theme.text_on_accent);
            self.draw_text(
                &mut pixmap,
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
            fill_round_rect(&mut pixmap, l, 7.0, theme.surface);
            draw_launcher_glyph(&mut pixmap, l.x as f32 + 11.0, l.y as f32 + (l.h as f32 - 12.0) / 2.0, theme.accent_start);
            self.draw_text(
                &mut pixmap,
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
            let is_hover = hovered == Some(HitTarget::PinnedApp(idx));
            if is_hover {
                fill_round_rect(&mut pixmap, r, 6.0, theme.surface_hover);
            }
            if let Some(app) = pinned_apps.get(idx) {
                let icon_size = (r.h - 8).clamp(14, 22);
                let ix = r.x + (r.w - icon_size) / 2;
                let iy = r.y + (r.h - icon_size) / 2;
                let drew_icon = app
                    .icon
                    .as_deref()
                    .and_then(|name| self.load_app_icon(name).cloned())
                    .is_some_and(|icon| {
                        draw_rgba_icon(&mut pixmap, &icon, ix as f32, iy as f32, icon_size as f32);
                        true
                    });
                if !drew_icon {
                    draw_badge_letter(
                        &mut pixmap,
                        self,
                        r,
                        &app.name,
                        theme.accent_end,
                        theme.text_on_accent,
                    );
                }
            }
        }

        // Separator before workspaces / windows
        if let Some(first_ws) = layout.workspaces.first().map(|(_, r)| *r) {
            fill_rect(
                &mut pixmap,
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
            let is_hover = hovered == Some(HitTarget::Workspace(ws_idx));
            let has_windows = summaries
                .get(ws_idx as usize)
                .is_some_and(|s| s.window_count > 0);
            if active {
                fill_gradient_round_rect(&mut pixmap, r, 6.0, theme.accent_start, theme.accent_end);
            } else if is_hover {
                fill_round_rect(&mut pixmap, r, 6.0, theme.surface_hover);
            } else {
                fill_round_rect(&mut pixmap, r, 6.0, theme.surface);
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
            self.draw_text(&mut pixmap, &label, r.x, r.y, r.w, r.h, font_sz - 1.0, txt_col, active, true);
            if has_windows && !active {
                fill_rect(
                    &mut pixmap,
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
            let is_hover = hovered == Some(HitTarget::Window(wid));
            let bg = if win.urgent {
                theme.urgent
            } else if win.active {
                theme.surface_active
            } else if is_hover {
                theme.surface_hover
            } else {
                theme.surface
            };
            fill_round_rect(&mut pixmap, r, 6.0, bg);

            // Active accent underline (bottom or top edge of button)
            if win.active {
                let bar_y = (r.y + r.h - 3) as f32;
                let bar_r = Rect::new(r.x + 8, bar_y as i32, (r.w - 16).max(8), 2);
                fill_gradient_round_rect(&mut pixmap, bar_r, 1.0, theme.accent_start, theme.accent_end);
            }

            let mut text_x = r.x + 8;
            if config.show_window_icons {
                let icon_sz = (r.h - 10).clamp(14, 18);
                let iy = r.y + (r.h - icon_sz) / 2;
                if let Some(icon) = &win.icon {
                    draw_rgba_icon(&mut pixmap, icon, text_x as f32, iy as f32, icon_sz as f32);
                } else {
                    draw_mini_window_icon(&mut pixmap, text_x as f32, iy as f32, icon_sz as f32, if win.active { theme.accent_start } else { theme.text_muted });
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
                &mut pixmap,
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
                fill_round_rect(&mut pixmap, ov, 6.0, theme.surface);
                self.draw_text(
                    &mut pixmap,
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
        if let Some(tray_r) = layout.tray_area {
            fill_round_rect(&mut pixmap, tray_r, 6.0, theme.surface);
        }

        if let Some(r) = layout.sysmon {
            let bg = if hovered == Some(HitTarget::SysMon) {
                theme.surface_hover
            } else {
                theme.surface
            };
            fill_round_rect(&mut pixmap, r, 6.0, bg);
            self.draw_sysmon(&mut pixmap, r, telemetry, theme, font_sz - 2.0);
        }

        if let Some(r) = layout.network {
            let bg = if hovered == Some(HitTarget::Network) {
                theme.surface_hover
            } else {
                theme.surface
            };
            fill_round_rect(&mut pixmap, r, 6.0, bg);
            draw_network_icon(&mut pixmap, r, &telemetry.network.kind, telemetry.network.connected, theme);
        }

        if let Some(r) = layout.volume {
            if let Some(vol) = telemetry.volume {
                let bg = if hovered == Some(HitTarget::Volume) {
                    theme.surface_hover
                } else {
                    theme.surface
                };
                fill_round_rect(&mut pixmap, r, 6.0, bg);
                draw_volume_icon(
                    &mut pixmap,
                    r.x as f32 + 8.0,
                    r.y as f32 + (r.h as f32 - 12.0) / 2.0,
                    vol.muted,
                    if vol.muted { theme.danger } else { theme.accent_start },
                );
                let label = if vol.muted {
                    "M".to_string()
                } else {
                    format!("{}%", vol.percent)
                };
                self.draw_text(
                    &mut pixmap,
                    &label,
                    r.x + 24,
                    r.y,
                    r.w - 26,
                    r.h,
                    font_sz - 1.5,
                    if vol.muted { theme.danger } else { theme.text_primary },
                    false,
                    false,
                );
            }
        }

        if let Some(r) = layout.battery {
            if let Some(bat) = &telemetry.battery {
                let bg = if hovered == Some(HitTarget::Battery) {
                    theme.surface_hover
                } else {
                    theme.surface
                };
                fill_round_rect(&mut pixmap, r, 6.0, bg);
                let col = if bat.charging {
                    theme.ok
                } else if bat.percent <= 20 {
                    theme.danger
                } else if bat.percent <= 40 {
                    theme.warn
                } else {
                    theme.text_primary
                };
                draw_battery_icon(&mut pixmap, r.x as f32 + 7.0, r.y as f32 + (r.h as f32 - 10.0) / 2.0, bat.percent, col);
                self.draw_text(
                    &mut pixmap,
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
            let bg = if hovered == Some(HitTarget::Clock) {
                theme.surface_hover
            } else {
                theme.surface
            };
            fill_round_rect(&mut pixmap, r, 6.0, bg);
            self.draw_text(
                &mut pixmap,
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
            let bg = if hovered == Some(HitTarget::Power) {
                theme.danger
            } else {
                theme.surface
            };
            fill_round_rect(&mut pixmap, r, 6.0, bg);
            let icon_col = if hovered == Some(HitTarget::Power) {
                [255, 255, 255, 255]
            } else {
                theme.text_primary
            };
            draw_power_icon(&mut pixmap, r, icon_col);
        }

        pixmap
    }

    /// Render the currently open floating popup into a `Pixmap`.
    #[allow(clippy::too_many_arguments)]
    pub fn render_popup(
        &mut self,
        view: &PopupView,
        width: u16,
        height: u16,
        apps: &[DesktopApp],
        telemetry: &TelemetrySnapshot,
        theme: &Theme,
        font_size: u16,
    ) -> Pixmap {
        let w = i32::from(width);
        let h = i32::from(height);
        let mut pixmap = Pixmap::new(u32::from(width), u32::from(height))
            .expect("valid popup dimensions");
        pixmap.fill(skia_color(theme.popup_bg));
        stroke_round_rect(
            &mut pixmap,
            Rect::new(0, 0, w, h),
            10.0,
            1.5,
            theme.popup_border,
        );

        let fs = f32::from(font_size);

        match view {
            PopupView::Launcher {
                query,
                selected,
                scroll,
                category,
            } => {
                // Header gradient bar
                let hdr = Rect::new(12, 12, w - 24, 34);
                fill_round_rect(&mut pixmap, hdr, 7.0, theme.surface);
                stroke_round_rect(&mut pixmap, hdr, 7.0, 1.0, theme.accent_start);
                let prompt = if query.is_empty() {
                    "Search applications… (type to filter, Enter to launch)"
                } else {
                    query.as_str()
                };
                let pcol = if query.is_empty() {
                    theme.text_muted
                } else {
                    theme.text_primary
                };
                self.draw_text(
                    &mut pixmap,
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

                // Category tabs
                let cats = ["All", "Internet", "Development", "System", "Utilities", "Settings"];
                let mut cx = 12;
                let cy = 54;
                for cat in cats {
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
                        fill_gradient_round_rect(&mut pixmap, cr, 5.0, theme.accent_start, theme.accent_end);
                    } else {
                        fill_round_rect(&mut pixmap, cr, 5.0, theme.surface);
                    }
                    self.draw_text(
                        &mut pixmap,
                        cat,
                        cr.x,
                        cr.y,
                        cr.w,
                        cr.h,
                        fs - 2.0,
                        if is_active { theme.text_on_accent } else { theme.text_muted },
                        is_active,
                        true,
                    );
                    cx = cr.right() + 6;
                }

                // Filtered app list
                let filtered = filter_launcher_apps(apps, query, category.as_deref());
                let list_top = 86;
                let row_h = 36;
                let max_rows = ((h - list_top - 28) / row_h).max(1) as usize;

                if filtered.is_empty() {
                    self.draw_text(
                        &mut pixmap,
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
                    for (slot, app) in filtered.iter().skip(*scroll).take(max_rows).enumerate() {
                        let abs_idx = *scroll + slot;
                        let ry = list_top + (slot as i32) * row_h;
                        let rr = Rect::new(12, ry, w - 24, row_h - 4);
                        if abs_idx == *selected {
                            fill_round_rect(&mut pixmap, rr, 6.0, theme.surface_active);
                            fill_rect(&mut pixmap, rr.x as f32 + 2.0, rr.y as f32 + 6.0, 3.0, (rr.h - 12) as f32, theme.accent_start);
                        }
                        let icon_r = Rect::new(rr.x + 10, rr.y + 4, 24, 24);
                        let drew = app
                            .icon
                            .as_deref()
                            .and_then(|n| self.load_app_icon(n).cloned())
                            .is_some_and(|icon| {
                                draw_rgba_icon(&mut pixmap, &icon, icon_r.x as f32, icon_r.y as f32, 22.0);
                                true
                            });
                        if !drew {
                            draw_badge_letter(
                                &mut pixmap,
                                self,
                                icon_r,
                                &app.name,
                                theme.accent_end,
                                theme.text_on_accent,
                            );
                        }
                        self.draw_text(
                            &mut pixmap,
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
                            &mut pixmap,
                            app.primary_category(),
                            rr.right() - 88,
                            rr.y,
                            80,
                            rr.h,
                            fs - 2.0,
                            theme.text_muted,
                            false,
                            false,
                        );
                    }
                }

                // Footer count
                self.draw_text(
                    &mut pixmap,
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
                hover_item,
                ..
            } => {
                self.draw_text(
                    &mut pixmap,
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
                fill_rect(&mut pixmap, 10.0, 32.0, (w - 20) as f32, 1.0, theme.separator);

                let items = window_menu_labels(*minimized, *maximized);
                for (i, label) in items.iter().enumerate() {
                    let r = Rect::new(8, 38 + (i as i32) * 30, w - 16, 26);
                    if *hover_item == Some(i) {
                        let bg = if i == items.len() - 1 {
                            theme.danger
                        } else {
                            theme.surface_hover
                        };
                        fill_round_rect(&mut pixmap, r, 5.0, bg);
                    }
                    let col = if *hover_item == Some(i) && i == items.len() - 1 {
                        [255, 255, 255, 255]
                    } else {
                        theme.text_primary
                    };
                    self.draw_text(&mut pixmap, label, r.x + 10, r.y, r.w - 16, r.h, fs - 0.5, col, false, false);
                }
            }
            PopupView::Calendar => {
                let now = Local::now();
                let header = now.format("%Y-%m  %A").to_string();
                self.draw_text(&mut pixmap, &header, 14, 10, w - 28, 24, fs + 1.0, theme.accent_start, true, true);

                let weekdays = ["Mo", "Tu", "We", "Th", "Fr", "Sa", "Su"];
                let cell_w = (w - 24) / 7;
                for (i, wd) in weekdays.iter().enumerate() {
                    self.draw_text(
                        &mut pixmap,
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
                            fill_gradient_round_rect(&mut pixmap, cr, 5.0, theme.accent_start, theme.accent_end);
                        }
                        self.draw_text(
                            &mut pixmap,
                            &day.to_string(),
                            cr.x,
                            cr.y,
                            cr.w,
                            cr.h,
                            fs - 1.5,
                            if day == today { theme.text_on_accent } else { theme.text_primary },
                            day == today,
                            true,
                        );
                    }
                }

                fill_rect(&mut pixmap, 12.0, (h - 46) as f32, (w - 24) as f32, 1.0, theme.separator);
                let up_h = telemetry.uptime_secs / 3600;
                let up_m = (telemetry.uptime_secs % 3600) / 60;
                let foot = format!(
                    "Uptime {}h {}m · RAM {:.1}/{:.1} GiB",
                    up_h, up_m, telemetry.mem_used_gib, telemetry.mem_total_gib
                );
                self.draw_text(&mut pixmap, &foot, 12, h - 38, w - 24, 24, fs - 2.0, theme.text_muted, false, true);
            }
            PopupView::PowerMenu { hover_item } => {
                self.draw_text(&mut pixmap, "Session & Panel", 12, 8, w - 24, 22, fs - 1.0, theme.accent_start, true, false);
                fill_rect(&mut pixmap, 10.0, 32.0, (w - 20) as f32, 1.0, theme.separator);

                let items = power_menu_labels();
                for (i, label) in items.iter().enumerate() {
                    let r = Rect::new(8, 38 + (i as i32) * 30, w - 16, 26);
                    let is_danger = matches!(i, 3 | 4);
                    if *hover_item == Some(i) {
                        fill_round_rect(
                            &mut pixmap,
                            r,
                            5.0,
                            if is_danger { theme.danger } else { theme.surface_hover },
                        );
                    }
                    let col = if *hover_item == Some(i) && is_danger {
                        [255, 255, 255, 255]
                    } else {
                        theme.text_primary
                    };
                    self.draw_text(&mut pixmap, label, r.x + 10, r.y, r.w - 16, r.h, fs - 0.5, col, false, false);
                }
            }
        }

        pixmap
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

        self.draw_text(pixmap, &cpu_str, r.x + 2, r.y - 2, half - 2, r.h - 4, font_sz, theme.text_primary, false, true);
        self.draw_text(pixmap, &mem_str, r.x + half, r.y - 2, half - 2, r.h - 4, font_sz, theme.text_primary, false, true);

        // Symmetrical mini progress bars under CPU & RAM labels
        let bar_y = (r.y + r.h - 5) as f32;
        let bar_w = (half - 10).max(16) as f32;
        fill_rect(pixmap, (r.x + 6) as f32, bar_y, bar_w, 2.5, theme.bar_border);
        fill_rect(pixmap, (r.x + 6) as f32, bar_y, bar_w * (tel.cpu_percent / 100.0).clamp(0.0, 1.0), 2.5, cpu_col);

        fill_rect(pixmap, (r.x + half + 4) as f32, bar_y, bar_w, 2.5, theme.bar_border);
        fill_rect(pixmap, (r.x + half + 4) as f32, bar_y, bar_w * (tel.mem_percent / 100.0).clamp(0.0, 1.0), 2.5, mem_col);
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
        let line_h = (size * 1.25).ceil();
        let mut buffer = Buffer::new(&mut self.font_system, Metrics::new(size, line_h));
        buffer.set_size(&mut self.font_system, Some(max_w as f32), Some(line_h + 2.0));
        let mut attrs = Attrs::new().family(Family::SansSerif);
        if bold {
            attrs = attrs.weight(Weight::SEMIBOLD);
        }
        buffer.set_text(&mut self.font_system, text, attrs, Shaping::Advanced);
        buffer.shape_until_scroll(&mut self.font_system, false);

        let text_w = buffer
            .layout_runs()
            .next()
            .map(|r| r.line_w)
            .unwrap_or(0.0);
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
pub fn window_menu_labels(minimized: bool, maximized: bool) -> [&'static str; 5] {
    [
        "Focus / Raise",
        if minimized { "Restore" } else { "Minimize" },
        if maximized { "Unmaximize" } else { "Maximize" },
        "Move to Next Workspace",
        "Close Window",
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

/// Blit a `tiny_skia::Pixmap` to an X11 window using safe chunked ZPixmap strips
/// so we never exceed X11's max-request-length even on ultra-wide 4K/8K monitors.
pub fn blit_to_x11<C: Connection>(
    conn: &C,
    win: Window,
    gc: Gcontext,
    depth: u8,
    pixmap: &Pixmap,
) -> Result<()> {
    let w = pixmap.width() as usize;
    let h = pixmap.height() as usize;
    if w == 0 || h == 0 {
        return Ok(());
    }
    let row_bytes = w * 4;
    let max_chunk_bytes = 200_000usize;
    let strip_rows = (max_chunk_bytes / row_bytes).max(1);
    let src = pixmap.data();
    let mut bgrx = vec![0u8; strip_rows.min(h) * row_bytes];

    let mut y = 0usize;
    while y < h {
        let rows = (h - y).min(strip_rows);
        let slice_len = rows * row_bytes;
        let out = &mut bgrx[..slice_len];
        let src_start = y * row_bytes;
        for px in 0..(rows * w) {
            let si = src_start + px * 4;
            let di = px * 4;
            out[di] = src[si + 2];     // B
            out[di + 1] = src[si + 1]; // G
            out[di + 2] = src[si];     // R
            out[di + 3] = 255;         // X / opaque A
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
            depth,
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

// ---- Vector drawing primitives ----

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
    // 2x2 rounded app grid icon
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
            // 3 ascending signal bars
            for i in 0..3 {
                let bh = 4.0 + i as f32 * 3.5;
                let bx = cx - 6.5 + i as f32 * 5.0;
                let by = cy + 6.0 - bh;
                let c = if connected { col } else { theme.text_muted };
                fill_rect(pixmap, bx, by, 3.0, bh, c);
            }
        }
        NetworkKind::Ethernet => {
            // Crisp outlined RJ-45 ethernet port icon with link indicator dot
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
    // Speaker cone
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
    // Broken circle arc from ~-55 deg to ~235 deg (leaving top gap for power stem)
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

fn decode_png_icon(path: &Path) -> Option<RgbaIcon> {
    let file = std::fs::File::open(path).ok()?;
    let mut decoder = png::Decoder::new(file);
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    let bytes = &buf[..info.buffer_size()];
    let w = info.width;
    let h = info.height;
    let mut premul_rgba = Vec::with_capacity((w * h * 4) as usize);

    match info.color_type {
        png::ColorType::Rgba => {
            for px in bytes.as_chunks::<4>().0 {
                let a = u16::from(px[3]);
                premul_rgba.push(((u16::from(px[0]) * a + 127) / 255) as u8);
                premul_rgba.push(((u16::from(px[1]) * a + 127) / 255) as u8);
                premul_rgba.push(((u16::from(px[2]) * a + 127) / 255) as u8);
                premul_rgba.push(px[3]);
            }
        }
        png::ColorType::Rgb => {
            for px in bytes.as_chunks::<3>().0 {
                premul_rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
        }
        png::ColorType::GrayscaleAlpha => {
            for px in bytes.as_chunks::<2>().0 {
                let a = u16::from(px[1]);
                let v = ((u16::from(px[0]) * a + 127) / 255) as u8;
                premul_rgba.extend_from_slice(&[v, v, v, px[1]]);
            }
        }
        png::ColorType::Grayscale => {
            for &g in bytes {
                premul_rgba.extend_from_slice(&[g, g, g, 255]);
            }
        }
        _ => return None,
    }

    let _ = Color::TRANSPARENT;
    Some(RgbaIcon {
        width: w,
        height: h,
        premul_rgba,
    })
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
    fn renders_populated_cjk_bar_and_popups_cleanly() {
        let cfg = PanelConfig::default();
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
                urgent: false,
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
                urgent: false,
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
                urgent: false,
                icon: None,
            },
        ];

        let pinned = vec![
            DesktopApp {
                id: "firefox-esr".into(),
                name: "Firefox".into(),
                generic_name: None,
                comment: None,
                exec: "firefox-esr".into(),
                icon: None,
                categories: vec!["Network".into()],
                terminal: false,
                desktop_file: std::path::PathBuf::new(),
            },
            DesktopApp {
                id: "org.gnome.Terminal".into(),
                name: "Terminal".into(),
                generic_name: None,
                comment: None,
                exec: "gnome-terminal".into(),
                icon: None,
                categories: vec!["System".into()],
                terminal: false,
                desktop_file: std::path::PathBuf::new(),
            },
        ];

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
            width: 1366,
            height: 36,
            config: &cfg,
            pinned_count: pinned.len(),
            workspace_count: desktop.workspace_count,
            window_ids: &visible,
            tray_count: 0,
            has_battery: true,
            has_volume: true,
            clock_text_len: 16,
        });

        let mut renderer = Renderer::new();
        let bar = renderer.render_bar(
            &layout,
            &cfg,
            &theme,
            &desktop,
            &pinned,
            &tel,
            "01-01 Fri 15:45",
            Some(HitTarget::Window(0x102)),
            false,
        );
        assert_eq!(bar.width(), 1366);
        assert_eq!(bar.height(), 36);

        let launcher = renderer.render_popup(
            &PopupView::Launcher {
                query: "fire".into(),
                selected: 0,
                scroll: 0,
                category: None,
            },
            440,
            404,
            &pinned,
            &tel,
            &theme,
            13,
        );
        assert_eq!(launcher.width(), 440);

        let cal = renderer.render_popup(&PopupView::Calendar, 256, 260, &pinned, &tel, &theme, 13);
        assert_eq!(cal.width(), 256);

        if let Ok(dir) = std::env::var("SP_DUMP_PREVIEW_DIR") {
            let p = Path::new(&dir);
            let _ = save_pixmap_png(&bar, &p.join("preview-bar-populated.png"));
            let _ = save_pixmap_png(&launcher, &p.join("preview-launcher.png"));
            let _ = save_pixmap_png(&cal, &p.join("preview-calendar.png"));
        }
    }
}
