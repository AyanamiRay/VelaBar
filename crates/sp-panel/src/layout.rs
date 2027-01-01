//! Responsive, modular, HiDPI-scaled horizontal layout & hit-testing for the taskbar.
//!
//! v0.3.0 upgrades:
//! - Reuses `BarLayout` `Vec` buffers in-place (`compute_into`) — zero steady-state allocations!
//! - Full HiDPI scaling (`scale: f32`) across padding, radii, icon slots, and font metrics.
//! - User-customizable module ordering across `modules_left`, `modules_center`, `modules_right`
//!   (including centered Clock, reordered system indicators, and user Custom Script Widgets).
//! - Smooth animated per-window button width support (`win_anim_widths`).

use std::collections::HashMap;

use sp_core::settings::PanelConfig;
use sp_core::widgets::CustomWidgetState;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    #[must_use]
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    #[must_use]
    pub const fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }

    #[must_use]
    pub const fn right(&self) -> i32 {
        self.x + self.w
    }

    #[must_use]
    pub const fn center_x(&self) -> i32 {
        self.x + self.w / 2
    }

    /// Return the bounding union of two rects (for dirty sub-rect accumulation).
    #[must_use]
    pub fn union(self, other: Self) -> Self {
        if self.w <= 0 || self.h <= 0 {
            return other;
        }
        if other.w <= 0 || other.h <= 0 {
            return self;
        }
        let x0 = self.x.min(other.x);
        let y0 = self.y.min(other.y);
        let x1 = self.right().max(other.right());
        let y1 = (self.y + self.h).max(other.y + other.h);
        Self::new(x0, y0, x1 - x0, y1 - y0)
    }

    /// Inflate rect uniformly on all sides (e.g. to include anti-aliased strokes/shadows).
    #[must_use]
    pub const fn inflate(self, pad: i32) -> Self {
        Self::new(self.x - pad, self.y - pad, self.w + pad * 2, self.h + pad * 2)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HitTarget {
    Launcher,
    PinnedApp(usize),
    Workspace(u32),
    Window(u32),
    SniItem(usize),
    CustomWidget(usize),
    SysMon,
    Network,
    Volume,
    Battery,
    Clock,
    Power,
}

#[derive(Debug, Clone)]
pub struct HitBox {
    pub rect: Rect,
    pub target: HitTarget,
}

/// Complete computed bar layout for one render frame (buffers reused across frames!).
#[derive(Debug, Clone, Default)]
pub struct BarLayout {
    pub width: i32,
    pub height: i32,
    pub scale: f32,
    pub launcher: Option<Rect>,
    pub pinned: Vec<Rect>,
    pub workspaces: Vec<(u32, Rect)>,
    pub windows: Vec<(u32, Rect)>,
    pub overflow_count: usize,
    /// Target natural width per window button (used by smooth width animation).
    pub target_window_width: f32,
    /// Outer background pill enclosing both SNI and XEmbed tray icons.
    pub tray_pill: Option<Rect>,
    /// Sub-area reserved for X11 XEmbed reparented tray windows.
    pub xembed_tray_area: Option<Rect>,
    /// Rendered D-Bus SNI (AppIndicator) tray icons.
    pub sni_items: Vec<(usize, Rect)>,
    /// Rendered user custom script widget pills `(index_in_states, rect)`.
    pub custom_widgets: Vec<(usize, Rect)>,
    pub sysmon: Option<Rect>,
    pub network: Option<Rect>,
    pub volume: Option<Rect>,
    pub battery: Option<Rect>,
    pub clock: Option<Rect>,
    pub power: Option<Rect>,
    pub hits: Vec<HitBox>,
}

impl BarLayout {
    #[must_use]
    pub fn hit_test(&self, x: i32, y: i32) -> Option<HitTarget> {
        self.hits
            .iter()
            .find(|h| h.rect.contains(x, y))
            .map(|h| h.target)
    }

    /// Return the bounding rect of a given `HitTarget` (used for tooltip anchoring & dirty rects).
    #[must_use]
    pub fn rect_of(&self, target: HitTarget) -> Option<Rect> {
        self.hits
            .iter()
            .find(|h| h.target == target)
            .map(|h| h.rect)
    }

    fn clear_in_place(&mut self) {
        self.launcher = None;
        self.pinned.clear();
        self.workspaces.clear();
        self.windows.clear();
        self.overflow_count = 0;
        self.target_window_width = 0.0;
        self.tray_pill = None;
        self.xembed_tray_area = None;
        self.sni_items.clear();
        self.custom_widgets.clear();
        self.sysmon = None;
        self.network = None;
        self.volume = None;
        self.battery = None;
        self.clock = None;
        self.power = None;
        self.hits.clear();
    }
}

/// Inputs required to compute the bar layout.
pub struct LayoutInput<'a> {
    pub width: i32,
    pub height: i32,
    pub scale: f32,
    pub config: &'a PanelConfig,
    pub pinned_count: usize,
    pub workspace_count: u32,
    pub window_ids: &'a [u32],
    pub win_anim_widths: Option<&'a HashMap<u32, f32>>,
    pub xembed_tray_count: usize,
    pub sni_tray_count: usize,
    pub custom_widgets: &'a [CustomWidgetState],
    pub has_battery: bool,
    pub has_volume: bool,
    pub clock_text_len: usize,
}

