//! Responsive horizontal layout & hit-testing for the taskbar bar.
//!
//! Supports both XEmbed tray icons and D-Bus SNI (AppIndicator) tray icons side by side.

use sp_core::settings::PanelConfig;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HitTarget {
    Launcher,
    PinnedApp(usize),
    Workspace(u32),
    Window(u32),
    SniItem(usize),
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

/// Complete computed bar layout for one render frame.
#[derive(Debug, Clone)]
pub struct BarLayout {
    pub width: i32,
    pub height: i32,
    pub launcher: Rect,
    pub pinned: Vec<Rect>,
    pub workspaces: Vec<(u32, Rect)>,
    pub windows: Vec<(u32, Rect)>,
    pub overflow_count: usize,
    /// Outer background pill enclosing both SNI and XEmbed tray icons.
    pub tray_pill: Option<Rect>,
    /// Sub-area reserved for X11 XEmbed reparented tray windows.
    pub xembed_tray_area: Option<Rect>,
    /// Rendered D-Bus SNI (AppIndicator) tray icons.
    pub sni_items: Vec<(usize, Rect)>,
    pub sysmon: Option<Rect>,
    pub network: Option<Rect>,
    pub volume: Option<Rect>,
    pub battery: Option<Rect>,
    pub clock: Rect,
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

    /// Return the bounding rect of a given `HitTarget` (used for tooltip anchoring).
    #[must_use]
    pub fn rect_of(&self, target: HitTarget) -> Option<Rect> {
        self.hits
            .iter()
            .find(|h| h.target == target)
            .map(|h| h.rect)
    }
}

/// Inputs required to compute the bar layout.
pub struct LayoutInput<'a> {
    pub width: i32,
    pub height: i32,
    pub config: &'a PanelConfig,
    pub pinned_count: usize,
    pub workspace_count: u32,
    pub window_ids: &'a [u32],
    pub xembed_tray_count: usize,
    pub sni_tray_count: usize,
    pub has_battery: bool,
    pub has_volume: bool,
    pub clock_text_len: usize,
}

