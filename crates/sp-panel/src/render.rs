//! Pure-Rust 2D vector & CJK-capable text renderer (`tiny-skia` + `cosmic-text`).
//!
//! v0.3.0 memory, speed & visual engineering:
//! - Selective on-demand font loader (`FontSystem::new_with_locale_and_db`) avoids
//!   scanning hundreds of system fonts (cuts baseline RSS by 8–20 MB on Debian).
//! - Bounded LRU `TextShapeCache` (256 entries) eliminates ~80% of HarfBuzz shaping
//!   CPU during 60/120/144Hz hover, slide, and smooth-scroll animations.
//! - Zero-socket-copy MIT-SHM 1.2 (`ShmBlitter`) + dirty sub-rectangle partial blit.
//! - Automatic release of `popup_pixmap` & `tooltip_pixmap` when closed/idle.
//! - Composited multi-layer soft drop shadows + 1px specular glass top highlights.
//! - HiDPI fractional scaling (`scale: f32`), custom `panel.radius`, `indicator_style`
//!   (`underline | pill | dot`), gliding workspace pill, breathing urgent glow,
//!   smart `.desktop` window icon fallback, Pinyin Launcher search, Lunar Calendar,
//!   Volume Slider popup, SysMon Sparkline + Top-5 Processes popup, and Network popup.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use chrono::{Datelike, Local, NaiveDate};
use cosmic_text::{
    fontdb, Attrs, Buffer, Color as TextColor, Family, FontSystem, Metrics, Shaping, SwashCache,
    Weight,
};
use sp_core::desktop_entry::{self, DesktopApp};
use sp_core::lunar;
use sp_core::pinyin;
use sp_core::settings::{AutoHideMode, IndicatorStyle, PanelConfig, PanelPosition};
use sp_core::telemetry::{NetworkKind, TelemetrySnapshot};
use sp_core::widgets::CustomWidgetState;
use tiny_skia::{
    BlendMode, Color, FillRule, FilterQuality, GradientStop, LinearGradient, Paint,
    Path as SkPath, PathBuilder, Pixmap, PixmapPaint, PixmapRef, Point, Rect as SkRect,
    SpreadMode, Stroke, Transform,
};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{Gcontext, Window};

use crate::ewmh::{DesktopState, ManagedWindow};
use crate::icon_cache::{IconLruCache, RgbaIcon};
use crate::layout::{BarLayout, HitTarget, Rect};
use crate::shm_blit::ShmBlitter;
use crate::sni::SniItem;
use crate::theme::{skia_color, Theme};
use crate::visual::WindowVisual;

const ICON_CACHE_CAPACITY: usize = 128;
const TEXT_CACHE_CAPACITY: usize = 256;
const SWASH_COMPACT_AFTER_DRAWS: u64 = 4096;

/// Outer transparent margin reserved around composited popups/tooltips for soft drop shadows.
pub const POPUP_SHADOW_PAD: i32 = 8;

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
        /// Cached filtered indices into `apps` (avoids re-filtering at 60/144fps during scroll!).
        cached_indices: Vec<usize>,
        cache_query: String,
        cache_category: Option<String>,
        cache_app_len: usize,
        cache_valid: bool,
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
    Calendar {
        year: i32,
        month: u32,
        /// `-1` = prev month, `0` = today, `1` = next month
        hover_nav: Option<i8>,
    },
    VolumePopup {
        dragging: bool,
        hover_sink: Option<usize>,
        hover_mute: bool,
    },
    SysMonPopup,
    NetworkPopup,
    PowerMenu {
        hover_item: Option<usize>,
    },
    BarMenu {
        position: PanelPosition,
        theme_name: String,
        floating: bool,
        autohide: AutoHideMode,
        indicator_style: IndicatorStyle,
        height: u16,
        hover_item: Option<usize>,
    },
}

impl PopupView {
    /// Create a fresh Launcher view.
    #[must_use]
    pub fn new_launcher() -> Self {
        Self::Launcher {
            query: String::new(),
            selected: 0,
            scroll_px: 0.0,
            target_scroll_px: 0.0,
            category: None,
            hover_cat: None,
            cached_indices: Vec::new(),
            cache_query: String::new(),
            cache_category: None,
            cache_app_len: 0,
            cache_valid: false,
        }
    }

    /// Create a Calendar view initialized to the current local month.
    #[must_use]
    pub fn new_calendar() -> Self {
        let now = Local::now();
        Self::Calendar {
            year: now.year(),
            month: now.month(),
            hover_nav: None,
        }
    }

    /// Ensure cached Launcher indices are up-to-date (recomputes ONLY when query/category/apps changed).
    pub fn ensure_launcher_cache(&mut self, apps: &[DesktopApp]) {
        if let Self::Launcher {
            query,
            category,
            cached_indices,
            cache_query,
            cache_category,
            cache_app_len,
            cache_valid,
            ..
        } = self
        {
            if !*cache_valid
                || *cache_query != *query
                || *cache_category != *category
                || *cache_app_len != apps.len()
            {
                *cached_indices = filter_launcher_indices(apps, query, category.as_deref());
                cache_query.clone_from(query);
                cache_category.clone_from(category);
                *cache_app_len = apps.len();
                *cache_valid = true;
            }
        }
    }
}

/// Extra per-frame animation inputs passed to the bar renderer.
#[derive(Debug, Default, Clone, Copy)]
pub struct BarAnimState {
    /// Animated gliding active workspace pill `(x, w)` in bar coordinates.
    pub ws_pill: Option<(f32, f32)>,
    /// Monotonic animation time in seconds (drives breathing urgent glow).
    pub time_secs: f32,
    /// Target currently being dragged to reorder.
    pub drag_target: Option<HitTarget>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct TextCacheKey {
    text: String,
    size_tenths: u16,
    bold: bool,
    max_w: i32,
}

struct CachedText {
    buffer: Buffer,
    text_w: f32,
    line_h: f32,
}

struct TextShapeCache {
    map: HashMap<TextCacheKey, CachedText>,
    order: VecDeque<TextCacheKey>,
    capacity: usize,
}

impl TextShapeCache {
    fn new(capacity: usize) -> Self {
        Self {
            map: HashMap::with_capacity(capacity),
            order: VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
    }

    fn get_or_shape(
        &mut self,
        font_system: &mut FontSystem,
        family: &str,
        text: &str,
        size: f32,
        bold: bool,
        max_w: i32,
    ) -> &CachedText {
        let key = TextCacheKey {
            text: text.to_string(),
            size_tenths: (size * 10.0).round().clamp(10.0, 600.0) as u16,
            bold,
            max_w,
        };
        if !self.map.contains_key(&key) {
            if self.map.len() >= self.capacity {
                if let Some(oldest) = self.order.pop_front() {
                    self.map.remove(&oldest);
                }
            }
            let line_h = (size * 1.25).ceil();
            let mut buffer = Buffer::new(font_system, Metrics::new(size, line_h));
            buffer.set_size(font_system, Some(max_w as f32), Some(line_h + 2.0));
            let mut attrs = if family.is_empty() {
                Attrs::new().family(Family::SansSerif)
            } else {
                Attrs::new().family(Family::Name(family))
            };
            if bold {
                attrs = attrs.weight(Weight::SEMIBOLD);
            }
            buffer.set_text(font_system, text, attrs, Shaping::Advanced);
            buffer.shape_until_scroll(font_system, false);
            let text_w = buffer.layout_runs().next().map(|r| r.line_w).unwrap_or(0.0);
            self.order.push_back(key.clone());
            self.map.insert(
                key.clone(),
                CachedText {
                    buffer,
                    text_w,
                    line_h,
                },
            );
        }
        self.map.get(&key).expect("just inserted")
    }
}

/// Persistent selective font system, bounded glyph/text/icon caches, and reusable SHM blitter.
pub struct Renderer {
    font_system: FontSystem,
    font_family: String,
    swash_cache: SwashCache,
    text_cache: TextShapeCache,
    glyph_draws: u64,
    icon_cache: IconLruCache,
    bar_pixmap: Option<Pixmap>,
    popup_pixmap: Option<Pixmap>,
    tooltip_pixmap: Option<Pixmap>,
    blitter: ShmBlitter,
}

impl Renderer {
    #[must_use]
    pub fn new() -> Self {
        Self::with_font_family("")
    }

    #[must_use]
    pub fn with_font_family(font_family: &str) -> Self {
        let trimmed = font_family.trim().to_string();
        Self {
            font_system: build_selective_font_system(&trimmed),
            font_family: trimmed,
            swash_cache: SwashCache::new(),
            text_cache: TextShapeCache::new(TEXT_CACHE_CAPACITY),
            glyph_draws: 0,
            icon_cache: IconLruCache::new(ICON_CACHE_CAPACITY),
            bar_pixmap: None,
            popup_pixmap: None,
            tooltip_pixmap: None,
            blitter: ShmBlitter::new(),
        }
    }

    /// Update custom UI font family on live config hot-reload (no-op if unchanged).
    pub fn set_font_family(&mut self, font_family: &str) {
        let trimmed = font_family.trim();
        if self.font_family == trimmed {
            return;
        }
        self.font_family = trimmed.to_string();
        self.font_system = build_selective_font_system(trimmed);
        self.text_cache.clear();
        self.swash_cache = SwashCache::new();
        self.glyph_draws = 0;
    }

    /// Clear transient caches on manual reload so newly installed icon themes appear.
    pub fn clear_caches(&mut self) {
        self.icon_cache.clear();
        self.text_cache.clear();
        self.swash_cache = SwashCache::new();
        self.glyph_draws = 0;
    }

    /// Release offscreen popup framebuffer (~710 KB+) and shrink staging buffer after popup closes.
    pub fn release_popup_buffers(&mut self) {
        self.popup_pixmap = None;
        let bar_bytes = self
            .bar_pixmap
            .as_ref()
            .map_or(262_144, |p| p.data().len());
        self.blitter.shrink_to_bar(bar_bytes);
    }

    /// Release offscreen tooltip framebuffer after tooltip hides.
    pub fn release_tooltip_buffer(&mut self) {
        self.tooltip_pixmap = None;
    }

    /// Cleanly detach any active MIT-SHM segment before closing the X11 connection.
    pub fn detach_shm<C: Connection>(&mut self, conn: &C) {
        self.blitter.detach(conn);
    }

    pub fn load_app_icon(&mut self, icon_name: &str) -> Option<Arc<RgbaIcon>> {
        self.icon_cache.get_or_load(icon_name)
    }

    /// Render the main taskbar bar into `bar_pixmap` and blit (whole or dirty sub-rect) via MIT-SHM.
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
        all_apps: &[DesktopApp],
        pinned_apps: &[DesktopApp],
        sni_items: &[SniItem],
        custom_widgets: &[CustomWidgetState],
        telemetry: &TelemetrySnapshot,
        clock_text: &str,
        hover_alphas: &HashMap<HitTarget, f32>,
        launcher_open: bool,
        anim: BarAnimState,
        dirty_rect: Option<Rect>,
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
            all_apps,
            pinned_apps,
            sni_items,
            custom_widgets,
            telemetry,
            clock_text,
            hover_alphas,
            launcher_open,
            anim,
            visual.composited,
        );

        if let Some(p) = dump_png {
            save_pixmap_png(&pixmap, p)?;
        }