#[inline]
fn spx(logical: i32, scale: f32) -> i32 {
    (logical as f32 * scale).round().max(1.0) as i32
}

/// Compute a fresh `BarLayout` (convenience wrapper for tests & one-shot renders).
#[must_use]
pub fn compute(input: &LayoutInput<'_>) -> BarLayout {
    let mut out = BarLayout::default();
    compute_into(input, &mut out);
    out
}

/// Compute layout directly into an existing `BarLayout`, reusing all heap allocations.
pub fn compute_into(input: &LayoutInput<'_>, out: &mut BarLayout) {
    out.clear_in_place();
    let scale = input.scale.clamp(0.75, 3.0);
    let w = input.width.max(320);
    let h = input.height.max(24);
    out.width = w;
    out.height = h;
    out.scale = scale;

    let pad_y = spx(4, scale);
    let item_h = (h - pad_y * 2).max(18);
    let gap = spx(6, scale);
    let edge_pad = spx(8, scale);

    // 1. LEFT ZONE: pack configured modules left-to-right
    let mut left_x = edge_pad;
    let mut placed_windows = false;
    for raw_mod in &input.config.modules_left {
        let m = raw_mod.trim();
        if m.eq_ignore_ascii_case("windows") {
            continue; // windows always laid out after fixed left/right bounds are known
        }
        let width_used = measure_module(m, input, scale, item_h, w);
        if width_used > 0 {
            place_module(m, left_x, pad_y, item_h, width_used, scale, input, out);
            left_x += width_used + gap;
        }
    }

    // 2. RIGHT ZONE: measure and pack configured modules right-to-left (preserving visual L->R order)
    let mut right_specs: Vec<(&str, i32)> = Vec::new();
    for raw_mod in &input.config.modules_right {
        let m = raw_mod.trim();
        if m.eq_ignore_ascii_case("windows") {
            continue;
        }
        let mw = measure_module(m, input, scale, item_h, w);
        if mw > 0 {
            right_specs.push((m, mw));
        }
    }
    let mut right_x = w - edge_pad;
    for &(m, mw) in right_specs.iter().rev() {
        let x = right_x - mw;
        place_module(m, x, pad_y, item_h, mw, scale, input, out);
        right_x = x - gap;
    }

    // 3. CENTER ZONE: lay out fixed center modules (e.g. centered clock) + expanding windows
    let center_has_windows = input
        .config
        .modules_center
        .iter()
        .any(|m| m.trim().eq_ignore_ascii_case("windows"))
        || input
            .config
            .modules_left
            .iter()
            .any(|m| m.trim().eq_ignore_ascii_case("windows"))
        || input
            .config
            .modules_right
            .iter()
            .any(|m| m.trim().eq_ignore_ascii_case("windows"));

    let mut fixed_center: Vec<(&str, i32)> = Vec::new();
    for raw_mod in &input.config.modules_center {
        let m = raw_mod.trim();
        if m.eq_ignore_ascii_case("windows") {
            continue;
        }
        let mw = measure_module(m, input, scale, item_h, w);
        if mw > 0 {
            fixed_center.push((m, mw));
        }
    }

    let fixed_center_w: i32 = fixed_center.iter().map(|(_, mw)| *mw).sum::<i32>()
        + if fixed_center.len() > 1 {
            (fixed_center.len() as i32 - 1) * gap
        } else {
            0
        };

    let avail_center = (right_x - left_x - spx(8, scale)).max(0);
    if !fixed_center.is_empty() && !center_has_windows {
        // Truly centered on the bar (clamped inside [left_x, right_x])
        let ideal_x = (w - fixed_center_w) / 2;
        let mut cx = ideal_x.clamp(left_x + 4, (right_x - fixed_center_w).max(left_x + 4));
        for (m, mw) in fixed_center {
            place_module(m, cx, pad_y, item_h, mw, scale, input, out);
            cx += mw + gap;
        }
    } else {
        // Place any fixed center modules (like clock) on the right side of the center strip,
        // and let open windows expand cleanly across the remaining center space.
        let mut win_right = right_x;
        if !fixed_center.is_empty() && fixed_center_w < avail_center {
            let mut cx = right_x - fixed_center_w;
            win_right = cx - gap;
            for (m, mw) in fixed_center {
                place_module(m, cx, pad_y, item_h, mw, scale, input, out);
                cx += mw + gap;
            }
        }
        if center_has_windows {
            place_windows(left_x, win_right, pad_y, item_h, scale, input, out);
            placed_windows = true;
        }
    }
    let _ = placed_windows;
}