#[must_use]
pub fn compute(input: &LayoutInput<'_>) -> BarLayout {
    let w = input.width.max(320);
    let h = input.height.max(24);
    let pad_y = 4;
    let item_h = (h - pad_y * 2).max(18);
    let gap = 6;
    let mut hits = Vec::new();

    // ---- LEFT ZONE: Launcher -> Pinned Apps -> Workspaces ----
    let mut left_x = 8;

    let launcher_w = 78;
    let launcher = Rect::new(left_x, pad_y, launcher_w, item_h);
    hits.push(HitBox {
        rect: launcher,
        target: HitTarget::Launcher,
    });
    left_x = launcher.right() + gap;

    let mut pinned = Vec::with_capacity(input.pinned_count);
    let pin_size = item_h.clamp(24, 34);
    for idx in 0..input.pinned_count.min(8) {
        let r = Rect::new(left_x, pad_y, pin_size, item_h);
        pinned.push(r);
        hits.push(HitBox {
            rect: r,
            target: HitTarget::PinnedApp(idx),
        });
        left_x = r.right() + 4;
    }
    if !pinned.is_empty() {
        left_x += 4;
    }

    let mut workspaces = Vec::new();
    if input.config.show_workspaces && input.workspace_count > 0 {
        let ws_count = input.workspace_count.min(10);
        let ws_w = 28;
        for idx in 0..ws_count {
            let r = Rect::new(left_x, pad_y, ws_w, item_h);
            workspaces.push((idx, r));
            hits.push(HitBox {
                rect: r,
                target: HitTarget::Workspace(idx),
            });
            left_x = r.right() + 3;
        }
        left_x += 6;
    }

    // ---- RIGHT ZONE (packed right-to-left) ----
    let mut right_x = w - 8;

    let power = if input.config.show_power {
        let pw = item_h.clamp(26, 34);
        let r = Rect::new(right_x - pw, pad_y, pw, item_h);
        hits.push(HitBox {
            rect: r,
            target: HitTarget::Power,
        });
        right_x = r.x - gap;
        Some(r)
    } else {
        None
    };

    let char_px = (i32::from(input.config.font_size) * 62) / 100;
    let clock_w = ((input.clock_text_len as i32) * char_px + 22).clamp(92, 220);
    let clock = Rect::new(right_x - clock_w, pad_y, clock_w, item_h);
    hits.push(HitBox {
        rect: clock,
        target: HitTarget::Clock,
    });
    right_x = clock.x - gap;

    let battery = if input.config.show_battery && input.has_battery {
        let bw = 62;
        let r = Rect::new(right_x - bw, pad_y, bw, item_h);
        hits.push(HitBox {
            rect: r,
            target: HitTarget::Battery,
        });
        right_x = r.x - 4;
        Some(r)
    } else {
        None
    };

    let volume = if input.config.show_volume && input.has_volume {
        let vw = 60;
        let r = Rect::new(right_x - vw, pad_y, vw, item_h);
        hits.push(HitBox {
            rect: r,
            target: HitTarget::Volume,
        });
        right_x = r.x - 4;
        Some(r)
    } else {
        None
    };

    let network = if input.config.show_network {
        let nw = 34;
        let r = Rect::new(right_x - nw, pad_y, nw, item_h);
        hits.push(HitBox {
            rect: r,
            target: HitTarget::Network,
        });
        right_x = r.x - 4;
        Some(r)
    } else {
        None
    };

    let sysmon = if input.config.show_sysmon && w >= 720 {
        let sw = 98;
        let r = Rect::new(right_x - sw, pad_y, sw, item_h);
        hits.push(HitBox {
            rect: r,
            target: HitTarget::SysMon,
        });
        right_x = r.x - gap;
        Some(r)
    } else {
        None
    };

    // Tray pill: hosts D-Bus SNI icons + XEmbed reparented icons seamlessly together
    let mut tray_pill = None;
    let mut xembed_tray_area = None;
    let mut sni_items = Vec::new();
    let total_tray = input.xembed_tray_count + input.sni_tray_count;
    if input.config.show_tray && total_tray > 0 {
        let slot = 24;
        let sni_shown = input.sni_tray_count.min(8);
        let xembed_shown = input.xembed_tray_count.min(8usize.saturating_sub(sni_shown));
        let total_w = ((sni_shown + xembed_shown) as i32 * slot + 8).min(210);
        let pill = Rect::new(right_x - total_w, pad_y, total_w, item_h);
        tray_pill = Some(pill);

        let mut cursor_x = pill.x + 4;
        for idx in 0..sni_shown {
            let sr = Rect::new(cursor_x, pad_y, slot, item_h);
            sni_items.push((idx, sr));
            hits.push(HitBox {
                rect: sr,
                target: HitTarget::SniItem(idx),
            });
            cursor_x += slot;
        }
        if xembed_shown > 0 {
            xembed_tray_area = Some(Rect::new(
                cursor_x,
                pad_y,
                (pill.right() - cursor_x).max(0),
                item_h,
            ));
        }
        right_x = pill.x - gap;
    }

    // ---- CENTER ZONE: Open Window Taskbar Buttons ----
    let avail = (right_x - left_x - 8).max(0);
    let mut windows = Vec::new();
    let mut overflow_count = 0usize;

    if !input.window_ids.is_empty() && avail >= 60 {
        let win_gap = 5;
        let max_w = i32::from(input.config.max_window_width);
        let min_w = 88;

        let max_fit = ((avail + win_gap) / (min_w + win_gap)).max(1) as usize;
        let visible = input.window_ids.len().min(max_fit);
        overflow_count = input.window_ids.len().saturating_sub(visible);

        let effective_avail = if overflow_count > 0 {
            (avail - 38).max(min_w)
        } else {
            avail
        };
        let vis_i32 = visible as i32;
        let each_w = ((effective_avail - (vis_i32 - 1) * win_gap) / vis_i32).clamp(min_w, max_w);

        let mut wx = left_x + 4;
        for &wid in input.window_ids.iter().take(visible) {
            let r = Rect::new(wx, pad_y, each_w, item_h);
            windows.push((wid, r));
            hits.push(HitBox {
                rect: r,
                target: HitTarget::Window(wid),
            });
            wx = r.right() + win_gap;
        }
    }

    BarLayout {
        width: w,
        height: h,
        launcher,
        pinned,
        workspaces,
        windows,
        overflow_count,
        tray_pill,
        xembed_tray_area,
        sni_items,
        sysmon,
        network,
        volume,
        battery,
        clock,
        power,
        hits,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_never_overlap_right_widgets_even_with_many_open() {
        let cfg = PanelConfig::default();
        let ids: Vec<u32> = (1..=30).collect();
        let layout = compute(&LayoutInput {
            width: 1280,
            height: 36,
            config: &cfg,
            pinned_count: 3,
            workspace_count: 4,
            window_ids: &ids,
            xembed_tray_count: 2,
            sni_tray_count: 2,
            has_battery: true,
            has_volume: true,
            clock_text_len: 16,
        });
        let right_edge = layout.tray_pill.unwrap().x;
        for (_, r) in &layout.windows {
            assert!(r.right() <= right_edge, "window {r:?} overlapped right zone at {right_edge}");
        }
        assert!(layout.overflow_count > 0);
        assert_eq!(layout.sni_items.len(), 2);
        assert!(layout.xembed_tray_area.is_some());
        assert_eq!(layout.hit_test(layout.launcher.x + 5, layout.launcher.y + 5), Some(HitTarget::Launcher));
    }
}