        let res = self
            .blitter
            .blit(conn, win, gc, visual, &pixmap, dirty_rect);
        self.bar_pixmap = Some(pixmap);
        res
    }

    /// Render the active popup into `popup_pixmap` and blit to X11 via MIT-SHM.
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
        scale: f32,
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
            scale,
            apps,
            telemetry,
            theme,
            font_size,
            visual.composited,
            opacity,
        );
        let res = self.blitter.blit(conn, win, gc, visual, &pixmap, None);
        self.popup_pixmap = Some(pixmap);
        res
    }

    /// Render the hover tooltip into `tooltip_pixmap` and blit to X11 via MIT-SHM.
    #[allow(clippy::too_many_arguments)]
    pub fn render_and_blit_tooltip<C: Connection>(
        &mut self,
        conn: &C,
        win: Window,
        gc: Gcontext,
        visual: &WindowVisual,
        width: u16,
        height: u16,
        scale: f32,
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
            scale,
            title,
            subtitle,
            theme,
            font_size,
            visual.composited,
            opacity,
        );
        let res = self.blitter.blit(conn, win, gc, visual, &pixmap, None);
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
        all_apps: &[DesktopApp],
        pinned_apps: &[DesktopApp],
        sni_items: &[SniItem],
        custom_widgets: &[CustomWidgetState],
        telemetry: &TelemetrySnapshot,
        clock_text: &str,
        hover_alphas: &HashMap<HitTarget, f32>,
        launcher_open: bool,
        anim: BarAnimState,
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
            all_apps,
            pinned_apps,
            sni_items,
            custom_widgets,
            telemetry,
            clock_text,
            hover_alphas,
            launcher_open,
            anim,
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
        scale: f32,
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
            scale,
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
        scale: f32,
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
            scale,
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
        all_apps: &[DesktopApp],
        pinned_apps: &[DesktopApp],
        sni_items: &[SniItem],
        custom_widgets: &[CustomWidgetState],
        telemetry: &TelemetrySnapshot,
        clock_text: &str,
        hover_alphas: &HashMap<HitTarget, f32>,
        launcher_open: bool,
        anim: BarAnimState,
        composited: bool,
    ) {
        let scale = layout.scale.clamp(0.75, 3.0);
        let pill_r = f32::from(config.radius) * scale;
        let dock_r = (f32::from(config.radius) + 3.0).min(20.0) * scale;
        let bar_alpha = if composited {
            ((f32::from(config.opacity.clamp(50, 100)) / 100.0) * 255.0).round() as u8
        } else {
            255
        };

        let highlight_col = if theme.is_light() {
            [255, 255, 255, 110]
        } else {
            [255, 255, 255, 22]
        };

        if config.floating && composited {
            pixmap.fill(Color::TRANSPARENT);
            let full = Rect::new(0, 0, layout.width, layout.height);
            fill_round_rect(pixmap, full, dock_r, with_alpha(theme.bar_bg, bar_alpha));
            // Specular 1px top inner glass highlight
            fill_rect(
                pixmap,
                dock_r,
                1.0,
                (layout.width as f32 - dock_r * 2.0).max(4.0),
                1.0,
                highlight_col,
            );
            stroke_round_rect(pixmap, full, dock_r, 1.2 * scale, theme.bar_border);
        } else {
            pixmap.fill(skia_color(with_alpha(theme.bar_bg, bar_alpha)));
            if config.floating {
                stroke_round_rect(
                    pixmap,
                    Rect::new(0, 0, layout.width, layout.height),
                    dock_r,
                    1.0 * scale,
                    theme.bar_border,
                );
            } else {
                let (border_y, spec_y) = match config.position {
                    PanelPosition::Top => ((layout.height - 1) as f32, 0.0),
                    PanelPosition::Bottom => (0.0, 1.0),
                };
                fill_rect(pixmap, 0.0, border_y, layout.width as f32, 1.0, theme.bar_border);
                fill_rect(pixmap, 0.0, spec_y, layout.width as f32, 1.0, highlight_col);
            }
        }

        let font_sz = f32::from(config.font_size) * scale;
        let hover_of = |t: HitTarget| hover_alphas.get(&t).copied().unwrap_or(0.0).clamp(0.0, 1.0);

        // 1. Launcher pill ("Apps")
        if let Some(l) = layout.launcher {
            let l_hover = if launcher_open {
                1.0
            } else {
                hover_of(HitTarget::Launcher)
            };
            let gx = l.x as f32 + 11.0 * scale;
            let gy = l.y as f32 + (l.h as f32 - 12.0 * scale) / 2.0;
            let tx = l.x + (28.0 * scale).round() as i32;
            let tw = (l.w - (32.0 * scale).round() as i32).max(12);
            if l_hover >= 0.5 {
                fill_gradient_round_rect(pixmap, l, pill_r, theme.accent_start, theme.accent_end);
                draw_launcher_glyph(pixmap, gx, gy, scale, theme.text_on_accent);
                self.draw_text(
                    pixmap,
                    "Apps",
                    tx,
                    l.y,
                    tw,
                    l.h,
                    font_sz,
                    theme.text_on_accent,
                    true,
                    false,
                );
            } else {
                let bg = lerp_rgba(theme.surface, theme.surface_hover, l_hover * 2.0);
                fill_round_rect(pixmap, l, pill_r, bg);
                draw_launcher_glyph(pixmap, gx, gy, scale, theme.accent_start);
                self.draw_text(
                    pixmap,
                    "Apps",
                    tx,
                    l.y,
                    tw,
                    l.h,
                    font_sz,
                    theme.text_primary,
                    true,
                    false,
                );
            }
        }

        // 2. Pinned quick-launch apps
        for (idx, &r) in layout.pinned.iter().enumerate() {
            let ha = hover_of(HitTarget::PinnedApp(idx));
            let is_drag = anim.drag_target == Some(HitTarget::PinnedApp(idx));
            if ha > 0.01 || is_drag {
                let bg = with_alpha(theme.surface_hover, ((ha.max(if is_drag { 0.9 } else { 0.0 })) * 255.0).round() as u8);
                fill_round_rect(pixmap, r, pill_r * 0.85, bg);
            }
            if is_drag {
                stroke_round_rect(pixmap, r, pill_r * 0.85, 1.5 * scale, theme.accent_start);
            }
            if let Some(app) = pinned_apps.get(idx) {
                let icon_size = (r.h - (8.0 * scale).round() as i32)
                    .clamp((14.0 * scale).round() as i32, (24.0 * scale).round() as i32);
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
                        scale,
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
                (first_ws.x - (4.0 * scale).round() as i32) as f32,
                7.0 * scale,
                1.0,
                (layout.height as f32 - 14.0 * scale).max(4.0),
                theme.separator,
            );
        }

        // 3. Workspace switcher pills with smooth gliding active capsule!
        let summaries = desktop.workspace_summaries();
        // First draw all workspace bases
        for &(ws_idx, r) in &layout.workspaces {
            let active = ws_idx == desktop.current_workspace;
            let ha = hover_of(HitTarget::Workspace(ws_idx));
            if !active || anim.ws_pill.is_some() {
                fill_round_rect(
                    pixmap,
                    r,
                    pill_r * 0.85,
                    lerp_rgba(theme.surface, theme.surface_hover, ha),
                );
            }
        }
        // Draw gliding gradient pill (or static active pill)
        if let Some((px, pw)) = anim.ws_pill {
            if let Some((_, first_r)) = layout.workspaces.first() {
                let pr = Rect::new(px.round() as i32, first_r.y, pw.round().max(12.0) as i32, first_r.h);
                fill_gradient_round_rect(pixmap, pr, pill_r * 0.85, theme.accent_start, theme.accent_end);
            }
        } else if let Some(&(_, r)) = layout
            .workspaces
            .iter()
            .find(|&&(idx, _)| idx == desktop.current_workspace)
        {
            fill_gradient_round_rect(pixmap, r, pill_r * 0.85, theme.accent_start, theme.accent_end);
        }
        // Draw workspace labels & non-empty dots on top
        for &(ws_idx, r) in &layout.workspaces {
            let active = ws_idx == desktop.current_workspace;
            let has_windows = summaries
                .get(ws_idx as usize)
                .is_some_and(|s| s.window_count > 0);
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
                font_sz - 1.0 * scale,
                txt_col,
                active,
                true,
            );
            if has_windows && !active {
                let dw = (6.0 * scale).round();
                fill_rect(
                    pixmap,
                    r.x as f32 + (r.w as f32 - dw) / 2.0,
                    (r.y + r.h) as f32 - 3.0 * scale,
                    dw,
                    2.0 * scale,
                    theme.accent_start,
                );
            }
        }

        // 4. Center taskbar window buttons (smart fallback icons, breathing urgent glow, indicator_style, drag highlight)
        let win_map: HashMap<u32, &ManagedWindow> =
            desktop.windows.iter().map(|w| (w.id, w)).collect();
        let urgent_pulse = 0.5 + 0.5 * (anim.time_secs * 4.5).sin();

        for &(wid, r) in &layout.windows {
            let Some(&win) = win_map.get(&wid) else {
                continue;
            };
            let ha = hover_of(HitTarget::Window(wid));
            let is_drag = anim.drag_target == Some(HitTarget::Window(wid));
            let bg = if win.urgent {
                lerp_rgba(theme.surface_active, theme.urgent, 0.35 + 0.55 * urgent_pulse)
            } else if win.active && config.indicator_style == IndicatorStyle::Pill {
                theme.surface_active
            } else if win.active {
                lerp_rgba(theme.surface_active, theme.surface_hover, ha * 0.45)
            } else {
                lerp_rgba(theme.surface, theme.surface_hover, ha)
            };

            if win.active && config.indicator_style == IndicatorStyle::Pill && !win.urgent {
                fill_gradient_round_rect(
                    pixmap,
                    r,
                    pill_r * 0.85,
                    with_alpha(theme.accent_start, 56),
                    with_alpha(theme.accent_end, 56),
                );
                stroke_round_rect(
                    pixmap,
                    r,
                    pill_r * 0.85,
                    1.2 * scale,
                    with_alpha(theme.accent_start, 180),
                );
            } else {
                fill_round_rect(pixmap, r, pill_r * 0.85, bg);
            }

            if win.urgent {
                stroke_round_rect(
                    pixmap,
                    r,
                    pill_r * 0.85,
                    1.6 * scale,
                    with_alpha(theme.urgent, ((0.5 + 0.5 * urgent_pulse) * 255.0) as u8),
                );
            } else if is_drag {
                stroke_round_rect(pixmap, r, pill_r * 0.85, 1.8 * scale, theme.accent_start);
            }

            // Active / hover indicator according to `panel.indicator_style`
            if !win.urgent {
                match config.indicator_style {
                    IndicatorStyle::Underline => {
                        if win.active {
                            let bar_y = (r.y + r.h) as f32 - 3.0 * scale;
                            let inset = (8.0 * scale).round() as i32;
                            let bar_r = Rect::new(
                                r.x + inset,
                                bar_y as i32,
                                (r.w - inset * 2).max(8),
                                (2.0 * scale).round().max(2.0) as i32,
                            );
                            fill_gradient_round_rect(
                                pixmap,
                                bar_r,
                                1.0 * scale,
                                theme.accent_start,
                                theme.accent_end,
                            );
                        } else if ha > 0.05 {
                            let bar_y = (r.y + r.h) as f32 - 3.0 * scale;
                            let bar_w =
                                (((r.w - (28.0 * scale).round() as i32).max(6) as f32) * ha)
                                    .round() as i32;
                            let bx = r.x + (r.w - bar_w) / 2;
                            fill_rect(
                                pixmap,
                                bx as f32,
                                bar_y,
                                bar_w as f32,
                                2.0 * scale,
                                with_alpha(theme.accent_start, (ha * 190.0).round() as u8),
                            );
                        }
                    }
                    IndicatorStyle::Dot => {
                        if win.active {
                            let dot_w = (10.0 * scale).round() as i32;
                            let dot_h = (3.0 * scale).round().max(3.0) as i32;
                            let dot_r = Rect::new(
                                r.x + (r.w - dot_w) / 2,
                                r.y + r.h - dot_h - 1,
                                dot_w,
                                dot_h,
                            );
                            fill_gradient_round_rect(
                                pixmap,
                                dot_r,
                                2.0 * scale,
                                theme.accent_start,
                                theme.accent_end,
                            );
                        } else if !win.minimized {
                            let dot_s = (4.0 * scale).round() as i32;
                            let dot_r = Rect::new(
                                r.x + (r.w - dot_s) / 2,
                                r.y + r.h - dot_s,
                                dot_s,
                                dot_s,
                            );
                            fill_round_rect(
                                pixmap,
                                dot_r,
                                2.0 * scale,
                                with_alpha(theme.text_muted, 160),
                            );
                        }
                    }
                    IndicatorStyle::Pill => {}
                }
            }

            let mut text_x = r.x + (8.0 * scale).round() as i32;
            if config.show_window_icons && r.w >= (44.0 * scale).round() as i32 {
                let icon_sz = (r.h - (10.0 * scale).round() as i32)
                    .clamp((14.0 * scale).round() as i32, (20.0 * scale).round() as i32);
                let iy = r.y + (r.h - icon_sz) / 2;
                let mut drew = false;
                if let Some(icon) = &win.icon {
                    draw_rgba_icon(pixmap, icon, text_x as f32, iy as f32, icon_sz as f32);
                    drew = true;
                } else if let Some(icon_name) =
                    desktop_entry::find_icon_for_wm_class(all_apps, &win.app_class)
                {
                    if let Some(icon) = self.load_app_icon(icon_name) {
                        draw_rgba_icon(pixmap, &icon, text_x as f32, iy as f32, icon_sz as f32);
                        drew = true;
                    }
                }
                if !drew {
                    draw_mini_window_icon(
                        pixmap,
                        text_x as f32,
                        iy as f32,
                        icon_sz as f32,
                        if win.urgent && urgent_pulse > 0.6 {
                            theme.text_on_accent
                        } else if win.active {
                            theme.accent_start
                        } else {
                            theme.text_muted
                        },
                    );
                }
                text_x += icon_sz + (7.0 * scale).round() as i32;
            }

            let txt_col = if win.urgent && urgent_pulse > 0.6 {
                theme.text_on_accent
            } else if win.minimized {
                theme.text_muted
            } else {
                theme.text_primary
            };
            let avail_w = (r.right() - text_x - (6.0 * scale).round() as i32).max(0);
            if avail_w >= (12.0 * scale).round() as i32 {
                self.draw_text(
                    pixmap,
                    &win.title,
                    text_x,
                    r.y,
                    avail_w,
                    r.h,
                    font_sz - 0.5 * scale,
                    txt_col,
                    win.active,
                    false,
                );
            }
        }

        if layout.overflow_count > 0 {
            if let Some((_, last_r)) = layout.windows.last() {
                let ov = Rect::new(
                    last_r.right() + (6.0 * scale).round() as i32,
                    last_r.y,
                    (32.0 * scale).round() as i32,
                    last_r.h,
                );
                fill_round_rect(pixmap, ov, pill_r * 0.85, theme.surface);
                self.draw_text(
                    pixmap,
                    &format!("+{}", layout.overflow_count),
                    ov.x,
                    ov.y,
                    ov.w,
                    ov.h,
                    font_sz - 1.5 * scale,
                    theme.text_muted,
                    true,
                    true,
                );
            }
        }

        // 5. Tray pill (SNI + XEmbed)
        if let Some(tray_r) = layout.tray_pill {
            fill_round_rect(pixmap, tray_r, pill_r * 0.85, theme.surface);
            for &(sni_idx, sr) in &layout.sni_items {
                let ha = hover_of(HitTarget::SniItem(sni_idx));
                if ha > 0.01 {
                    fill_round_rect(
                        pixmap,
                        Rect::new(sr.x + 1, sr.y + 2, sr.w - 2, sr.h - 4),
                        pill_r * 0.7,
                        with_alpha(theme.surface_hover, (ha * 255.0).round() as u8),
                    );
                }
                if let Some(item) = sni_items.get(sni_idx) {
                    let isz = (sr.h - (10.0 * scale).round() as i32)
                        .clamp((14.0 * scale).round() as i32, (20.0 * scale).round() as i32);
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
                            scale,
                            theme.accent_start,
                            theme.text_on_accent,
                        );
                    }
                }
            }
        }

        // 6. Custom User Script Widgets
        for &(cidx, r) in &layout.custom_widgets {
            if let Some(st) = custom_widgets.get(cidx) {
                let bg = lerp_rgba(
                    theme.surface,
                    theme.surface_hover,
                    hover_of(HitTarget::CustomWidget(cidx)),
                );
                fill_round_rect(pixmap, r, pill_r * 0.85, bg);
                self.draw_text(
                    pixmap,
                    &st.text,
                    r.x + (6.0 * scale).round() as i32,
                    r.y,
                    (r.w - (12.0 * scale).round() as i32).max(8),
                    r.h,
                    font_sz - 1.0 * scale,
                    theme.text_primary,
                    false,
                    true,
                );
            }
        }

        if let Some(r) = layout.sysmon {
            let bg = lerp_rgba(theme.surface, theme.surface_hover, hover_of(HitTarget::SysMon));
            fill_round_rect(pixmap, r, pill_r * 0.85, bg);
            self.draw_sysmon(pixmap, r, telemetry, theme, font_sz - 2.0 * scale, scale);
        }

        if let Some(r) = layout.network {
            let bg = lerp_rgba(theme.surface, theme.surface_hover, hover_of(HitTarget::Network));
            fill_round_rect(pixmap, r, pill_r * 0.85, bg);
            draw_network_icon(
                pixmap,
                r,
                scale,
                &telemetry.network.kind,
                telemetry.network.connected,
                theme,
            );
        }

        if let Some(r) = layout.volume {
            if let Some(vol) = telemetry.volume {
                let bg = lerp_rgba(theme.surface, theme.surface_hover, hover_of(HitTarget::Volume));
                fill_round_rect(pixmap, r, pill_r * 0.85, bg);
                draw_volume_icon(
                    pixmap,
                    r.x as f32 + 8.0 * scale,
                    r.y as f32 + (r.h as f32 - 12.0 * scale) / 2.0,
                    scale,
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
                    r.x + (24.0 * scale).round() as i32,
                    r.y,
                    (r.w - (26.0 * scale).round() as i32).max(10),
                    r.h,
                    font_sz - 1.5 * scale,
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
                fill_round_rect(pixmap, r, pill_r * 0.85, bg);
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
                    r.x as f32 + 7.0 * scale,
                    r.y as f32 + (r.h as f32 - 10.0 * scale) / 2.0,
                    scale,
                    bat.percent,
                    col,
                );
                self.draw_text(
                    pixmap,
                    &format!("{}%", bat.percent),
                    r.x + (26.0 * scale).round() as i32,
                    r.y,
                    (r.w - (28.0 * scale).round() as i32).max(10),
                    r.h,
                    font_sz - 1.5 * scale,
                    col,
                    false,
                    false,
                );
            }
        }

        if let Some(r) = layout.clock {
            let bg = lerp_rgba(theme.surface, theme.surface_hover, hover_of(HitTarget::Clock));
            fill_round_rect(pixmap, r, pill_r * 0.85, bg);
            self.draw_text(
                pixmap,
                clock_text,
                r.x + (4.0 * scale).round() as i32,
                r.y,
                (r.w - (8.0 * scale).round() as i32).max(10),
                r.h,
                font_sz - 0.5 * scale,
                theme.text_primary,
                true,
                true,
            );
        }

        if let Some(r) = layout.power {
            let ha = hover_of(HitTarget::Power);
            let bg = lerp_rgba(theme.surface, theme.danger, ha);
            fill_round_rect(pixmap, r, pill_r * 0.85, bg);
            let icon_col = lerp_rgba(theme.text_primary, [255, 255, 255, 255], ha);
            draw_power_icon(pixmap, r, scale, icon_col);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_popup(
        &mut self,
        pixmap: &mut Pixmap,
        view: &PopupView,
        width: u16,
        height: u16,
        scale: f32,
        apps: &[DesktopApp],
        telemetry: &TelemetrySnapshot,
        theme: &Theme,
        font_size: u16,
        composited: bool,
        opacity: f32,
    ) {
        let s = scale.clamp(0.75, 3.0);
        let sp = |v: i32| (v as f32 * s).round() as i32;
        let pad = if composited { POPUP_SHADOW_PAD } else { 0 };
        let card = Rect::new(
            pad,
            pad,
            (i32::from(width) - pad * 2).max(40),
            (i32::from(height) - pad * 2).max(40),
        );
        let ox = card.x;
        let oy = card.y;
        let w = card.w;
        let h = card.h;

        draw_elevated_card(pixmap, card, 10.0 * s, theme, opacity, composited);
        let fs = f32::from(font_size) * s;

        match view {
            PopupView::Launcher {
                query,
                selected,
                scroll_px,
                category,
                hover_cat,
                cached_indices,
                cache_valid,
                ..
            } => {
                // Search header
                let hdr = Rect::new(ox + sp(12), oy + sp(12), w - sp(24), sp(34));
                fill_round_rect(pixmap, hdr, 7.0 * s, theme.surface);
                stroke_round_rect(pixmap, hdr, 7.0 * s, 1.2 * s, theme.accent_start);
                let prompt = if query.is_empty() {
                    "Search apps or 拼音首字母… (Tab: cat, Ctrl+U: clear)"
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
                    hdr.x + sp(12),
                    hdr.y,
                    hdr.w - sp(24),
                    hdr.h,
                    fs,
                    pcol,
                    false,
                    false,
                );

                // Category tabs
                let cats = launcher_categories();
                let mut cx = ox + sp(12);
                let cy = oy + sp(54);
                for (ci, &cat) in cats.iter().enumerate() {
                    let is_active = match category.as_deref() {
                        None => cat == "All",
                        Some(c) => c == cat,
                    };
                    let cw = (cat.len() as i32 * sp(7) + sp(16)).max(sp(40));
                    if cx + cw > ox + w - sp(12) {
                        break;
                    }
                    let cr = Rect::new(cx, cy, cw, sp(24));
                    if is_active {
                        fill_gradient_round_rect(
                            pixmap,
                            cr,
                            5.0 * s,
                            theme.accent_start,
                            theme.accent_end,
                        );
                    } else if *hover_cat == Some(ci) {
                        fill_round_rect(pixmap, cr, 5.0 * s, theme.surface_hover);
                    } else {
                        fill_round_rect(pixmap, cr, 5.0 * s, theme.surface);
                    }
                    self.draw_text(
                        pixmap,
                        cat,
                        cr.x,
                        cr.y,
                        cr.w,
                        cr.h,
                        fs - 2.0 * s,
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
                    cx = cr.right() + sp(6);
                }

                // Use cached filtered indices (0 sorting/searching per 60/144fps scroll frame!)
                let computed;
                let indices: &[usize] = if *cache_valid {
                    cached_indices.as_slice()
                } else {
                    computed = filter_launcher_indices(apps, query, category.as_deref());
                    computed.as_slice()
                };

                let list_top = oy + sp(86);
                let list_bottom = oy + h - sp(28);
                let list_h = (list_bottom - list_top).max(sp(36));
                let row_h = sp(36);

                if indices.is_empty() {
                    self.draw_text(
                        pixmap,
                        "No matching applications",
                        ox + sp(16),
                        list_top + sp(12),
                        w - sp(32),
                        sp(30),
                        fs,
                        theme.text_muted,
                        false,
                        true,
                    );
                } else {
                    let total_h = (indices.len() as i32) * row_h;
                    let scroll_i = (*scroll_px * s).round() as i32;
                    let first_idx = (scroll_i / row_h).max(0) as usize;
                    let visible_slots = (list_h / row_h + 2) as usize;
                    let has_scrollbar = total_h > list_h;
                    let row_w = if has_scrollbar {
                        w - sp(32)
                    } else {
                        w - sp(24)
                    };

                    for (abs_idx, &app_idx) in indices
                        .iter()
                        .enumerate()
                        .skip(first_idx)
                        .take(visible_slots)
                    {
                        let Some(app) = apps.get(app_idx) else {
                            continue;
                        };
                        let ry = list_top + (abs_idx as i32) * row_h - scroll_i;
                        if ry + row_h - sp(4) <= list_top || ry >= list_bottom {
                            continue;
                        }
                        let clipped_top = ry.max(list_top);
                        let clipped_bot = (ry + row_h - sp(4)).min(list_bottom);
                        let clipped_h = clipped_bot - clipped_top;
                        if clipped_h < sp(12) {
                            continue;
                        }

                        let rr = Rect::new(ox + sp(12), clipped_top, row_w, clipped_h);
                        if abs_idx == *selected {
                            fill_round_rect(pixmap, rr, 6.0 * s, theme.surface_active);
                            fill_rect(
                                pixmap,
                                rr.x as f32 + 2.0 * s,
                                rr.y as f32 + 5.0 * s,
                                3.0 * s,
                                (rr.h as f32 - 10.0 * s).max(4.0),
                                theme.accent_start,
                            );
                        }

                        if ry >= list_top - sp(4) && ry + row_h <= list_bottom + sp(6) {
                            let isz = sp(24);
                            let icon_r = Rect::new(ox + sp(22), ry + sp(4), isz, isz);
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
                                        isz as f32,
                                    );
                                    true
                                });
                            if !drew {
                                draw_badge_letter(
                                    pixmap,
                                    self,
                                    icon_r,
                                    &app.name,
                                    s,
                                    theme.accent_start,
                                    theme.text_on_accent,
                                );
                            }

                            let text_w = (row_w - sp(50)).max(sp(40));
                            self.draw_text(
                                pixmap,
                                &app.name,
                                ox + sp(54),
                                ry + sp(2),
                                text_w,
                                sp(18),
                                fs - 0.5 * s,
                                theme.text_primary,
                                abs_idx == *selected,
                                false,
                            );
                            if let Some(comment) =
                                app.comment.as_deref().or(app.generic_name.as_deref())
                            {
                                self.draw_text(
                                    pixmap,
                                    comment,
                                    ox + sp(54),
                                    ry + sp(17),
                                    text_w,
                                    sp(15),
                                    fs - 2.5 * s,
                                    theme.text_muted,
                                    false,
                                    false,
                                );
                            }
                        }
                    }

                    if has_scrollbar {
                        let track_x = ox + w - sp(12);
                        let track = Rect::new(track_x, list_top, sp(4), list_h);
                        fill_round_rect(pixmap, track, 2.0 * s, theme.surface);
                        let thumb_h =
                            ((list_h as f32 / total_h as f32) * list_h as f32).clamp(24.0 * s, list_h as f32);
                        let max_scroll = (total_h - list_h).max(1) as f32;
                        let frac = (scroll_i as f32 / max_scroll).clamp(0.0, 1.0);
                        let thumb_y = list_top as f32 + frac * (list_h as f32 - thumb_h);
                        fill_round_rect(
                            pixmap,
                            Rect::new(track_x, thumb_y.round() as i32, sp(4), thumb_h.round() as i32),
                            2.0 * s,
                            theme.accent_start,
                        );
                    }
                }

                let foot = format!(
                    "{} apps · ↑↓ select · Enter launch · Esc close",
                    indices.len()
                );
                self.draw_text(
                    pixmap,
                    &foot,
                    ox + sp(14),
                    oy + h - sp(24),
                    w - sp(28),
                    sp(18),
                    fs - 2.5 * s,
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
                    ox + sp(12),
                    oy + sp(8),
                    w - sp(24),
                    sp(22),
                    fs - 1.0 * s,
                    theme.text_muted,
                    true,
                    false,
                );
                fill_rect(
                    pixmap,
                    (ox + sp(10)) as f32,
                    (oy + sp(32)) as f32,
                    (w - sp(20)) as f32,
                    1.0,
                    theme.separator,
                );

                let next_ws =
                    (((*current_desktop).max(0) as u32 + 1) % (*workspace_count).max(1)) + 1;
                let items = window_menu_labels(*minimized, *maximized, *above, next_ws);
                self.paint_menu_list(pixmap, ox, oy, w, s, fs, &items, *hover_item, true, theme);
            }
            PopupView::Calendar {
                year,
                month,
                hover_nav,
            } => {
                let today_date = Local::now().date_naive();
                // Header row: [<]   2027-01   [Today]   [>]
                let prev_r = Rect::new(ox + sp(12), oy + sp(10), sp(26), sp(24));
                let next_r = Rect::new(ox + w - sp(38), oy + sp(10), sp(26), sp(24));
                let today_r = Rect::new(ox + w - sp(92), oy + sp(10), sp(48), sp(24));

                for (btn_r, nav_id, label) in [
                    (prev_r, -1i8, "‹"),
                    (today_r, 0i8, "今"),
                    (next_r, 1i8, "›"),
                ] {
                    let bg = if *hover_nav == Some(nav_id) {
                        theme.surface_hover
                    } else {
                        theme.surface
                    };
                    fill_round_rect(pixmap, btn_r, 5.0 * s, bg);
                    self.draw_text(
                        pixmap,
                        label,
                        btn_r.x,
                        btn_r.y,
                        btn_r.w,
                        btn_r.h,
                        fs - 1.0 * s,
                        if nav_id == 0 {
                            theme.accent_start
                        } else {
                            theme.text_primary
                        },
                        true,
                        true,
                    );
                }

                let header = format!("{year:04}-{month:02}");
                self.draw_text(
                    pixmap,
                    &header,
                    ox + sp(42),
                    oy + sp(10),
                    w - sp(140),
                    sp(24),
                    fs + 1.0 * s,
                    theme.accent_start,
                    true,
                    false,
                );

                // Week number column + 7 weekday columns
                let wk_col_w = sp(26);
                let grid_x = ox + sp(10) + wk_col_w;
                let cell_w = (w - sp(20) - wk_col_w) / 7;
                self.draw_text(
                    pixmap,
                    "W",
                    ox + sp(10),
                    oy + sp(40),
                    wk_col_w,
                    sp(18),
                    fs - 2.5 * s,
                    theme.text_muted,
                    true,
                    true,
                );
                let weekdays = ["一", "二", "三", "四", "五", "六", "日"];
                for (i, wd) in weekdays.iter().enumerate() {
                    let col = if i >= 5 {
                        theme.accent_start
                    } else {
                        theme.text_muted
                    };
                    self.draw_text(
                        pixmap,
                        wd,
                        grid_x + (i as i32) * cell_w,
                        oy + sp(40),
                        cell_w,
                        sp(18),
                        fs - 2.0 * s,
                        col,
                        true,
                        true,
                    );
                }

                let row_h = sp(32);
                if let Some(first) = NaiveDate::from_ymd_opt(*year, *month, 1) {
                    let offset = first.weekday().num_days_from_monday() as i32;
                    let days = days_in_month(*year, *month);
                    let mut drawn_weeks = [false; 6];
                    for day in 1..=days {
                        let pos = offset + (day as i32 - 1);
                        let col = pos % 7;
                        let row = pos / 7;
                        let Some(date) = NaiveDate::from_ymd_opt(*year, *month, day) else {
                            continue;
                        };
                        if (row as usize) < drawn_weeks.len() && !drawn_weeks[row as usize] {
                            drawn_weeks[row as usize] = true;
                            let wk = format!("{:02}", date.iso_week().week());
                            self.draw_text(
                                pixmap,
                                &wk,
                                ox + sp(10),
                                oy + sp(60) + row * row_h,
                                wk_col_w,
                                row_h - sp(2),
                                fs - 3.0 * s,
                                with_alpha(theme.text_muted, 170),
                                false,
                                true,
                            );
                        }

                        let cr = Rect::new(
                            grid_x + col * cell_w,
                            oy + sp(60) + row * row_h,
                            cell_w - sp(2),
                            row_h - sp(2),
                        );
                        let is_today = date == today_date;
                        if is_today {
                            fill_gradient_round_rect(
                                pixmap,
                                cr,
                                5.0 * s,
                                theme.accent_start,
                                theme.accent_end,
                            );
                        }
                        self.draw_text(
                            pixmap,
                            &day.to_string(),
                            cr.x,
                            cr.y + sp(1),
                            cr.w,
                            sp(16),
                            fs - 1.5 * s,
                            if is_today {
                                theme.text_on_accent
                            } else {
                                theme.text_primary
                            },
                            is_today,
                            true,
                        );
                        if let Some(lunar_lbl) = lunar::short_label(date) {
                            let is_fest = matches!(
                                lunar_lbl,
                                "春节" | "中秋" | "端午" | "清明" | "元旦" | "国庆" | "冬至" | "元宵"
                            );
                            let lcol = if is_today {
                                theme.text_on_accent
                            } else if is_fest {
                                theme.accent_start
                            } else {
                                theme.text_muted
                            };
                            self.draw_text(
                                pixmap,
                                lunar_lbl,
                                cr.x,
                                cr.y + sp(15),
                                cr.w,
                                sp(13),
                                (fs - 4.0 * s).max(8.0 * s),
                                lcol,
                                is_fest,
                                true,
                            );
                        }
                    }
                }

                fill_rect(
                    pixmap,
                    (ox + sp(12)) as f32,
                    (oy + h - sp(48)) as f32,
                    (w - sp(24)) as f32,
                    1.0,
                    theme.separator,
                );
                let lunar_line = lunar::full_date_string(today_date)
                    .unwrap_or_else(|| today_date.format("%Y-%m-%d %A").to_string());
                self.draw_text(
                    pixmap,
                    &lunar_line,
                    ox + sp(12),
                    oy + h - sp(44),
                    w - sp(24),
                    sp(19),
                    fs - 2.0 * s,
                    theme.accent_start,
                    true,
                    true,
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
                    ox + sp(12),
                    oy + h - sp(24),
                    w - sp(24),
                    sp(18),
                    fs - 2.5 * s,
                    theme.text_muted,
                    false,
                    true,
                );
            }
            PopupView::VolumePopup {
                hover_sink,
                hover_mute,
                ..
            } => {
                let vol = telemetry.volume.unwrap_or(sp_core::telemetry::VolumeInfo {
                    percent: 0,
                    muted: false,
                });
                self.draw_text(
                    pixmap,
                    "Audio & Volume",
                    ox + sp(14),
                    oy + sp(10),
                    w - sp(90),
                    sp(24),
                    fs,
                    theme.accent_start,
                    true,
                    false,
                );
                let pct_label = if vol.muted {
                    "MUTED".to_string()
                } else {
                    format!("{}%", vol.percent)
                };
                self.draw_text(
                    pixmap,
                    &pct_label,
                    ox + w - sp(76),
                    oy + sp(10),
                    sp(62),
                    sp(24),
                    fs,
                    if vol.muted {
                        theme.danger
                    } else {
                        theme.text_primary
                    },
                    true,
                    true,
                );

                // Mute button + interactive slider track
                let mute_r = Rect::new(ox + sp(14), oy + sp(44), sp(32), sp(28));
                fill_round_rect(
                    pixmap,
                    mute_r,
                    6.0 * s,
                    if *hover_mute {
                        theme.surface_hover
                    } else {
                        theme.surface
                    },
                );
                draw_volume_icon(
                    pixmap,
                    mute_r.x as f32 + 9.0 * s,
                    mute_r.y as f32 + 8.0 * s,
                    s,
                    vol.muted,
                    if vol.muted {
                        theme.danger
                    } else {
                        theme.accent_start
                    },
                );

                let track_x = ox + sp(56);
                let track_w = (w - sp(72)).max(sp(80));
                let track_y = oy + sp(55);
                let track_h = sp(6);
                fill_round_rect(
                    pixmap,
                    Rect::new(track_x, track_y, track_w, track_h),
                    3.0 * s,
                    theme.surface,
                );

                let frac = (f32::from(vol.percent) / 150.0).clamp(0.0, 1.0);
                let fill_w = (track_w as f32 * frac).round() as i32;
                if fill_w > 2 {
                    if vol.muted {
                        fill_round_rect(
                            pixmap,
                            Rect::new(track_x, track_y, fill_w, track_h),
                            3.0 * s,
                            theme.text_muted,
                        );
                    } else {
                        fill_gradient_round_rect(
                            pixmap,
                            Rect::new(track_x, track_y, fill_w, track_h),
                            3.0 * s,
                            theme.accent_start,
                            theme.accent_end,
                        );
                    }
                }
                // 100% tick notch
                let tick_100 = track_x + ((track_w as f32) * (100.0 / 150.0)).round() as i32;
                fill_rect(
                    pixmap,
                    tick_100 as f32,
                    (track_y - sp(4)) as f32,
                    1.0,
                    (track_h + sp(8)) as f32,
                    with_alpha(theme.text_muted, 130),
                );
                // Slider thumb knob
                let knob_sz = sp(14);
                let knob_x = (track_x + fill_w - knob_sz / 2).clamp(track_x - 2, track_x + track_w - knob_sz + 2);
                let knob_r = Rect::new(knob_x, track_y + track_h / 2 - knob_sz / 2, knob_sz, knob_sz);
                fill_round_rect(pixmap, knob_r, knob_sz as f32 / 2.0, theme.text_primary);
                stroke_round_rect(pixmap, knob_r, knob_sz as f32 / 2.0, 1.5 * s, theme.accent_start);

                // Output device list
                fill_rect(
                    pixmap,
                    (ox + sp(12)) as f32,
                    (oy + sp(84)) as f32,
                    (w - sp(24)) as f32,
                    1.0,
                    theme.separator,
                );
                self.draw_text(
                    pixmap,
                    "Output Devices",
                    ox + sp(14),
                    oy + sp(90),
                    w - sp(28),
                    sp(18),
                    fs - 2.0 * s,
                    theme.text_muted,
                    true,
                    false,
                );
                if telemetry.audio_sinks.is_empty() {
                    self.draw_text(
                        pixmap,
                        "Default system audio sink",
                        ox + sp(14),
                        oy + sp(114),
                        w - sp(28),
                        sp(24),
                        fs - 1.5 * s,
                        theme.text_muted,
                        false,
                        false,
                    );
                } else {
                    for (i, sink) in telemetry.audio_sinks.iter().take(4).enumerate() {
                        let sr = Rect::new(ox + sp(10), oy + sp(112) + (i as i32) * sp(28), w - sp(20), sp(24));
                        let bg = if sink.active {
                            theme.surface_active
                        } else if *hover_sink == Some(i) {
                            theme.surface_hover
                        } else {
                            [0, 0, 0, 0]
                        };
                        if bg[3] > 0 {
                            fill_round_rect(pixmap, sr, 5.0 * s, bg);
                        }
                        if sink.active {
                            fill_round_rect(
                                pixmap,
                                Rect::new(sr.x + sp(7), sr.y + sp(9), sp(6), sp(6)),
                                3.0 * s,
                                theme.accent_start,
                            );
                        }
                        self.draw_text(
                            pixmap,
                            &sink.name,
                            sr.x + sp(18),
                            sr.y,
                            sr.w - sp(24),
                            sr.h,
                            fs - 1.5 * s,
                            if sink.active {
                                theme.text_primary
                            } else {
                                theme.text_muted
                            },
                            sink.active,
                            false,
                        );
                    }
                }
            }
            PopupView::SysMonPopup => {
                self.draw_text(
                    pixmap,
                    "System Monitor",
                    ox + sp(14),
                    oy + sp(10),
                    w - sp(28),
                    sp(22),
                    fs,
                    theme.accent_start,
                    true,
                    false,
                );
                let chart_w = (w - sp(34)) / 2;
                let chart_h = sp(56);
                let cpu_r = Rect::new(ox + sp(12), oy + sp(38), chart_w, chart_h);
                let mem_r = Rect::new(ox + sp(22) + chart_w, oy + sp(38), chart_w, chart_h);

                draw_sparkline_card(
                    pixmap,
                    self,
                    cpu_r,
                    s,
                    fs,
                    &format!("CPU {:.0}%", telemetry.cpu_percent.round()),
                    &telemetry.cpu_history,
                    theme.accent_start,
                    theme,
                );
                draw_sparkline_card(
                    pixmap,
                    self,
                    mem_r,
                    s,
                    fs,
                    &format!(
                        "RAM {:.1}/{:.0}G",
                        telemetry.mem_used_gib, telemetry.mem_total_gib
                    ),
                    &telemetry.mem_history,
                    theme.accent_end,
                    theme,
                );

                fill_rect(
                    pixmap,
                    (ox + sp(12)) as f32,
                    (oy + sp(104)) as f32,
                    (w - sp(24)) as f32,
                    1.0,
                    theme.separator,
                );
                self.draw_text(
                    pixmap,
                    "Top Processes",
                    ox + sp(14),
                    oy + sp(110),
                    w - sp(130),
                    sp(18),
                    fs - 2.0 * s,
                    theme.text_muted,
                    true,
                    false,
                );
                self.draw_text(
                    pixmap,
                    "CPU     MEM",
                    ox + w - sp(112),
                    oy + sp(110),
                    sp(98),
                    sp(18),
                    fs - 2.5 * s,
                    theme.text_muted,
                    true,
                    false,
                );

                if telemetry.top_processes.is_empty() {
                    self.draw_text(
                        pixmap,
                        "Sampling processes…",
                        ox + sp(14),
                        oy + sp(136),
                        w - sp(28),
                        sp(24),
                        fs - 1.5 * s,
                        theme.text_muted,
                        false,
                        false,
                    );
                } else {
                    for (i, proc_u) in telemetry.top_processes.iter().take(5).enumerate() {
                        let py = oy + sp(132) + (i as i32) * sp(24);
                        if i % 2 == 0 {
                            fill_round_rect(
                                pixmap,
                                Rect::new(ox + sp(10), py, w - sp(20), sp(22)),
                                4.0 * s,
                                with_alpha(theme.surface, 150),
                            );
                        }
                        self.draw_text(
                            pixmap,
                            &proc_u.name,
                            ox + sp(16),
                            py,
                            w - sp(136),
                            sp(22),
                            fs - 1.5 * s,
                            theme.text_primary,
                            false,
                            false,
                        );
                        self.draw_text(
                            pixmap,
                            &format!("{:4.1}%", proc_u.cpu_percent),
                            ox + w - sp(114),
                            py,
                            sp(48),
                            sp(22),
                            fs - 2.0 * s,
                            theme.accent_start,
                            false,
                            false,
                        );
                        self.draw_text(
                            pixmap,
                            &format!("{:.0}M", proc_u.mem_mb),
                            ox + w - sp(62),
                            py,
                            sp(48),
                            sp(22),
                            fs - 2.0 * s,
                            theme.text_muted,
                            false,
                            false,
                        );
                    }
                }
            }
            PopupView::NetworkPopup => {
                let net = &telemetry.network;
                self.draw_text(
                    pixmap,
                    "Network",
                    ox + sp(14),
                    oy + sp(10),
                    w - sp(100),
                    sp(24),
                    fs,
                    theme.accent_start,
                    true,
                    false,
                );
                let badge_r = Rect::new(ox + w - sp(82), oy + sp(12), sp(68), sp(20));
                fill_round_rect(
                    pixmap,
                    badge_r,
                    10.0 * s,
                    with_alpha(if net.connected { theme.ok } else { theme.danger }, 45),
                );
                self.draw_text(
                    pixmap,
                    if net.connected { "Online" } else { "Offline" },
                    badge_r.x,
                    badge_r.y,
                    badge_r.w,
                    badge_r.h,
                    fs - 2.5 * s,
                    if net.connected { theme.ok } else { theme.danger },
                    true,
                    true,
                );

                fill_rect(
                    pixmap,
                    (ox + sp(12)) as f32,
                    (oy + sp(38)) as f32,
                    (w - sp(24)) as f32,
                    1.0,
                    theme.separator,
                );

                let kind_str = match net.kind {
                    NetworkKind::Wifi => net
                        .ssid
                        .as_deref()
                        .map_or_else(|| "Wi-Fi".to_string(), |s| format!("Wi-Fi · {s}")),
                    NetworkKind::Ethernet => "Wired Ethernet".to_string(),
                    NetworkKind::Offline => "Disconnected".to_string(),
                };
                self.draw_text(
                    pixmap,
                    &kind_str,
                    ox + sp(14),
                    oy + sp(46),
                    w - sp(28),
                    sp(22),
                    fs - 0.5 * s,
                    theme.text_primary,
                    true,
                    false,
                );
                let iface_ip = format!(
                    "{}  ·  {}",
                    if net.interface.is_empty() {
                        "—"
                    } else {
                        net.interface.as_str()
                    },
                    net.ipv4.as_deref().unwrap_or("No IPv4")
                );
                self.draw_text(
                    pixmap,
                    &iface_ip,
                    ox + sp(14),
                    oy + sp(68),
                    w - sp(28),
                    sp(20),
                    fs - 2.0 * s,
                    theme.text_muted,
                    false,
                    false,
                );

                let box_w = (w - sp(34)) / 2;
                let rx_r = Rect::new(ox + sp(12), oy + sp(96), box_w, sp(46));
                let tx_r = Rect::new(ox + sp(22) + box_w, oy + sp(96), box_w, sp(46));
                fill_round_rect(pixmap, rx_r, 6.0 * s, theme.surface);
                fill_round_rect(pixmap, tx_r, 6.0 * s, theme.surface);

                self.draw_text(
                    pixmap,
                    "↓ Download",
                    rx_r.x + sp(8),
                    rx_r.y + sp(4),
                    rx_r.w - sp(16),
                    sp(16),
                    fs - 2.5 * s,
                    theme.text_muted,
                    false,
                    false,
                );
                self.draw_text(
                    pixmap,
                    &format_rate(net.rx_kbps),
                    rx_r.x + sp(8),
                    rx_r.y + sp(20),
                    rx_r.w - sp(16),
                    sp(22),
                    fs - 0.5 * s,
                    theme.ok,
                    true,
                    false,
                );

                self.draw_text(
                    pixmap,
                    "↑ Upload",
                    tx_r.x + sp(8),
                    tx_r.y + sp(4),
                    tx_r.w - sp(16),
                    sp(16),
                    fs - 2.5 * s,
                    theme.text_muted,
                    false,
                    false,
                );
                self.draw_text(
                    pixmap,
                    &format_rate(net.tx_kbps),
                    tx_r.x + sp(8),
                    tx_r.y + sp(20),
                    tx_r.w - sp(16),
                    sp(22),
                    fs - 0.5 * s,
                    theme.accent_start,
                    true,
                    false,
                );
            }
            PopupView::PowerMenu { hover_item } => {
                self.draw_text(
                    pixmap,
                    "Session & Panel",
                    ox + sp(12),
                    oy + sp(8),
                    w - sp(24),
                    sp(22),
                    fs - 1.0 * s,
                    theme.accent_start,
                    true,
                    false,
                );
                fill_rect(
                    pixmap,
                    (ox + sp(10)) as f32,
                    (oy + sp(32)) as f32,
                    (w - sp(20)) as f32,
                    1.0,
                    theme.separator,
                );
                let items: Vec<String> = power_menu_labels().iter().map(|s| (*s).to_string()).collect();
                self.paint_menu_list(pixmap, ox, oy, w, s, fs, &items, *hover_item, true, theme);
            }
            PopupView::BarMenu {
                position,
                theme_name,
                floating,
                autohide,
                indicator_style,
                height: bar_h,
                hover_item,
            } => {
                self.draw_text(
                    pixmap,
                    "Smooth Panel",
                    ox + sp(12),
                    oy + sp(8),
                    w - sp(24),
                    sp(22),
                    fs - 1.0 * s,
                    theme.accent_start,
                    true,
                    false,
                );
                fill_rect(
                    pixmap,
                    (ox + sp(10)) as f32,
                    (oy + sp(32)) as f32,
                    (w - sp(20)) as f32,
                    1.0,
                    theme.separator,
                );
                let items = bar_menu_labels(
                    *position,
                    theme_name,
                    *floating,
                    *autohide,
                    *indicator_style,
                    *bar_h,
                );
                self.paint_menu_list(pixmap, ox, oy, w, s, fs, &items, *hover_item, true, theme);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_menu_list(
        &mut self,
        pixmap: &mut Pixmap,
        ox: i32,
        oy: i32,
        w: i32,
        scale: f32,
        fs: f32,
        items: &[String],
        hover_item: Option<usize>,
        last_is_danger: bool,
        theme: &Theme,
    ) {
        let sp = |v: i32| (v as f32 * scale).round() as i32;
        for (i, label) in items.iter().enumerate() {
            let r = Rect::new(ox + sp(8), oy + sp(38) + (i as i32) * sp(30), w - sp(16), sp(26));
            let is_danger = last_is_danger && i == items.len() - 1;
            if hover_item == Some(i) {
                fill_round_rect(
                    pixmap,
                    r,
                    5.0 * scale,
                    if is_danger {
                        theme.danger
                    } else {
                        theme.surface_hover
                    },
                );
            }
            let col = if hover_item == Some(i) && is_danger {
                [255, 255, 255, 255]
            } else {
                theme.text_primary
            };
            self.draw_text(
                pixmap,
                label,
                r.x + sp(10),
                r.y,
                r.w - sp(16),
                r.h,
                fs - 0.5 * scale,
                col,
                false,
                false,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_tooltip(
        &mut self,
        pixmap: &mut Pixmap,
        width: u16,
        height: u16,
        scale: f32,
        title: &str,
        subtitle: Option<&str>,
        theme: &Theme,
        font_size: u16,
        composited: bool,
        opacity: f32,
    ) {
        let s = scale.clamp(0.75, 3.0);
        let sp = |v: i32| (v as f32 * s).round() as i32;
        let pad = if composited { POPUP_SHADOW_PAD } else { 0 };
        let card = Rect::new(
            pad,
            pad,
            (i32::from(width) - pad * 2).max(40),
            (i32::from(height) - pad * 2).max(20),
        );

        draw_elevated_card(pixmap, card, 8.0 * s, theme, opacity, composited);

        let a = if composited {
            (opacity.clamp(0.0, 1.0) * 255.0).round() as u8
        } else {
            255
        };

        // Crisp left accent stripe inside tooltip card
        fill_round_rect(
            pixmap,
            Rect::new(card.x + sp(5), card.y + sp(6), sp(3).max(2), (card.h - sp(12)).max(6)),
            1.5 * s,
            with_alpha(theme.accent_start, a),
        );

        let fs = (f32::from(font_size) - 0.5) * s;
        let title_col = with_alpha(theme.text_primary, a);
        let sub_col = with_alpha(theme.text_muted, a);
        if let Some(sub) = subtitle {
            self.draw_text(
                pixmap,
                title,
                card.x + sp(13),
                card.y + sp(5),
                card.w - sp(20),
                sp(19),
                fs,
                title_col,
                true,
                false,
            );
            self.draw_text(
                pixmap,
                sub,
                card.x + sp(13),
                card.y + sp(24),
                card.w - sp(20),
                sp(18),
                fs - 1.2 * s,
                sub_col,
                false,
                false,
            );
        } else {
            self.draw_text(
                pixmap,
                title,
                card.x + sp(13),
                card.y,
                card.w - sp(20),
                card.h,
                fs,
                title_col,
                true,
                false,
            );
        }
    }

    fn draw_sysmon(
        &mut self,
        pixmap: &mut Pixmap,
        r: Rect,
        tel: &TelemetrySnapshot,
        theme: &Theme,
        font_sz: f32,
        scale: f32,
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
            r.y - (2.0 * scale).round() as i32,
            half - 2,
            r.h - (4.0 * scale).round() as i32,
            font_sz,
            theme.text_primary,
            false,
            true,
        );
        self.draw_text(
            pixmap,
            &mem_str,
            r.x + half,
            r.y - (2.0 * scale).round() as i32,
            half - 2,
            r.h - (4.0 * scale).round() as i32,
            font_sz,
            theme.text_primary,
            false,
            true,
        );

        let bar_y = (r.y + r.h) as f32 - 5.0 * scale;
        let bar_w = (half as f32 - 10.0 * scale).max(16.0);
        let bh = 2.5 * scale;
        fill_rect(pixmap, r.x as f32 + 6.0 * scale, bar_y, bar_w, bh, theme.bar_border);
        fill_rect(
            pixmap,
            r.x as f32 + 6.0 * scale,
            bar_y,
            bar_w * (tel.cpu_percent / 100.0).clamp(0.0, 1.0),
            bh,
            cpu_col,
        );

        fill_rect(
            pixmap,
            (r.x + half) as f32 + 4.0 * scale,
            bar_y,
            bar_w,
            bh,
            theme.bar_border,
        );
        fill_rect(
            pixmap,
            (r.x + half) as f32 + 4.0 * scale,
            bar_y,
            bar_w * (tel.mem_percent / 100.0).clamp(0.0, 1.0),
            bh,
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

        let cached = self.text_cache.get_or_shape(
            &mut self.font_system,
            &self.font_family,
            text,
            size,
            bold,
            max_w,
        );

        let draw_x = if center_x {
            x + ((max_w as f32 - cached.text_w).max(0.0) / 2.0) as i32
        } else {
            x
        };
        let draw_y = y + ((box_h as f32 - cached.line_h) / 2.0).round() as i32;

        let pw = pixmap.width() as i32;
        let ph = pixmap.height() as i32;
        let clip_right = (x + max_w).min(pw);
        let clip_bottom = (y + box_h).min(ph);
        let data = pixmap.data_mut();

        let tc = TextColor::rgba(rgba[0], rgba[1], rgba[2], rgba[3]);
        cached.buffer.draw(
            &mut self.font_system,
            &mut self.swash_cache,
            tc,
            |gx, gy, gw, gh, col| {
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
                        data[off + 1] =
                            ((sg * sa + u32::from(data[off + 1]) * inv + 127) / 255) as u8;
                        data[off + 2] =
                            ((sb * sa + u32::from(data[off + 2]) * inv + 127) / 255) as u8;
                        data[off + 3] =
                            (sa + (u32::from(data[off + 3]) * inv + 127) / 255) as u8;
                    }
                }
            },
        );
    }
}

impl Default for Renderer {
    fn default() -> Self {
        Self::new()
    }
}

/// Selective font database loader: loads ONLY the requested family + first available
/// UI Sans + first CJK fallback + first Monospace font instead of scanning every font
/// on Debian (typically saves 8–20 MB of RSS!).
fn build_selective_font_system(custom_family: &str) -> FontSystem {
    let mut db = fontdb::Database::new();
    let mut dirs = vec![
        std::path::PathBuf::from("/usr/share/fonts"),
        std::path::PathBuf::from("/usr/local/share/fonts"),
    ];
    if let Some(home) = std::env::var_os("HOME") {
        let h = std::path::PathBuf::from(home);
        dirs.push(h.join(".local/share/fonts"));
        dirs.push(h.join(".fonts"));
    }

    let mut font_files = Vec::new();
    for d in &dirs {
        collect_font_files(d, 0, &mut font_files);
    }

    let custom_lower = custom_family.trim().to_ascii_lowercase().replace(' ', "");
    let mut loaded_custom = 0usize;
    let mut loaded_sans = 0usize;
    let mut loaded_cjk = 0usize;
    let mut loaded_mono = 0usize;

    let sans_prefs = [
        "inter",
        "notosans-",
        "ubuntu-",
        "cantarell",
        "liberationsans",
        "dejavusans",
    ];
    let cjk_prefs = [
        "notosanscjk",
        "notosanssc",
        "wqy-microhei",
        "wqy-zenhei",
        "sourcehansans",
        "droidsansfallback",
    ];
    let mono_prefs = ["jetbrainsmono", "dejavusansmono", "liberationmono", "notosansmono"];

    // 1. User's explicit font family (up to 4 weights)
    if !custom_lower.is_empty() {
        for p in &font_files {
            if loaded_custom >= 4 {
                break;
            }
            let stem = p
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase()
                .replace([' ', '_'], "");
            if stem.contains(&custom_lower)
                && !stem.contains("italic")
                && db.load_font_file(p).is_ok()
            {
                loaded_custom += 1;
            }
        }
    }

    // 2. First matching preferred UI Sans family (regular + bold)
    for pref in sans_prefs {
        if loaded_sans > 0 {
            break;
        }
        for p in &font_files {
            if loaded_sans >= 3 {
                break;
            }
            let name = p
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if name.contains(pref)
                && !name.contains("mono")
                && !name.contains("serif")
                && !name.contains("condensed")
                && !name.contains("italic")
                && !name.contains("oblique")
                && !name.contains("cjk")
                && db.load_font_file(p).is_ok()
            {
                loaded_sans += 1;
            }
        }
    }

    // 3. First matching CJK fallback (1–2 files so Chinese/Japanese/Korean render sharply!)
    for pref in cjk_prefs {
        if loaded_cjk > 0 {
            break;
        }
        for p in &font_files {
            if loaded_cjk >= 2 {
                break;
            }
            let name = p
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if name.contains(pref)
                && (name.contains("regular")
                    || name.contains("bold")
                    || name.contains("microhei")
                    || name.contains("zenhei")
                    || name.contains("fallback")
                    || name.ends_with(".ttc"))
                && db.load_font_file(p).is_ok()
            {
                loaded_cjk += 1;
            }
        }
    }

    // 4. First matching Monospace font
    for pref in mono_prefs {
        if loaded_mono > 0 {
            break;
        }
        for p in &font_files {
            if loaded_mono >= 1 {
                break;
            }
            let name = p
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if name.contains(pref)
                && !name.contains("italic")
                && !name.contains("oblique")
                && db.load_font_file(p).is_ok()
            {
                loaded_mono += 1;
            }
        }
    }

    if db.is_empty() {
        db.load_system_fonts();
    } else {
        // Point generic SansSerif to the first loaded non-CJK UI font so cosmic-text resolves instantly
        let first_family = db
            .faces()
            .next()
            .and_then(|face| face.families.first().map(|(fam, _)| fam.clone()));
        if let Some(fam) = first_family {
            db.set_sans_serif_family(fam);
        }
    }

    let locale = std::env::var("LC_ALL")
        .or_else(|_| std::env::var("LANG"))
        .unwrap_or_else(|_| "en-US".to_string());
    FontSystem::new_with_locale_and_db(locale, db)
}

fn collect_font_files(dir: &Path, depth: usize, out: &mut Vec<std::path::PathBuf>) {
    if depth > 4 || !dir.is_dir() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_font_files(&p, depth + 1, out);
        } else if let Some(ext) = p.extension().and_then(|e| e.to_str()) {
            if matches!(
                ext.to_ascii_lowercase().as_str(),
                "ttf" | "otf" | "ttc" | "otc"
            ) {
                out.push(p);
            }
        }
    }
}

