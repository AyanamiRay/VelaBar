//! Real `org.freedesktop.PolicyKit1.AuthenticationAgent` D-Bus service & Authority registration +
//! `polkit-agent-helper-1` stdin/stdout pipe protocol + Wayland `Overlay` modal renderer.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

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
use zbus::blocking::connection::Builder;
use zbus::blocking::Proxy;
use zbus::interface;
use zbus::zvariant::{ObjectPath, OwnedValue, Value};
use zeroize::Zeroize;

use crate::{locate_polkit_helper, PolkitRequest};

const AGENT_OBJECT_PATH: &str = "/org/kora/PolicyKit1/AuthenticationAgent";

/// D-Bus service implementing `org.freedesktop.PolicyKit1.AuthenticationAgent`.
pub struct PolkitAgentDbusService {
    paths: KoraPaths,
    cancelled: Arc<Mutex<HashSet<String>>>,
}

#[interface(name = "org.freedesktop.PolicyKit1.AuthenticationAgent")]
impl PolkitAgentDbusService {
    fn begin_authentication(
        &self,
        action_id: &str,
        message: &str,
        _icon_name: &str,
        _details: HashMap<String, String>,
        cookie: &str,
        identities: Vec<(String, HashMap<String, OwnedValue>)>,
    ) -> zbus::fdo::Result<()> {
        if let Ok(mut set) = self.cancelled.lock() {
            set.remove(cookie);
        }
        let user = extract_polkit_user(&identities)
            .unwrap_or_else(|| std::env::var("USER").unwrap_or_else(|_| "root".into()));
        let req = PolkitRequest {
            action_id: action_id.to_string(),
            message: message.to_string(),
            cookie: cookie.to_string(),
            user,
        };
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            let dialog =
                PolkitWaylandDialog::new_with_cancel(&self.paths, req, Arc::clone(&self.cancelled));
            let role = PolkitWaylandDialog::surface_role();
            if let Err(err) = kora_wl::run_wayland_app(role, dialog, None) {
                return Err(zbus::fdo::Error::Failed(format!(
                    "KoraPolkit Wayland modal failed: {err}"
                )));
            }
            Ok(())
        } else {
            Err(zbus::fdo::Error::Failed(
                "WAYLAND_DISPLAY unavailable for interactive Polkit modal".into(),
            ))
        }
    }

    fn cancel_authentication(&self, cookie: &str) -> zbus::fdo::Result<()> {
        if let Ok(mut set) = self.cancelled.lock() {
            set.insert(cookie.to_string());
        }
        Ok(())
    }
}

