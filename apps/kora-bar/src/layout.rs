//! Adaptive `bar | floating | islands` geometry engine & Display-Diff render gate.
//!
//! Handles:
//! - Ultrawide `max_width` centering (`>= 2560px`)
//! - Compact portrait degradation (`< 1000px`)
//! - Notch safe-area avoidance (`notch_safe_area_px`)
//! - Empty-center island collapse when no windows or media are present
//! - Zero-wake Display-Diff hashing (`0 Hz` redraw when displayed content is unchanged)

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use kora_draw::Rect;
use kora_ipc::ProgressState;

use crate::config::{BarConfig, BarStyle};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ShellTaskIndicator {
    pub title: String,
    pub percent: u8,
    pub state: ProgressState,
}

/// Complete immutable snapshot of everything visibly drawn on `KoraBar`.
/// Hashing this struct powers our Display-Diff render gate (`0` redundant frames!).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BarDisplayModel {
    pub width: i32,
    pub height: i32,
    pub workspaces: Vec<(String, bool)>,
    pub active_window_title: Option<String>,
    pub mpris_title: Option<String>,
    pub shell_progress: Option<ShellTaskIndicator>,
    pub clock_label: String,
    pub lunar_label: Option<String>,
    pub cpu_pct: u8,
    pub mem_pct: u8,
    pub volume_pct: u8,
    pub muted: bool,
    pub battery_pct: Option<u8>,
    pub screencast_active: bool,
    pub caffeine_active: bool,
    pub dnd_active: bool,
    pub pomodoro_secs_left: Option<u32>,
    pub ssh_active_count: u16,
    pub widget_texts: Vec<String>,
}

impl BarDisplayModel {
    #[must_use]
    pub fn diff_hash(&self) -> u64 {
        let mut h = DefaultHasher::new();
        self.hash(&mut h);
        h.finish()
    }
}

/// Computed geometric zones for a single frame of `KoraBar`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BarLayout {
    pub container: Rect,
    pub left_island: Rect,
    pub center_island: Option<Rect>,
    pub right_island: Rect,
    pub compact_mode: bool,
    pub outer_radius: i32,
    pub inner_radius: i32,
}

impl BarLayout {
    /// Compute adaptive geometry for `screen_w × bar_h` according to `BarConfig` and active content.
    #[must_use]
    pub fn compute(cfg: &BarConfig, screen_w: i32, model: &BarDisplayModel) -> Self {
        let bar_h = (cfg.height_px as i32).clamp(28, 56);
        let compact_mode = screen_w < 1000;

        let margin_x = match cfg.style {
            BarStyle::Bar => 0,
            BarStyle::Floating | BarStyle::Islands => 10,
        };
        let eff_w = (screen_w - margin_x * 2)
            .min(cfg.max_width_px as i32)
            .max(320);
        let origin_x = (screen_w - eff_w) / 2;
        let container = Rect::new(origin_x, 0, eff_w, bar_h);

        let outer_radius = match cfg.style {
            BarStyle::Bar => 0,
            BarStyle::Floating => 12,
            BarStyle::Islands => 14,
        };
        let inner_radius = (outer_radius - 4).max(4);

        let left_w = if compact_mode {
            (eff_w * 38) / 100
        } else {
            ((eff_w * 28 + 99) / 100).clamp(180, 420)
        };
        let right_w = if compact_mode {
            (eff_w * 48) / 100
        } else {
            ((eff_w * 34 + 99) / 100).clamp(240, 560)
        };

        let left_island = Rect::new(origin_x, 2, left_w, bar_h - 4);
        let right_island = Rect::new(origin_x + eff_w - right_w, 2, right_w, bar_h - 4);

        let has_center_content = model.active_window_title.is_some()
            || model.mpris_title.is_some()
            || model.shell_progress.is_some();

        // Collapse center island completely when idle or blocked by a display notch
        let gap_start = left_island.right() + 12;
        let gap_end = right_island.x - 12;
        let avail_center = gap_end - gap_start;

        let center_island = if has_center_content && !compact_mode && avail_center >= 140 {
            let max_c = avail_center.min(540);
            let mut cx = origin_x + (eff_w - max_c) / 2;
            // Respect notch safe area if configured
            if cfg.notch_safe_area_px > 0 {
                let notch_half = (cfg.notch_safe_area_px as i32) / 2;
                let screen_mid = screen_w / 2;
                if cx < screen_mid + notch_half && cx + max_c > screen_mid - notch_half {
                    cx = (screen_mid + notch_half + 8).min(gap_end - max_c);
                }
            }
            cx = cx.clamp(gap_start, (gap_end - max_c).max(gap_start));
            Some(Rect::new(cx, 2, max_c, bar_h - 4))
        } else {
            None
        };

        Self {
            container,
            left_island,
            center_island,
            right_island,
            compact_mode,
            outer_radius,
            inner_radius,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_model(with_window: bool) -> BarDisplayModel {
        BarDisplayModel {
            width: 1920,
            height: 38,
            workspaces: vec![("1".into(), true), ("2".into(), false)],
            active_window_title: with_window.then(|| "KoraShell — prod-web".into()),
            mpris_title: None,
            shell_progress: None,
            clock_label: "14:30".into(),
            lunar_label: Some("冬月廿五".into()),
            cpu_pct: 12,
            mem_pct: 38,
            volume_pct: 65,
            muted: false,
            battery_pct: Some(88),
            screencast_active: false,
            caffeine_active: false,
            dnd_active: false,
            pomodoro_secs_left: None,
            ssh_active_count: 1,
            widget_texts: Vec::new(),
        }
    }

    #[test]
    fn center_island_collapses_when_empty_and_expands_when_active() {
        let cfg = BarConfig::default();
        let empty_layout = BarLayout::compute(&cfg, 1920, &sample_model(false));
        assert!(empty_layout.center_island.is_none());

        let active_layout = BarLayout::compute(&cfg, 1920, &sample_model(true));
        assert!(active_layout.center_island.is_some());
    }

    #[test]
    fn ultrawide_centering_and_portrait_compact_mode() {
        let cfg = BarConfig::default();
        let ultra = BarLayout::compute(&cfg, 3840, &sample_model(true));
        assert_eq!(ultra.container.w, cfg.max_width_px as i32);
        assert!(ultra.container.x > 0);
        assert!(!ultra.compact_mode);

        let portrait = BarLayout::compute(&cfg, 800, &sample_model(true));
        assert!(portrait.compact_mode);
        assert!(portrait.center_island.is_none());
    }
}