/// Reuse an existing `Pixmap` if dimensions match, otherwise allocate a new one.
fn take_or_alloc(slot: &mut Option<Pixmap>, width: u32, height: u32) -> Pixmap {
    let w = width.max(1);
    let h = height.max(1);
    if let Some(pm) = slot.take() {
        if pm.width() == w && pm.height() == h {
            return pm;
        }
    }
    Pixmap::new(w, h).expect("valid pixmap dimensions")
}

/// Draw an elevated glass card with multi-layer soft drop shadow and 1px top specular highlight.
fn draw_elevated_card(
    pixmap: &mut Pixmap,
    card: Rect,
    radius: f32,
    theme: &Theme,
    opacity: f32,
    composited: bool,
) {
    let op = opacity.clamp(0.0, 1.0);
    let a = if composited {
        (op * 248.0).round() as u8
    } else {
        255
    };

    if composited {
        pixmap.fill(Color::TRANSPARENT);
        // 3-layer soft drop shadow underneath the card
        let shadow_layers: &[(i32, i32, u8)] = &[
            (5, 4, 14),
            (3, 3, 24),
            (1, 2, 38),
        ];
        for &(spread, dy, base_a) in shadow_layers {
            let sr = Rect::new(
                card.x - spread,
                card.y - spread + dy,
                card.w + spread * 2,
                card.h + spread * 2,
            );
            let sa = (f32::from(base_a) * op).round() as u8;
            fill_round_rect(pixmap, sr, radius + spread as f32 * 0.6, [0, 0, 0, sa]);
        }

        fill_round_rect(pixmap, card, radius, with_alpha(theme.popup_bg, a));

        // Crisp 1px top inner specular highlight
        let spec_a = if theme.is_light() {
            (110.0 * op) as u8
        } else {
            (26.0 * op) as u8
        };
        fill_rect(
            pixmap,
            card.x as f32 + radius,
            card.y as f32 + 1.0,
            (card.w as f32 - radius * 2.0).max(4.0),
            1.0,
            [255, 255, 255, spec_a],
        );

        stroke_round_rect(pixmap, card, radius, 1.3, with_alpha(theme.popup_border, a));
    } else {
        pixmap.fill(skia_color(theme.popup_bg));
        stroke_round_rect(pixmap, card, radius.min(8.0), 1.5, theme.popup_border);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_sparkline_card(
    pixmap: &mut Pixmap,
    renderer: &mut Renderer,
    r: Rect,
    scale: f32,
    fs: f32,
    title: &str,
    history: &[f32],
    color: [u8; 4],
    theme: &Theme,
) {
    let sp = |v: i32| (v as f32 * scale).round() as i32;
    fill_round_rect(pixmap, r, 6.0 * scale, theme.surface);
    renderer.draw_text(
        pixmap,
        title,
        r.x + sp(8),
        r.y + sp(4),
        r.w - sp(16),
        sp(16),
        fs - 2.0 * scale,
        theme.text_primary,
        true,
        false,
    );

    if history.len() < 2 {
        return;
    }
    let gx = r.x as f32 + 6.0 * scale;
    let gy = r.y as f32 + 22.0 * scale;
    let gw = (r.w as f32 - 12.0 * scale).max(12.0);
    let gh = (r.h as f32 - 27.0 * scale).max(10.0);
    let n = history.len();

    let mut line_pb = PathBuilder::new();
    let mut fill_pb = PathBuilder::new();
    for (i, &val) in history.iter().enumerate() {
        let x = gx + (i as f32 / (n - 1) as f32) * gw;
        let y = gy + gh * (1.0 - (val / 100.0).clamp(0.0, 1.0));
        if i == 0 {
            line_pb.move_to(x, y);
            fill_pb.move_to(x, gy + gh);
            fill_pb.line_to(x, y);
        } else {
            line_pb.line_to(x, y);
            fill_pb.line_to(x, y);
        }
    }
    fill_pb.line_to(gx + gw, gy + gh);
    fill_pb.close();

    if let Some(fp) = fill_pb.finish() {
        let mut paint = Paint::default();
        paint.set_color(skia_color(with_alpha(color, 55)));
        paint.anti_alias = true;
        pixmap.fill_path(&fp, &paint, FillRule::Winding, Transform::identity(), None);
    }
    if let Some(lp) = line_pb.finish() {
        let mut paint = Paint::default();
        paint.set_color(skia_color(color));
        paint.anti_alias = true;
        pixmap.stroke_path(
            &lp,
            &paint,
            &Stroke {
                width: 1.6 * scale,
                ..Stroke::default()
            },
            Transform::identity(),
            None,
        );
    }
}

fn format_rate(kbps: f32) -> String {
    if kbps >= 1024.0 {
        format!("{:.1} MB/s", kbps / 1024.0)
    } else if kbps >= 10.0 {
        format!("{:.0} KB/s", kbps)
    } else {
        format!("{:.1} KB/s", kbps)
    }
}

#[must_use]
pub fn launcher_categories() -> &'static [&'static str] {
    &["All", "Internet", "Development", "System", "Office", "Media", "Utilities"]
}

/// Filter launcher apps with full English + Chinese Pinyin initials & full-pinyin scoring!
#[must_use]
pub fn filter_launcher_indices(
    apps: &[DesktopApp],
    query: &str,
    category: Option<&str>,
) -> Vec<usize> {
    let q = query.trim().to_lowercase();
    let mut scored: Vec<(u32, usize)> = apps
        .iter()
        .enumerate()
        .filter_map(|(idx, a)| {
            if let Some(cat) = category {
                if cat != "All" && a.primary_category() != cat {
                    return None;
                }
            }
            if q.is_empty() {
                return Some((0, idx));
            }
            let best = [
                pinyin::score_match(&a.name, &q),
                pinyin::score_match(&a.id, &q).map(|s| s + 5),
                a.generic_name
                    .as_deref()
                    .and_then(|g| pinyin::score_match(g, &q))
                    .map(|s| s + 12),
                a.comment
                    .as_deref()
                    .and_then(|c| pinyin::score_match(c, &q))
                    .map(|s| s + 18),
            ]
            .into_iter()
            .flatten()
            .min()?;
            Some((best, idx))
        })
        .collect();
    if !q.is_empty() {
        scored.sort_by_key(|&(score, idx)| (score, apps[idx].name.to_lowercase()));
    }
    scored.into_iter().map(|(_, idx)| idx).collect()
}

/// Convenience slice-returning helper for tests and callers.
#[must_use]
pub fn filter_launcher_apps<'a>(
    apps: &'a [DesktopApp],
    query: &str,
    category: Option<&str>,
) -> Vec<&'a DesktopApp> {
    filter_launcher_indices(apps, query, category)
        .into_iter()
        .filter_map(|i| apps.get(i))
        .collect()
}

