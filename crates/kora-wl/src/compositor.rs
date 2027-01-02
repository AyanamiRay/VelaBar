//! Wayland registry capability discovery & unified Compositor Adapter across
//! KDE Plasma 6 (KWin Wayland), Hyprland, Sway, River, and GNOME fallback.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use wayland_client::protocol::wl_registry;
use wayland_client::{Connection, Dispatch, QueueHandle};

/// Detected Wayland compositor family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompositorKind {
    KwinPlasma6,
    Wlroots,
    GnomeMutter,
    Unknown,
}

/// Complete map of Wayland protocols advertised by the active compositor.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompositorCapabilities {
    pub compositor: String,
    pub kind: Option<CompositorKind>,
    pub layer_shell_v: u32,
    pub plasma_window_management_v: u32,
    pub plasma_virtual_desktop_v: u32,
    pub kwin_blur_v: u32,
    pub foreign_toplevel_v: u32,
    pub ext_workspace_v: u32,
    pub fractional_scale_v: u32,
    pub viewporter_v: u32,
    pub cursor_shape_v: u32,
    pub single_pixel_buffer_v: u32,
    pub alpha_modifier_v: u32,
    pub xdg_activation_v: u32,
    pub ext_session_lock_v: u32,
    pub ext_idle_notify_v: u32,
    pub idle_inhibit_v: u32,
    pub data_control_v: u32,
    pub text_input_v3: u32,
    pub outputs: u32,
}

impl CompositorCapabilities {
    #[must_use]
    pub fn detected_kind(&self) -> CompositorKind {
        if self.plasma_window_management_v > 0 || self.kwin_blur_v > 0 {
            CompositorKind::KwinPlasma6
        } else if self.layer_shell_v > 0 || self.foreign_toplevel_v > 0 {
            CompositorKind::Wlroots
        } else if self.outputs > 0 {
            CompositorKind::GnomeMutter
        } else {
            CompositorKind::Unknown
        }
    }

    /// Version-clamped bind version for `org_kde_plasma_window_management` (capped at `<= 16`
    /// so we never fail on KWin versions advertising higher or lower revisions).
    #[must_use]
    pub fn clamped_plasma_window_version(&self) -> u32 {
        self.plasma_window_management_v.min(16)
    }

    /// Whether `zwlr_layer_shell_v1` is supported (all KWin/wlroots compositors; false on GNOME).
    #[must_use]
    pub const fn supports_layer_shell(&self) -> bool {
        self.layer_shell_v > 0
    }

    /// Whether native `ext_session_lock_v1` lock surfaces are supported.
    #[must_use]
    pub const fn supports_session_lock(&self) -> bool {
        self.ext_session_lock_v > 0
    }
}

struct ProbeState {
    caps: CompositorCapabilities,
}

impl Dispatch<wl_registry::WlRegistry, ()> for ProbeState {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            interface, version, ..
        } = event
        {
            match interface.as_str() {
                "zwlr_layer_shell_v1" => state.caps.layer_shell_v = version,
                "org_kde_plasma_window_management" => {
                    state.caps.plasma_window_management_v = version;
                }
                "org_kde_plasma_virtual_desktop_management" => {
                    state.caps.plasma_virtual_desktop_v = version;
                }
                "org_kde_kwin_blur_manager" => state.caps.kwin_blur_v = version,
                "zwlr_foreign_toplevel_management_v1" => state.caps.foreign_toplevel_v = version,
                "ext_workspace_manager_v1" => state.caps.ext_workspace_v = version,
                "wp_fractional_scale_manager_v1" => state.caps.fractional_scale_v = version,
                "wp_viewporter" => state.caps.viewporter_v = version,
                "wp_cursor_shape_manager_v1" => state.caps.cursor_shape_v = version,
                "wp_single_pixel_buffer_manager_v1" => state.caps.single_pixel_buffer_v = version,
                "wp_alpha_modifier_v1" => state.caps.alpha_modifier_v = version,
                "xdg_activation_v1" => state.caps.xdg_activation_v = version,
                "ext_session_lock_manager_v1" => state.caps.ext_session_lock_v = version,
                "ext_idle_notify_v1" => state.caps.ext_idle_notify_v = version,
                "zwp_idle_inhibit_manager_v1" => state.caps.idle_inhibit_v = version,
                "ext_data_control_manager_v1" | "zwlr_data_control_manager_v1" => {
                    state.caps.data_control_v = state.caps.data_control_v.max(version);
                }
                "zwp_text_input_manager_v3" => state.caps.text_input_v3 = version,
                "wl_output" => state.caps.outputs += 1,
                _ => {}
            }
        }
    }
}

/// Connect to the active Wayland display (`WAYLAND_DISPLAY`) and perform a synchronous
/// registry roundtrip to enumerate all supported Kora protocols.
pub fn probe_wayland_capabilities() -> Result<CompositorCapabilities> {
    let conn = Connection::connect_to_env()
        .context("connecting to Wayland display (is WAYLAND_DISPLAY set?)")?;
    let display = conn.display();
    let mut queue = conn.new_event_queue::<ProbeState>();
    let qh = queue.handle();
    let mut state = ProbeState {
        caps: CompositorCapabilities {
            compositor: std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_else(|_| "Wayland".into()),
            ..Default::default()
        },
    };
    let _reg = display.get_registry(&qh, ());
    queue
        .roundtrip(&mut state)
        .context("Wayland registry roundtrip")?;
    state.caps.kind = Some(state.caps.detected_kind());
    Ok(state.caps)
}

/// Unified Layer-Shell z-order classification across Kora components.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayerKind {
    Background,
    Bottom,
    Top,
    Overlay,
}

/// Declarative Layer-Shell surface placement spec shared by `KoraBar`, `KoraLaunch`,
/// `KoraNotify`, `KoraOSD`, `KoraPolkit`, `KoraWall`, `KoraAI`, and `KoraShell --quake`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayerSurfaceSpec {
    pub namespace: String,
    pub layer: LayerKind,
    pub width: u32,
    pub height: u32,
    pub exclusive_zone: i32,
    pub exclusive_keyboard: bool,
    pub click_through: bool,
    pub request_kwin_blur: bool,
}

/// Unified open window representation (backed by Plasma Window Management UUID or wlroots toplevel).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowEntry {
    pub uuid: String,
    pub app_id: String,
    pub title: String,
    pub active: bool,
    pub minimized: bool,
    pub demands_attention: bool,
    pub workspace_id: String,
}

/// Unified virtual desktop / workspace representation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceEntry {
    pub id: String,
    pub name: String,
    pub index: usize,
    pub active: bool,
    pub urgent: bool,
    pub window_count: usize,
}