fn measure_module(
    module: &str,
    input: &LayoutInput<'_>,
    scale: f32,
    item_h: i32,
    bar_w: i32,
) -> i32 {
    if let Some(name) = module.strip_prefix("custom:") {
        if let Some(st) = input.custom_widgets.iter().find(|c| c.name == name) {
            return measure_custom_pill(st, input.config.font_size, scale);
        }
        return 0;
    }

    match module.to_ascii_lowercase().as_str() {
        "launcher" => spx(78, scale),
        "pinned" => {
            let count = input.pinned_count.min(8) as i32;
            if count == 0 {
                0
            } else {
                let pin_size = item_h.clamp(spx(24, scale), spx(34, scale));
                let step_gap = spx(4, scale);
                count * pin_size + (count - 1) * step_gap
            }
        }
        "workspaces" => {
            if !input.config.show_workspaces || input.workspace_count == 0 {
                0
            } else {
                let count = input.workspace_count.min(10) as i32;
                let ws_w = spx(28, scale);
                let step_gap = spx(3, scale);
                count * ws_w + (count - 1) * step_gap
            }
        }
        "tray" => {
            let total = input.xembed_tray_count + input.sni_tray_count;
            if !input.config.show_tray || total == 0 {
                0
            } else {
                let slot = spx(24, scale);
                let shown = total.min(8) as i32;
                (shown * slot + spx(8, scale)).min(spx(210, scale))
            }
        }
        "custom" => {
            if input.custom_widgets.is_empty() {
                0
            } else {
                let step_gap = spx(4, scale);
                let sum: i32 = input
                    .custom_widgets
                    .iter()
                    .take(4)
                    .map(|c| measure_custom_pill(c, input.config.font_size, scale))
                    .sum();
                sum + (input.custom_widgets.len().min(4).saturating_sub(1) as i32) * step_gap
            }
        }
        "sysmon" if input.config.show_sysmon && bar_w >= spx(720, scale) => spx(98, scale),
        "network" if input.config.show_network => spx(34, scale),
        "volume" if input.config.show_volume && input.has_volume => spx(60, scale),
        "battery" if input.config.show_battery && input.has_battery => spx(62, scale),
        "clock" => {
            let char_px = ((f32::from(input.config.font_size) * scale) * 0.62).round() as i32;
            ((input.clock_text_len as i32) * char_px + spx(22, scale))
                .clamp(spx(92, scale), spx(240, scale))
        }
        "power" if input.config.show_power => item_h.clamp(spx(26, scale), spx(34, scale)),
        _ => 0,
    }
}

fn measure_custom_pill(st: &CustomWidgetState, font_size: u16, scale: f32) -> i32 {
    let chars = st.text.chars().count() as i32;
    let char_px = ((f32::from(font_size) * scale) * 0.62).round() as i32;
    (chars * char_px + spx(18, scale)).clamp(spx(42, scale), spx(180, scale))
}