fn extract_polkit_user(identities: &[(String, HashMap<String, OwnedValue>)]) -> Option<String> {
    for (kind, map) in identities {
        if kind == "unix-user" {
            if let Some(uid_val) = map.get("uid") {
                if let Ok(uid) = u32::try_from(uid_val) {
                    if let Ok(passwd) = std::fs::read_to_string("/etc/passwd") {
                        for line in passwd.lines() {
                            let mut parts = line.split(':');
                            let name = parts.next().unwrap_or("");
                            let _pw = parts.next();
                            if parts.next().and_then(|s| s.parse::<u32>().ok()) == Some(uid) {
                                return Some(name.to_string());
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

/// Export `/org/kora/PolicyKit1/AuthenticationAgent` on system D-Bus and register with
/// `org.freedesktop.PolicyKit1.Authority` for the active login session (`0 SHM` while idle!).
pub fn register_polkit_agent_dbus(paths: KoraPaths) -> Result<zbus::blocking::Connection> {
    let cancelled = Arc::new(Mutex::new(HashSet::new()));
    let conn = Builder::system()?
        .serve_at(
            AGENT_OBJECT_PATH,
            PolkitAgentDbusService { paths, cancelled },
        )?
        .build()?;

    let session_id = std::env::var("XDG_SESSION_ID")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| query_logind_session_id(&conn))
        .unwrap_or_else(|| "auto".into());

    let authority = Proxy::new(
        &conn,
        "org.freedesktop.PolicyKit1",
        "/org/freedesktop/PolicyKit1/Authority",
        "org.freedesktop.PolicyKit1.Authority",
    )?;
    let mut subject_details: HashMap<&str, Value<'_>> = HashMap::new();
    subject_details.insert("session-id", Value::from(session_id));
    let subject = ("unix-session", subject_details);
    let locale = std::env::var("LANG").unwrap_or_else(|_| "en_US.UTF-8".into());
    let obj_path = ObjectPath::try_from(AGENT_OBJECT_PATH)?;
    authority.call_method("RegisterAuthenticationAgent", &(subject, &locale, obj_path))?;
    Ok(conn)
}

fn query_logind_session_id(conn: &zbus::blocking::Connection) -> Option<String> {
    let mgr = Proxy::new(
        conn,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )
    .ok()?;
    let pid = std::process::id();
    let session_path: zbus::zvariant::OwnedObjectPath =
        mgr.call("GetSessionByPID", &(pid,)).ok()?;
    let sess = Proxy::new(
        conn,
        "org.freedesktop.login1",
        session_path.as_str(),
        "org.freedesktop.login1.Session",
    )
    .ok()?;
    sess.get_property::<String>("Id").ok()
}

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
    cancelled: Option<Arc<Mutex<HashSet<String>>>>,
}

impl PolkitWaylandDialog {
    pub fn new(paths: &KoraPaths, req: PolkitRequest) -> Self {
        Self::inner_new(paths, req, None)
    }

    pub fn new_with_cancel(
        paths: &KoraPaths,
        req: PolkitRequest,
        cancelled: Arc<Mutex<HashSet<String>>>,
    ) -> Self {
        Self::inner_new(paths, req, Some(cancelled))
    }

    fn inner_new(
        paths: &KoraPaths,
        req: PolkitRequest,
        cancelled: Option<Arc<Mutex<HashSet<String>>>>,
    ) -> Self {
        let fonts = MappedFontSet::load_or_discover(&paths.font_cache_file(), "Inter");
        let bus = KoraBusClient::new(paths.bus_socket(), "kora-polkit");
        let _ = bus.send_fire_and_forget(BusMessage::SensitiveModalActive {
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
            cancelled,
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
        let _ = self.bus.send_fire_and_forget(BusMessage::SensitiveModalActive {
            active: false,
            source: "kora-polkit".into(),
        });
        cmds.push(SurfaceCommand::HideAndReleaseShm);
        cmds.push(SurfaceCommand::Exit);
    }
}

impl WaylandSurfaceApp for PolkitWaylandDialog {
    fn on_event(&mut self, ev: SurfaceEvent, cmds: &mut Vec<SurfaceCommand>) {
        match ev {
            SurfaceEvent::Key { event, .. } => match self.input.handle_key(event) {
                InputAction::Cancel => self.close_modal(cmds),
                InputAction::Submit => {
                    let mut pw = self.input.text().to_string();
                    self.input.scrub();
                    match authenticate_with_polkit_helper(
                        &self.req.user,
                        &self.req.cookie,
                        &mut pw,
                    ) {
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
            },
            SurfaceEvent::CloseRequested => self.close_modal(cmds),
            _ => {}
        }
    }

    fn on_tick(&mut self, _now: std::time::Instant, cmds: &mut Vec<SurfaceCommand>) {
        let should_close = self
            .cancelled
            .as_ref()
            .and_then(|set| set.lock().ok().map(|mut guard| guard.remove(&self.req.cookie)))
            .unwrap_or(false);
        if should_close {
            self.close_modal(cmds);
        }
    }

    fn tick_interval(&self) -> Option<Duration> {
        if self.cancelled.is_some() {
            Some(Duration::from_millis(250))
        } else {
            None
        }
    }

    fn render(&mut self, slot: &mut ShmBufferSlot, width: u32, height: u32, scale_120: u32) -> bool {
        slot.ensure_size(width, height);
        let s = (scale_120.max(60) as f32) / 120.0;
        let sc = |v: i32| ((v as f32) * s).round() as i32;
        let (w, h) = (width as i32, height as i32);
        let mut canvas = slot.canvas(&self.corners);
        canvas.clear_rect(Rect::new(0, 0, w, h), [0, 0, 0, 0]);
        canvas.draw_elevated_pill(
            Rect::new(0, 0, w, h),
            sc(14),
            self.theme.popup_bg,
            Some(self.theme.specular_top),
            Some(self.theme.accent_start),
        );
        canvas.draw_ui_glyph(
            UiGlyph::Lock,
            Rect::new(sc(20), sc(20), sc(24), sc(24)),
            self.theme.accent_start,
        );
        canvas.draw_text_faded(
            &mut self.atlas,
            "Authentication Required",
            sc(52),
            sc(38),
            (w - sc(72)).max(40),
            16.0 * s,
            self.theme.text_primary,
        );
        canvas.draw_text_faded(
            &mut self.atlas,
            &self.req.message,
            sc(24),
            sc(74),
            (w - sc(48)).max(40),
            13.5 * s,
            self.theme.text_muted,
        );
        canvas.draw_elevated_pill(
            Rect::new(sc(24), sc(102), (w - sc(48)).max(40), sc(42)),
            sc(8),
            self.theme.surface_2,
            None,
            Some(self.theme.border),
        );
        let mask = self.input.display_text();
        canvas.draw_text_faded(
            &mut self.atlas,
            if mask.is_empty() {
                "Enter password..."
            } else {
                &mask
            },
            sc(36),
            sc(128),
            (w - sc(72)).max(40),
            15.0 * s,
            self.theme.text_primary,
        );
        if let Some(err) = &self.error_msg {
            canvas.draw_text_faded(
                &mut self.atlas,
                err,
                sc(24),
                sc(174),
                (w - sc(48)).max(40),
                13.0 * s,
                self.theme.danger,
            );
        }
        slot.mark_damage(Rect::new(0, 0, w, h));
        true
    }
}
