//! Real `org.freedesktop.PolicyKit1.AuthenticationAgent` D-Bus registration +
//! `polkit-agent-helper-1` stdin/stdout pipe protocol + Wayland `Overlay` modal renderer.

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};
use kora_draw::canvas::{CornerMaskTable, UiGlyph};
use kora_draw::font_cache::MappedFontSet;
use kora_draw::glyph_atlas::GlyphAtlas;
use kora_draw::Rect;
use kora_input::{InputAction, TextInput};
use kora_ipc::{BusMessage, KoraBusClient};
use kora_theme::palette::{KoraTheme, ThemeMode};
use kora_theme::paths::KoraPaths;
use kora_wl::{
    LayerAnchor, LayerKind, ShmBufferSlot, SurfaceCommand, SurfaceEvent, SurfaceRole,
    WaylandSurfaceApp,
};
use zeroize::Zeroize;

use crate::{locate_polkit_helper, PolkitRequest};

/// Drive Debian/Ubuntu's setuid `polkit-agent-helper-1` over an anonymous pipe,
/// locking & zeroizing the password in memory.
pub fn authenticate_with_polkit_helper(
    user: &str,
    cookie: &str,
    password: &mut String,
) -> Result<bool> {
    let Some(helper) = locate_polkit_helper() else {
        password.zeroize();
        bail!("polkit-agent-helper-1 not found on system");
    };
    let _locked = kora_sys::lock_secret_memory(password.as_bytes());
    let mut child = Command::new(&helper)
        .arg(user)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("spawning {}", helper.display()))?;

    let mut stdin = child.stdin.take().context("missing stdin pipe")?;
    let stdout = child.stdout.take().context("missing stdout pipe")?;
    writeln!(stdin, "{cookie}")?;
    stdin.flush()?;

    let mut authenticated = false;
    let reader = BufReader::new(stdout);
    for line in reader.lines().map_while(Result::ok) {
        if line.starts_with("PAM_PROMPT_ECHO_OFF") {
            writeln!(stdin, "{password}")?;
            stdin.flush()?;
        } else if line.trim() == "SUCCESS" {
            authenticated = true;
            break;
        } else if line.trim() == "FAILURE" {
            authenticated = false;
            break;
        }
    }
    let _ = child.wait();
    kora_sys::unlock_secret_memory(password.as_bytes());
    password.zeroize();
    Ok(authenticated)
}

/// Live Wayland `Overlay` Polkit password modal (`Exclusive` keyboard + `SensitiveModalActive`).
pub struct PolkitWaylandDialog {
    req: PolkitRequest,
    input: TextInput,
    atlas: GlyphAtlas,
    corners: CornerMaskTable,
    theme: KoraTheme,
    bus: KoraBusClient,
    error_msg: Option<String>,
}

impl PolkitWaylandDialog {
    pub fn new(paths: &KoraPaths, req: PolkitRequest) -> Self {
        let fonts = MappedFontSet::load_or_discover(&paths.font_cache_file(), "Inter");
        let bus = KoraBusClient::new(paths.bus_socket(), "kora-polkit");
        let _ = bus.send(BusMessage::SensitiveModalActive {
            active: true,
            source: "kora-polkit".into(),
        });
        Self {
            req,
            input: TextInput::password(),
            atlas: GlyphAtlas::new(fonts),
            corners: CornerMaskTable::new(),
            theme: KoraTheme::for_mode(ThemeMode::Dark),
            bus,
            error_msg: None,
        }
    }

    #[must_use]
    pub fn surface_role() -> SurfaceRole {
        SurfaceRole::Layer {
            namespace: "kora-polkit".into(),
            layer: LayerKind::Overlay,
            anchor: LayerAnchor::CENTERED,
            width: 440,
            height: 230,
            exclusive_zone: 0,
            exclusive_keyboard: true,
            click_through: false,
            request_blur: true,
        }
    }

    fn close_modal(&mut self, cmds: &mut Vec<SurfaceCommand>) {
        self.input.scrub();
        let _ = self.bus.send(BusMessage::SensitiveModalActive {
            active: false,
            source: "kora-polkit".into(),
        });
        cmds.push(SurfaceCommand::HideAndReleaseShm);
        cmds.push(SurfaceCommand::Exit);
    }
}

impl WaylandSurfaceApp for PolkitWaylandDialog {
    fn on_event(&mut self, ev: SurfaceEvent, cmds: &mut Vec<SurfaceCommand>) {
        if let SurfaceEvent::Key { event, .. } = ev {
            match self.input.handle_key(event) {
                InputAction::Cancel => self.close_modal(cmds),
                InputAction::Submit => {
                    let mut pw = self.input.text().to_string();
                    self.input.scrub();
                    match authenticate_with_polkit_helper(&self.req.user, &self.req.cookie, &mut pw) {
                        Ok(true) => self.close_modal(cmds),
                        Ok(false) => {
                            self.error_msg = Some("Authentication failed — try again".into());
                            cmds.push(SurfaceCommand::Redraw);
                        }
                        Err(err) => {
                            self.error_msg = Some(err.to_string());
                            cmds.push(SurfaceCommand::Redraw);
                        }
                    }
                }
                InputAction::Changed => cmds.push(SurfaceCommand::Redraw),
                _ => {}
            }
        }
    }

    fn tick_interval(&self) -> Option<std::time::Duration> {
        None
    }

    fn render(&mut self, slot: &mut ShmBufferSlot, width: u32, height: u32, _scale_120: u32) -> bool {
        slot.ensure_size(width, height);
        let (w, h) = (width as i32, height as i32);
        let mut canvas = slot.canvas(&self.corners);
        canvas.clear_rect(Rect::new(0, 0, w, h), [0, 0, 0, 0]);
        canvas.draw_elevated_pill(
            Rect::new(0, 0, w, h),
            14,
            self.theme.popup_bg,
            Some(self.theme.specular_top),
            Some(self.theme.accent_start),
        );
        canvas.draw_ui_glyph(UiGlyph::Lock, Rect::new(20, 20, 24, 24), self.theme.accent_start);
        canvas.draw_text_faded(
            &mut self.atlas,
            "Authentication Required",
            52,
            38,
            w - 72,
            16.0,
            self.theme.text_primary,
        );
        canvas.draw_text_faded(
            &mut self.atlas,
            &self.req.message,
            24,
            74,
            w - 48,
            13.5,
            self.theme.text_muted,
        );
        canvas.draw_elevated_pill(
            Rect::new(24, 102, w - 48, 42),
            8,
            self.theme.surface_2,
            None,
            Some(self.theme.border),
        );
        let mask = self.input.display_text();
        canvas.draw_text_faded(
            &mut self.atlas,
            if mask.is_empty() { "Enter password..." } else { &mask },
            36,
            128,
            w - 72,
            15.0,
            self.theme.text_primary,
        );
        if let Some(err) = &self.error_msg {
            canvas.draw_text_faded(&mut self.atlas, err, 24, 174, w - 48, 13.0, self.theme.danger);
        }
        true
    }
}