#[allow(clippy::too_many_arguments)]
fn place_module(
    module: &str,
    x: i32,
    pad_y: i32,
    item_h: i32,
    width: i32,
    scale: f32,
    input: &LayoutInput<'_>,
    out: &mut BarLayout,
) {
    if let Some(name) = module.strip_prefix("custom:") {
        if let Some((idx, _)) = input
            .custom_widgets
            .iter()
            .enumerate()
            .find(|(_, c)| c.name == name)
        {
            let r = Rect::new(x, pad_y, width, item_h);
            out.custom_widgets.push((idx, r));
            out.hits.push(HitBox {
                rect: r,
                target: HitTarget::CustomWidget(idx),
            });
        }
        return;
    }

    match module.to_ascii_lowercase().as_str() {
        "launcher" => {
            let r = Rect::new(x, pad_y, width, item_h);
            out.launcher = Some(r);
            out.hits.push(HitBox {
                rect: r,
                target: HitTarget::Launcher,
            });
        }
        "pinned" => {
            let pin_size = item_h.clamp(spx(24, scale), spx(34, scale));
            let step_gap = spx(4, scale);
            let mut cx = x;
            for idx in 0..input.pinned_count.min(8) {
                let r = Rect::new(cx, pad_y, pin_size, item_h);
                out.pinned.push(r);
                out.hits.push(HitBox {
                    rect: r,
                    target: HitTarget::PinnedApp(idx),
                });
                cx = r.right() + step_gap;
            }
        }
        "workspaces" => {
            let ws_w = spx(28, scale);
            let step_gap = spx(3, scale);
            let mut cx = x;
            for idx in 0..input.workspace_count.min(10) {
                let r = Rect::new(cx, pad_y, ws_w, item_h);
                out.workspaces.push((idx, r));
                out.hits.push(HitBox {
                    rect: r,
                    target: HitTarget::Workspace(idx),
                });
                cx = r.right() + step_gap;
            }
        }
        "tray" => {
            let slot = spx(24, scale);
            let sni_shown = input.sni_tray_count.min(8);
            let xembed_shown = input
                .xembed_tray_count
                .min(8usize.saturating_sub(sni_shown));
            let pill = Rect::new(x, pad_y, width, item_h);
            out.tray_pill = Some(pill);
            let mut cursor_x = pill.x + spx(4, scale);
            for idx in 0..sni_shown {
                let sr = Rect::new(cursor_x, pad_y, slot, item_h);
                out.sni_items.push((idx, sr));
                out.hits.push(HitBox {
                    rect: sr,
                    target: HitTarget::SniItem(idx),
                });
                cursor_x += slot;
            }
            if xembed_shown > 0 {
                out.xembed_tray_area = Some(Rect::new(
                    cursor_x,
                    pad_y,
                    (pill.right() - cursor_x).max(0),
                    item_h,
                ));
            }
        }
        "custom" => {
            let step_gap = spx(4, scale);
            let mut cx = x;
            for (idx, st) in input.custom_widgets.iter().enumerate().take(4) {
                let cw = measure_custom_pill(st, input.config.font_size, scale);
                let r = Rect::new(cx, pad_y, cw, item_h);
                out.custom_widgets.push((idx, r));
                out.hits.push(HitBox {
                    rect: r,
                    target: HitTarget::CustomWidget(idx),
                });
                cx = r.right() + step_gap;
            }
        }
        "sysmon" => {
            let r = Rect::new(x, pad_y, width, item_h);
            out.sysmon = Some(r);
            out.hits.push(HitBox {
                rect: r,
                target: HitTarget::SysMon,
            });
        }
        "network" => {
            let r = Rect::new(x, pad_y, width, item_h);
            out.network = Some(r);
            out.hits.push(HitBox {
                rect: r,
                target: HitTarget::Network,
            });
        }
        "volume" => {
            let r = Rect::new(x, pad_y, width, item_h);
            out.volume = Some(r);
            out.hits.push(HitBox {
                rect: r,
                target: HitTarget::Volume,
            });
        }
        "battery" => {
            let r = Rect::new(x, pad_y, width, item_h);
            out.battery = Some(r);
            out.hits.push(HitBox {
                rect: r,
                target: HitTarget::Battery,
            });
        }
        "clock" => {
            let r = Rect::new(x, pad_y, width, item_h);
            out.clock = Some(r);
            out.hits.push(HitBox {
                rect: r,
                target: HitTarget::Clock,
            });
        }
        "power" => {
            let r = Rect::new(x, pad_y, width, item_h);
            out.power = Some(r);
            out.hits.push(HitBox {
                rect: r,
                target: HitTarget::Power,
            });
        }
        _ => {}
    }
}