#[must_use]
pub fn window_menu_labels(
    minimized: bool,
    maximized: bool,
    above: bool,
    next_workspace_1based: u32,
) -> [String; 7] {
    [
        if minimized {
            "Restore Window".to_string()
        } else {
            "Focus Window".to_string()
        },
        if minimized {
            "Unminimize".to_string()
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
pub fn bar_menu_labels(
    position: PanelPosition,
    theme_name: &str,
    floating: bool,
    autohide: AutoHideMode,
    indicator_style: IndicatorStyle,
    height: u16,
) -> [String; 9] {
    let next_pos = match position {
        PanelPosition::Top => "Bottom",
        PanelPosition::Bottom => "Top",
    };
    [
        format!("Move Panel to {next_pos}"),
        format!("Theme: {theme_name} ▸"),
        format!("Auto-Hide: {autohide} ▸"),
        format!("Indicator: {indicator_style} ▸"),
        if floating {
            "✓ Floating Dock Style".to_string()
        } else {
            "Floating Dock Style".to_string()
        },
        format!("Height: {height}px   [ − ]  [ + ]"),
        "Refresh App Catalog".to_string(),
        "Reload Config".to_string(),
        "Quit Smooth Panel".to_string(),
    ]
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
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let rad = radius.clamp(0.0, (w / 2.0).min(h / 2.0));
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
    scale: f32,
    bg: [u8; 4],
    fg: [u8; 4],
) {
    let size = (r.w.min(r.h) - (6.0 * scale).round() as i32)
        .clamp((16.0 * scale).round() as i32, (24.0 * scale).round() as i32);
    let br = Rect::new(r.x + (r.w - size) / 2, r.y + (r.h - size) / 2, size, size);
    fill_round_rect(pixmap, br, 5.0 * scale, bg);
    let ch = name
        .chars()
        .next()
        .unwrap_or('A')
        .to_uppercase()
        .to_string();
    renderer.draw_text(
        pixmap,
        &ch,
        br.x,
        br.y,
        br.w,
        br.h,
        11.5 * scale,
        fg,
        true,
        true,
    );
}

fn draw_launcher_glyph(pixmap: &mut Pixmap, x: f32, y: f32, scale: f32, col: [u8; 4]) {
    let cell = (5.0 * scale).round().max(3.0) as i32;
    let step = 7.0 * scale;
    for row in 0..2 {
        for c in 0..2 {
            let rx = (x + c as f32 * step).round() as i32;
            let ry = (y + row as f32 * step).round() as i32;
            fill_round_rect(pixmap, Rect::new(rx, ry, cell, cell), 1.5 * scale, col);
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
    scale: f32,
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
                let bh = (4.0 + i as f32 * 3.5) * scale;
                let bx = cx - 6.5 * scale + i as f32 * 5.0 * scale;
                let by = cy + 6.0 * scale - bh;
                let c = if connected { col } else { theme.text_muted };
                fill_rect(pixmap, bx, by, 3.0 * scale, bh, c);
            }
        }
        NetworkKind::Ethernet => {
            stroke_round_rect(
                pixmap,
                Rect::new(
                    (cx - 7.0 * scale) as i32,
                    (cy - 6.0 * scale) as i32,
                    (14.0 * scale).round() as i32,
                    (11.0 * scale).round() as i32,
                ),
                2.5 * scale,
                1.5 * scale,
                col,
            );
            fill_rect(pixmap, cx - 4.0 * scale, cy - 3.0 * scale, 2.0 * scale, 3.0 * scale, col);
            fill_rect(pixmap, cx - 1.0 * scale, cy - 3.0 * scale, 2.0 * scale, 3.0 * scale, col);
            fill_rect(pixmap, cx + 2.0 * scale, cy - 3.0 * scale, 2.0 * scale, 3.0 * scale, col);
            fill_rect(pixmap, cx - 2.5 * scale, cy + 5.0 * scale, 5.0 * scale, 2.0 * scale, col);
        }
    }
}

fn draw_volume_icon(pixmap: &mut Pixmap, x: f32, y: f32, scale: f32, muted: bool, col: [u8; 4]) {
    let mut pb = PathBuilder::new();
    pb.move_to(x, y + 3.5 * scale);
    pb.line_to(x + 3.5 * scale, y + 3.5 * scale);
    pb.line_to(x + 7.5 * scale, y);
    pb.line_to(x + 7.5 * scale, y + 12.0 * scale);
    pb.line_to(x + 3.5 * scale, y + 8.5 * scale);
    pb.line_to(x, y + 8.5 * scale);
    pb.close();
    if let Some(path) = pb.finish() {
        let mut paint = Paint::default();
        paint.set_color(skia_color(col));
        paint.anti_alias = true;
        pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
    }
    if muted {
        let mut pb = PathBuilder::new();
        pb.move_to(x + 9.5 * scale, y + 3.0 * scale);
        pb.line_to(x + 13.5 * scale, y + 9.0 * scale);
        pb.move_to(x + 13.5 * scale, y + 3.0 * scale);
        pb.line_to(x + 9.5 * scale, y + 9.0 * scale);
        if let Some(path) = pb.finish() {
            let mut paint = Paint::default();
            paint.set_color(skia_color(col));
            paint.anti_alias = true;
            pixmap.stroke_path(
                &path,
                &paint,
                &Stroke {
                    width: 1.6 * scale,
                    ..Stroke::default()
                },
                Transform::identity(),
                None,
            );
        }
    } else {
        fill_rect(pixmap, x + 9.5 * scale, y + 4.0 * scale, 1.6 * scale, 4.0 * scale, col);
        fill_rect(pixmap, x + 12.0 * scale, y + 2.0 * scale, 1.6 * scale, 8.0 * scale, col);
    }
}

fn draw_battery_icon(pixmap: &mut Pixmap, x: f32, y: f32, scale: f32, percent: u8, col: [u8; 4]) {
    let body = Rect::new(
        x as i32,
        y as i32,
        (15.0 * scale).round() as i32,
        (10.0 * scale).round() as i32,
    );
    stroke_round_rect(pixmap, body, 2.0 * scale, 1.3 * scale, col);
    fill_rect(pixmap, x + 15.0 * scale, y + 3.0 * scale, 2.0 * scale, 4.0 * scale, col);
    let inner_w = (10.0 * scale * f32::from(percent) / 100.0).clamp(1.0, 10.0 * scale);
    fill_rect(pixmap, x + 2.5 * scale, y + 2.5 * scale, inner_w, 5.0 * scale, col);
}

fn draw_power_icon(pixmap: &mut Pixmap, r: Rect, scale: f32, col: [u8; 4]) {
    let cx = r.x as f32 + r.w as f32 / 2.0;
    let cy = r.y as f32 + r.h as f32 / 2.0;
    let rad = 5.5 * scale;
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
                width: 1.7 * scale,
                ..Stroke::default()
            },
            Transform::identity(),
            None,
        );
    }
    fill_rect(pixmap, cx - 0.9 * scale, cy - 7.0 * scale, 1.8 * scale, 6.0 * scale, col);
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
    use sp_core::telemetry::{AudioSink, BatteryInfo, NetworkInfo, ProcessUsage, VolumeInfo};

    #[test]
    fn renders_v03_bar_and_all_rich_popups_cleanly() {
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
                x: 100,
                y: 80,
                width: 900,
                height: 600,
                center_x: 550,
                center_y: 380,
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
                urgent: true,
                x: 200,
                y: 100,
                width: 800,
                height: 500,
                center_x: 600,
                center_y: 350,
                icon: None,
            },
        ];

        let apps: Vec<DesktopApp> = vec![
            DesktopApp {
                id: "firefox-esr".into(),
                name: "火狐浏览器".into(),
                generic_name: Some("Web Browser".into()),
                comment: Some("浏览互联网".into()),
                exec: "firefox-esr".into(),
                icon: None,
                categories: vec!["WebBrowser".into()],
                terminal: false,
                desktop_file: std::path::PathBuf::new(),
            },
            DesktopApp {
                id: "org.gnome.Terminal".into(),
                name: "终端".into(),
                generic_name: Some("Terminal".into()),
                comment: Some("使用命令行".into()),
                exec: "gnome-terminal".into(),
                icon: None,
                categories: vec!["TerminalEmulator".into()],
                terminal: false,
                desktop_file: std::path::PathBuf::new(),
            },
            DesktopApp {
                id: "org.gnome.Nautilus".into(),
                name: "文件管理器".into(),
                generic_name: Some("Files".into()),
                comment: Some("访问和整理文件".into()),
                exec: "nautilus".into(),
                icon: None,
                categories: vec!["FileManager".into()],
                terminal: false,
                desktop_file: std::path::PathBuf::new(),
            },
        ];

        // Verify Pinyin launcher search!
        let hits = filter_launcher_apps(&apps, "hh", None);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].name, "火狐浏览器");

        let sni = vec![SniItem {
            service: ":1.50".into(),
            object_path: "/StatusNotifierItem".into(),
            title: "Clash Verge".into(),
            tooltip: "Clash Verge — Rule Mode".into(),
            icon_name: None,
            icon: None,
        }];
        let custom = vec![CustomWidgetState {
            name: "weather".into(),
            text: "22°C".into(),
            tooltip: "Debian Weather".into(),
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
                kind: NetworkKind::Wifi,
                interface: "wlan0".into(),
                ipv4: Some("192.168.1.42".into()),
                ssid: Some("Debian-5G".into()),
                rx_kbps: 2480.0,
                tx_kbps: 312.0,
            },
            volume: Some(VolumeInfo {
                percent: 72,
                muted: false,
            }),
            uptime_secs: 12_340,
            cpu_history: vec![12.0, 18.0, 26.0, 42.0, 38.0, 29.0, 55.0, 48.0, 34.0],
            mem_history: vec![52.0, 53.0, 54.0, 56.0, 57.0, 58.0, 58.0, 58.0, 58.0],
            top_processes: vec![
                ProcessUsage { pid: 1201, name: "firefox-esr".into(), cpu_percent: 14.2, mem_mb: 1240.0 },
                ProcessUsage { pid: 2044, name: "rust-analyzer".into(), cpu_percent: 9.8, mem_mb: 840.0 },
                ProcessUsage { pid: 3102, name: "smooth-panel".into(), cpu_percent: 0.1, mem_mb: 14.0 },
            ],
            audio_sinks: vec![
                AudioSink { id: "42".into(), name: "Built-in Audio Stereo".into(), active: true },
                AudioSink { id: "58".into(), name: "HDMI / DisplayPort".into(), active: false },
            ],
        };

        let visible: Vec<u32> = desktop.visible_windows(false).into_iter().map(|w| w.id).collect();
        let layout = layout::compute(&LayoutInput {
            width: 1350,
            height: 38,
            scale: 1.0,
            config: &cfg,
            pinned_count: 2,
            workspace_count: desktop.workspace_count,
            window_ids: &visible,
            win_anim_widths: None,
            xembed_tray_count: 0,
            sni_tray_count: sni.len(),
            custom_widgets: &custom,
            has_battery: true,
            has_volume: true,
            clock_text_len: 16,
        });

        let mut renderer = Renderer::new();
        let bar = renderer.render_bar_to_pixmap(
            &layout,
            &cfg,
            &theme,
            &desktop,
            &apps,
            &apps[..2],
            &sni,
            &custom,
            &tel,
            "01-01 Fri 18:30",
            &HashMap::new(),
            false,
            BarAnimState {
                ws_pill: layout.workspaces.get(1).map(|(_, r)| (r.x as f32, r.w as f32)),
                time_secs: 0.4,
                drag_target: None,
            },
            true,
        );
        let cal = renderer.render_popup_to_pixmap(
            &PopupView::Calendar { year: 2027, month: 2, hover_nav: Some(1) },
            310,
            326,
            1.0,
            &apps,
            &tel,
            &theme,
            13,
            true,
        );
        let vol = renderer.render_popup_to_pixmap(
            &PopupView::VolumePopup { dragging: false, hover_sink: Some(1), hover_mute: false },
            286,
            240,
            1.0,
            &apps,
            &tel,
            &theme,
            13,
            true,
        );
        let sys = renderer.render_popup_to_pixmap(
            &PopupView::SysMonPopup,
            316,
            280,
            1.0,
            &apps,
            &tel,
            &theme,
            13,
            true,
        );
        let net = renderer.render_popup_to_pixmap(
            &PopupView::NetworkPopup,
            276,
            174,
            1.0,
            &apps,
            &tel,
            &theme,
            13,
            true,
        );
        assert_eq!(bar.width(), 1350);
        assert_eq!(cal.width(), 310);
        assert_eq!(vol.width(), 286);
        assert_eq!(sys.width(), 316);
        assert_eq!(net.width(), 276);

        if let Ok(dir) = std::env::var("SP_DUMP_PREVIEW_DIR") {
            let p = Path::new(&dir);
            let _ = save_pixmap_png(&bar, &p.join("v03-floating-bar.png"));
            let _ = save_pixmap_png(&cal, &p.join("v03-lunar-calendar.png"));
            let _ = save_pixmap_png(&vol, &p.join("v03-volume-popup.png"));
            let _ = save_pixmap_png(&sys, &p.join("v03-sysmon-popup.png"));
            let _ = save_pixmap_png(&net, &p.join("v03-network-popup.png"));
        }
    }
}
