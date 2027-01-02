//! Real `zbus` implementation of `org.freedesktop.Notifications` v1.2 (zero `tokio`),
//! usable standalone or embedded directly inside 3-in-1 `kora daemon`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use zbus::blocking::connection::Builder;
use zbus::interface;
use zbus::zvariant::Value;

use crate::{NotificationCenter, Urgency};

pub struct NotificationsDbusService {
    center: Arc<Mutex<NotificationCenter>>,
}

#[interface(name = "org.freedesktop.Notifications")]
impl NotificationsDbusService {
    fn get_capabilities(&self) -> Vec<String> {
        vec![
            "body".into(),
            "body-markup".into(),
            "actions".into(),
            "persistence".into(),
        ]
    }

    fn get_server_information(&self) -> (String, String, String, String) {
        (
            "KoraNotify".into(),
            "Kora Desktop Ecosystem".into(),
            env!("CARGO_PKG_VERSION").into(),
            "1.2".into(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        app_name: &str,
        _replaces_id: u32,
        _app_icon: &str,
        summary: &str,
        body: &str,
        _actions: Vec<String>,
        hints: HashMap<String, Value<'_>>,
        expire_timeout: i32,
    ) -> u32 {
        let urgency = match hints.get("urgency").and_then(|v| u8::try_from(v).ok()) {
            Some(0) => Urgency::Low,
            Some(2) => Urgency::Critical,
            _ => Urgency::Normal,
        };
        let timeout_ms = if expire_timeout <= 0 {
            5000
        } else {
            expire_timeout as u32
        };
        if let Ok(mut guard) = self.center.lock() {
            let (id, _) = guard.notify(app_name, summary, body, urgency, timeout_ms, Instant::now());
            id
        } else {
            0
        }
    }

    fn close_notification(&self, id: u32) {
        if let Ok(mut guard) = self.center.lock() {
            guard.dismiss(id);
        }
    }
}

/// Claim `org.freedesktop.Notifications` on the user's D-Bus session bus in a lightweight thread.
/// Returns `Ok(connection)` when a session D-Bus daemon is available.
pub fn register_notifications_dbus(
    center: Arc<Mutex<NotificationCenter>>,
) -> anyhow::Result<zbus::blocking::Connection> {
    let conn = Builder::session()?
        .name("org.freedesktop.Notifications")?
        .serve_at(
            "/org/freedesktop/Notifications",
            NotificationsDbusService { center },
        )?
        .build()?;
    Ok(conn)
}
