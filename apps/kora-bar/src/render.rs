//! Premultiplied `ARGB8888` frame renderer for `KoraBar` backed by `kora-draw` + `ShmBufferSlot`.

use kora_draw::canvas::{CornerMaskTable, UiGlyph};
use kora_draw::glyph_atlas::GlyphAtlas;
use kora_draw::Rect;
use kora_ipc::ProgressState;
use kora_theme::palette::KoraTheme;
use kora_wl::ShmBufferSlot;

use crate::config::{BarConfig, BarStyle};
use crate::layout::{BarDisplayModel, BarLayout};

/// Render `KoraBar` into `slot` only when `model.diff_hash()` differs from `last_hash`.
/// Returns `Some(new_hash)` if a frame was rendered, or `None` when skipped (`0%` idle CPU).
pub fn render_bar_if_dirty(
    slot: &mut ShmBufferSlot,
    corners: &CornerMaskTable,
    atlas: &mut GlyphAtlas,
    cfg: &BarConfig,
    tokens: &KoraTheme,
    model: &BarDisplayModel,
    last_hash: Option<u64>,
) -> Option<u64> {
    let hash = model.diff_hash();
    if last_hash == Some(hash) {
        return None;
    }

    let w = model.width.max(320) as u32;
    let h = model.height.max(28) as u32;
    slot.ensure_size(w, h);
    let layout = BarLayout::compute(cfg, w as i32, model);

    let mut canvas = slot.canvas(corners);
    canvas.clear_rect(Rect::new(0, 0, w as i32, h as i32), [0, 0, 0, 0]);

    let font_px = 13.5f32;
    let baseline = (h as i32) / 2 + 5;

    // Surface background according to style mode
    match cfg.style {
        BarStyle::Bar | BarStyle::Floating => {
            canvas.draw_elevated_pill(
                layout.container,
                layout.outer_radius,
                tokens.surface_1,
                Some(tokens.specular_top),
                Some(tokens.border),
            );
        }
        BarStyle::Islands => {
            canvas.draw_elevated_pill(
                layout.left_island,
                layout.outer_radius,
                tokens.surface_1,
                Some(tokens.specular_top),
                Some(tokens.border),
            );
            if let Some(center) = layout.center_island {
                canvas.draw_elevated_pill(
                    center,
                    layout.outer_radius,
                    tokens.surface_1,
                    Some(tokens.specular_top),
                    Some(tokens.border),
                );
            }
            canvas.draw_elevated_pill(
                layout.right_island,
                layout.outer_radius,
                tokens.surface_1,
                Some(tokens.specular_top),
                Some(tokens.border),
            );
        }
    }

    // Left island: Unified Kora Brand Mark (launcher trigger) + Workspaces + SSH count badge
    let mut lx = layout.left_island.x + 8;
    canvas.draw_ui_glyph(
        UiGlyph::KoraMark,
        Rect::new(lx, (h as i32 - 20) / 2, 20, 20),
        tokens.accent_start,
    );
    lx += 26;
    for (ws_label, active) in &model.workspaces {
        let pill_w = 24;
        let pill_rect = Rect::new(lx, 6, pill_w, layout.left_island.h - 8);
        if *active {
            canvas.draw_gradient_pill(
                pill_rect,
                layout.inner_radius,
                tokens.accent_start,
                tokens.accent_end,
            );
            canvas.draw_text_faded(
                atlas,
                ws_label,
                lx + 8,
                baseline,
                pill_w - 6,
                font_px,
                tokens.text_on_accent,
            );
        } else {
            canvas.draw_text_faded(
                atlas,
                ws_label,
                lx + 8,
                baseline,
                pill_w - 6,
                font_px,
                tokens.text_muted,
            );
        }
        lx += pill_w + 4;
    }

    if cfg.show_ssh_capsule && model.ssh_active_count > 0 && lx + 56 < layout.left_island.right() {
        let ssh_text = format!("SSH {}", model.ssh_active_count);
        let pill = Rect::new(lx + 4, 6, 56, layout.left_island.h - 8);
        canvas.draw_elevated_pill(pill, layout.inner_radius, tokens.surface_2, None, None);
        canvas.draw_text_faded(
            atlas,
            &ssh_text,
            pill.x + 8,
            baseline,
            pill.w - 10,
            12.0,
            tokens.accent_start,
        );
    }

    // Center island: Active Window / MPRIS / KoraShell OSC 9;4 Progress Bar
    if let Some(center) = layout.center_island {
        let title = model
            .shell_progress
            .as_ref()
            .map(|p| format!("{} {}%", p.title, p.percent))
            .or_else(|| model.active_window_title.clone())
            .or_else(|| model.mpris_title.clone())
            .unwrap_or_default();
        canvas.draw_text_faded(
            atlas,
            &title,
            center.x + 12,
            baseline,
            center.w - 24,
            font_px,
            tokens.text_primary,
        );

        if let Some(prog) = &model.shell_progress {
            if prog.state != ProgressState::Cleared {
                let fill_w = ((center.w - 24) * i32::from(prog.percent.min(100))) / 100;
                let col = if prog.state == ProgressState::Error {
                    tokens.danger
                } else {
                    tokens.accent_start
                };
                canvas.draw_gradient_pill(
                    Rect::new(center.x + 12, center.bottom() - 4, fill_w.max(4), 3),
                    1,
                    col,
                    tokens.accent_end,
                );
            }
        }
    }

    // Right island: Screencast Dot, Pomodoro Ring, Caffeine, SysMon, Audio, Battery, Clock, AI
    let mut rx = layout.right_island.right() - 10;

    if cfg.show_ai_button {
        rx -= 24;
        canvas.draw_ui_glyph(
            UiGlyph::SparkleAi,
            Rect::new(rx, 8, 20, 20),
            tokens.accent_start,
        );
        rx -= 6;
    }

    // Clock (+ optional Lunar date)
    let clock_str = match (&model.lunar_label, layout.compact_mode) {
        (Some(lunar), false) if cfg.show_lunar => format!("{} {}", model.clock_label, lunar),
        _ => model.clock_label.clone(),
    };
    let clock_w = atlas.measure_text(&clock_str, font_px).clamp(44, 150);
    rx -= clock_w + 6;
    canvas.draw_text_faded(
        atlas,
        &clock_str,
        rx,
        baseline,
        clock_w + 4,
        font_px,
        tokens.text_primary,
    );
    rx -= 8;

    // Battery
    if let Some(bat) = model.battery_pct {
        let bat_str = format!("{bat}%");
        let bw = atlas.measure_text(&bat_str, 12.5).max(32);
        rx -= bw + 4;
        let bat_col = if bat <= 15 {
            tokens.danger
        } else if bat <= 30 {
            tokens.warn
        } else {
            tokens.ok
        };
        canvas.draw_text_faded(atlas, &bat_str, rx, baseline, bw + 2, 12.5, bat_col);
        rx -= 6;
    }

    // Audio icon + %
    let vol_str = if model.muted {
        "M".to_string()
    } else {
        format!("{}%", model.volume_pct)
    };
    let vw = atlas.measure_text(&vol_str, 12.0).max(24);
    rx -= vw + 4;
    canvas.draw_text_faded(atlas, &vol_str, rx, baseline, vw + 2, 12.0, tokens.text_primary);
    rx -= 20;
    let vol_glyph = if model.muted {
        UiGlyph::Muted
    } else {
        UiGlyph::Volume
    };
    canvas.draw_ui_glyph(vol_glyph, Rect::new(rx, 9, 18, 18), tokens.text_primary);
    rx -= 6;

    // Custom widgets.toml pills
    if !layout.compact_mode {
        for wtxt in model.widget_texts.iter().take(2) {
            if wtxt.is_empty() || rx <= layout.right_island.x + 120 {
                break;
            }
            let ww = atlas.measure_text(wtxt, 12.0).clamp(24, 96);
            rx -= ww + 8;
            canvas.draw_text_faded(atlas, wtxt, rx, baseline, ww + 4, 12.0, tokens.accent_start);
            rx -= 4;
        }
    }

    // SysMon compact label (hidden in compact portrait mode)
    if !layout.compact_mode && rx > layout.right_island.x + 90 {
        let sys_str = format!("C{}% M{}%", model.cpu_pct, model.mem_pct);
        let sw = atlas.measure_text(&sys_str, 12.0).max(64);
        rx -= sw + 4;
        canvas.draw_text_faded(atlas, &sys_str, rx, baseline, sw + 4, 12.0, tokens.text_muted);
        rx -= 6;
    }

    // Pomodoro ring
    if let Some(secs) = model.pomodoro_secs_left {
        if rx > layout.right_island.x + 26 {
            rx -= 22;
            let prog = 1.0 - (secs as f32 / 1500.0).clamp(0.0, 1.0);
            canvas.draw_progress_ring(
                rx + 10,
                (h as i32) / 2,
                8,
                prog,
                tokens.surface_2,
                tokens.accent_start,
            );
            rx -= 4;
        }
    }

    // Caffeine indicator
    if model.caffeine_active && rx > layout.right_island.x + 24 {
        rx -= 20;
        canvas.draw_ui_glyph(UiGlyph::Coffee, Rect::new(rx, 9, 18, 18), tokens.warn);
        rx -= 4;
    }

    // Screencast privacy pulsing dot
    if model.screencast_active && rx > layout.right_island.x + 16 {
        rx -= 14;
        canvas.draw_elevated_pill(
            Rect::new(rx, (h as i32) / 2 - 4, 8, 8),
            4,
            tokens.danger,
            None,
            None,
        );
    }

    slot.mark_damage(Rect::new(0, 0, w as i32, h as i32));
    Some(hash)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kora_draw::font_cache::MappedFontSet;
    use kora_theme::palette::ThemeMode;

    #[test]
    fn display_diff_skips_identical_frames_and_renders_changes() {
        let mut slot = ShmBufferSlot::new();
        let corners = CornerMaskTable::new();
        let mut atlas = GlyphAtlas::new(MappedFontSet::empty());
        let cfg = BarConfig::default();
        let tokens = KoraTheme::for_mode(ThemeMode::Dark);
        let mut model = BarDisplayModel {
            width: 1280,
            height: 38,
            workspaces: vec![("1".into(), true)],
            active_window_title: Some("KoraShell".into()),
            mpris_title: None,
            shell_progress: None,
            clock_label: "12:00".into(),
            lunar_label: None,
            cpu_pct: 5,
            mem_pct: 20,
            volume_pct: 70,
            muted: false,
            battery_pct: Some(95),
            screencast_active: true,
            caffeine_active: true,
            dnd_active: false,
            pomodoro_secs_left: Some(900),
            ssh_active_count: 2,
            widget_texts: Vec::new(),
        };

        let h1 = render_bar_if_dirty(&mut slot, &corners, &mut atlas, &cfg, &tokens, &model, None);
        assert!(h1.is_some());
        assert!(slot.pixels().iter().any(|&b| b > 0));

        // Identical frame must skip rendering completely (0 Hz idle)
        let h2 = render_bar_if_dirty(&mut slot, &corners, &mut atlas, &cfg, &tokens, &model, h1);
        assert!(h2.is_none());

        // Mutating clock triggers a redraw
        model.clock_label = "12:01".into();
        let h3 = render_bar_if_dirty(&mut slot, &corners, &mut atlas, &cfg, &tokens, &model, h1);
        assert!(h3.is_some());
        assert_ne!(h1, h3);
    }
}