fn place_windows(
    left_x: i32,
    right_x: i32,
    pad_y: i32,
    item_h: i32,
    scale: f32,
    input: &LayoutInput<'_>,
    out: &mut BarLayout,
) {
    let avail = (right_x - left_x - spx(8, scale)).max(0);
    if input.window_ids.is_empty() || avail < spx(60, scale) {
        return;
    }

    let win_gap = spx(5, scale);
    let max_w = spx(i32::from(input.config.max_window_width), scale);
    let min_w = spx(88, scale);

    let max_fit = ((avail + win_gap) / (min_w + win_gap)).max(1) as usize;
    let visible = input.window_ids.len().min(max_fit);
    out.overflow_count = input.window_ids.len().saturating_sub(visible);

    let effective_avail = if out.overflow_count > 0 {
        (avail - spx(38, scale)).max(min_w)
    } else {
        avail
    };
    let vis_i32 = visible as i32;
    let each_w = ((effective_avail - (vis_i32 - 1) * win_gap) / vis_i32).clamp(min_w, max_w);
    out.target_window_width = each_w as f32;

    let mut wx = left_x + spx(4, scale);
    for &wid in input.window_ids.iter().take(visible) {
        let animated_w = input
            .win_anim_widths
            .and_then(|m| m.get(&wid).copied())
            .map(|aw| (aw.round() as i32).clamp(spx(24, scale), each_w))
            .unwrap_or(each_w);
        let clamped_w = animated_w.min((right_x - wx).max(0));
        if clamped_w < spx(20, scale) {
            break;
        }
        let r = Rect::new(wx, pad_y, clamped_w, item_h);
        out.windows.push((wid, r));
        out.hits.push(HitBox {
            rect: r,
            target: HitTarget::Window(wid),
        });
        wx = r.right() + win_gap;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_never_overlap_right_widgets_even_with_many_open() {
        let cfg = PanelConfig::default();
        let ids: Vec<u32> = (1..=30).collect();
        let custom = vec![CustomWidgetState {
            name: "gpu".into(),
            text: "GPU 42C".into(),
            tooltip: "GPU".into(),
        }];
        let layout = compute(&LayoutInput {
            width: 1280,
            height: 36,
            scale: 1.0,
            config: &cfg,
            pinned_count: 3,
            workspace_count: 4,
            window_ids: &ids,
            win_anim_widths: None,
            xembed_tray_count: 2,
            sni_tray_count: 2,
            custom_widgets: &custom,
            has_battery: true,
            has_volume: true,
            clock_text_len: 16,
        });
        let right_edge = layout.tray_pill.unwrap().x;
        for (_, r) in &layout.windows {
            assert!(
                r.right() <= right_edge,
                "window {r:?} overlapped right zone at {right_edge}"
            );
        }
        assert!(layout.overflow_count > 0);
        assert_eq!(layout.sni_items.len(), 2);
        assert_eq!(layout.custom_widgets.len(), 1);
        assert!(layout.xembed_tray_area.is_some());
        let l = layout.launcher.unwrap();
        assert_eq!(layout.hit_test(l.x + 5, l.y + 5), Some(HitTarget::Launcher));
    }

    #[test]
    fn centered_clock_and_hidpi_scale_compute_cleanly() {
        let cfg = PanelConfig {
            modules_center: vec!["clock".into()],
            modules_right: vec!["sysmon".into(), "power".into()],
            ..PanelConfig::default()
        };
        let layout = compute(&LayoutInput {
            width: 2560,
            height: 54,
            scale: 1.5,
            config: &cfg,
            pinned_count: 2,
            workspace_count: 4,
            window_ids: &[],
            win_anim_widths: None,
            xembed_tray_count: 0,
            sni_tray_count: 0,
            custom_widgets: &[],
            has_battery: false,
            has_volume: false,
            clock_text_len: 15,
        });
        let clk = layout.clock.unwrap();
        // Centered near 1280
        assert!((clk.center_x() - 1280).abs() < 20, "clock={clk:?}");
    }
}
