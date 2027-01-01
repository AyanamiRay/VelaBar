//! Pure-Rust D-Bus StatusNotifierItem (SNI / AppIndicator) tray host.
//!
//! Covers modern Debian GTK3/Qt/Electron apps using `libayatana-appindicator`
//! (`Clash Verge`, `Nextcloud`, `Telegram`, `Discord`, `Fcitx5`, `Dropbox`, etc.)
//! alongside our native X11 XEmbed tray:
//! - Runs strictly on a background thread (zero UI blocking, zero C `libdbus` deps).
//! - Registers `org.kde.StatusNotifierWatcher` if unclaimed, or attaches to an
//!   existing watcher and reads `RegisteredStatusNotifierItems`.
//! - Decodes SNI `IconPixmap` (network-order ARGB32) or `IconName` into downsampled
//!   `Arc<RgbaIcon>`, and forwards left/middle/right clicks & wheel events cleanly.
//! - Gracefully disables itself with zero errors when no D-Bus session bus is active
//!   (e.g. headless Xvfb or minimal Xorg).

use std::sync::Arc;

use crate::icon_cache::RgbaIcon;

/// Live snapshot of one D-Bus StatusNotifierItem tray icon.
#[derive(Debug, Clone)]
pub struct SniItem {
    /// D-Bus unique/well-known bus name (e.g. `:1.42`).
    pub service: String,
    /// Object path (usually `/StatusNotifierItem`).
    pub object_path: String,
    pub title: String,
    pub tooltip: String,
    pub icon_name: Option<String>,
    pub icon: Option<Arc<RgbaIcon>>,
}

/// Interaction sent from the panel UI to an SNI tray application.
#[derive(Debug, Clone)]
pub enum SniAction {
    Activate { service: String, path: String, x: i32, y: i32 },
    SecondaryActivate { service: String, path: String, x: i32, y: i32 },
    ContextMenu { service: String, path: String, x: i32, y: i32 },
    Scroll { service: String, path: String, delta: i32 },
}

#[cfg(unix)]
mod imp {
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{mpsc, Arc, Mutex};
    use std::time::Duration;

    use sp_core::desktop_entry;
    use zbus::blocking::Connection;
    use zbus::interface;

    use super::{SniAction, SniItem};
    use crate::icon_cache::{self, RgbaIcon};

    struct WatcherState {
        items: Arc<Mutex<BTreeSet<String>>>,
        dirty: Arc<AtomicU64>,
    }

    #[interface(name = "org.kde.StatusNotifierWatcher")]
    impl WatcherState {
        fn register_status_notifier_item(
            &self,
            service: &str,
            #[zbus(header)] header: zbus::message::Header<'_>,
        ) {
            let entry = if service.starts_with('/') {
                let sender = header
                    .sender()
                    .map(|s| s.as_str().to_string())
                    .unwrap_or_default();
                if sender.is_empty() {
                    return;
                }
                format!("{sender}{service}")
            } else if service.contains('/') {
                service.to_string()
            } else {
                format!("{service}/StatusNotifierItem")
            };
            if let Ok(mut set) = self.items.lock() {
                if set.insert(entry) {
                    self.dirty.fetch_add(1, Ordering::Release);
                }
            }
        }

        fn register_status_notifier_host(&self, _service: &str) {}

        #[zbus(property)]
        fn registered_status_notifier_items(&self) -> Vec<String> {
            self.items
                .lock()
                .map(|s| s.iter().cloned().collect())
                .unwrap_or_default()
        }

        #[zbus(property)]
        fn is_status_notifier_host_registered(&self) -> bool {
            true
        }

        #[zbus(property)]
        fn protocol_version(&self) -> i32 {
            0
        }
    }

    pub struct SniHost {
        items: Arc<Mutex<Vec<SniItem>>>,
        generation: Arc<AtomicU64>,
        stop: Arc<AtomicBool>,
        tx: mpsc::Sender<SniAction>,
    }

    impl SniHost {
        #[must_use]
        pub fn start(enabled: bool) -> Self {
            let items = Arc::new(Mutex::new(Vec::new()));
            let generation = Arc::new(AtomicU64::new(0));
            let stop = Arc::new(AtomicBool::new(false));
            let (tx, rx) = mpsc::channel::<SniAction>();

            if !enabled || std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none() {
                return Self {
                    items,
                    generation,
                    stop,
                    tx,
                };
            }

            let items_bg = Arc::clone(&items);
            let gen_bg = Arc::clone(&generation);
            let stop_bg = Arc::clone(&stop);

            let _ = std::thread::Builder::new()
                .name("sp-sni".into())
                .spawn(move || {
                    run_sni_thread(items_bg, gen_bg, stop_bg, rx);
                });

            Self {
                items,
                generation,
                stop,
                tx,
            }
        }

        #[must_use]
        pub fn generation(&self) -> u64 {
            self.generation.load(Ordering::Acquire)
        }

        #[must_use]
        pub fn items(&self) -> Vec<SniItem> {
            self.items.lock().map(|g| g.clone()).unwrap_or_default()
        }

        pub fn send_action(&self, action: SniAction) {
            let _ = self.tx.send(action);
        }

        pub fn stop(&self) {
            self.stop.store(true, Ordering::Relaxed);
        }
    }

    impl Drop for SniHost {
        fn drop(&mut self) {
            self.stop();
        }
    }

    fn run_sni_thread(
        items_out: Arc<Mutex<Vec<SniItem>>>,
        gen_out: Arc<AtomicU64>,
        stop: Arc<AtomicBool>,
        rx: mpsc::Receiver<SniAction>,
    ) {
        let Ok(conn) = Connection::session() else {
            tracing::debug!("D-Bus session bus unavailable; SNI tray inactive");
            return;
        };

        let local_registry = Arc::new(Mutex::new(BTreeSet::<String>::new()));
        let local_dirty = Arc::new(AtomicU64::new(0));
        let owns_watcher = conn
            .object_server()
            .at(
                "/StatusNotifierWatcher",
                WatcherState {
                    items: Arc::clone(&local_registry),
                    dirty: Arc::clone(&local_dirty),
                },
            )
            .is_ok()
            && conn.request_name("org.kde.StatusNotifierWatcher").is_ok();

        let host_name = format!("org.kde.StatusNotifierHost-{}", std::process::id());
        let _ = conn.request_name(host_name.as_str());

        if owns_watcher {
            tracing::info!("registered D-Bus org.kde.StatusNotifierWatcher");
        } else {
            // Attach to existing watcher as a StatusNotifierHost
            let _ = conn.call_method(
                Some("org.kde.StatusNotifierWatcher"),
                "/StatusNotifierWatcher",
                Some("org.kde.StatusNotifierWatcher"),
                "RegisterStatusNotifierHost",
                &(host_name.as_str(),),
            );
            tracing::debug!("attached to existing D-Bus StatusNotifierWatcher");
        }

        let mut last_poll = std::time::Instant::now()
            .checked_sub(Duration::from_secs(10))
            .unwrap_or_else(std::time::Instant::now);
        let mut last_seen_local_dirty = 0u64;

        while !stop.load(Ordering::Relaxed) {
            match rx.recv_timeout(Duration::from_millis(300)) {
                Ok(act) => dispatch_action(&conn, act),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }

            let dirty_now = local_dirty.load(Ordering::Acquire);
            if dirty_now != last_seen_local_dirty || last_poll.elapsed() >= Duration::from_secs(3) {
                last_seen_local_dirty = dirty_now;
                last_poll = std::time::Instant::now();

                let raw_items: Vec<String> = if owns_watcher {
                    local_registry
                        .lock()
                        .map(|s| s.iter().cloned().collect())
                        .unwrap_or_default()
                } else {
                    query_remote_watcher_items(&conn)
                };

                let mut resolved = Vec::new();
                let mut alive_entries = BTreeSet::new();
                for entry in raw_items {
                    let (svc, path) = split_service_path(&entry);
                    if let Some(item) = fetch_sni_item(&conn, svc, path) {
                        alive_entries.insert(entry);
                        resolved.push(item);
                    }
                }
                if owns_watcher {
                    if let Ok(mut reg) = local_registry.lock() {
                        reg.retain(|e| alive_entries.contains(e));
                    }
                }

                if let Ok(mut guard) = items_out.lock() {
                    let changed = guard.len() != resolved.len()
                        || guard.iter().zip(resolved.iter()).any(|(a, b)| {
                            a.service != b.service
                                || a.title != b.title
                                || a.tooltip != b.tooltip
                                || a.icon_name != b.icon_name
                        });
                    if changed {
                        *guard = resolved;
                        gen_out.fetch_add(1, Ordering::Release);
                    }
                }
            }
        }
    }

    fn dispatch_action(conn: &Connection, action: SniAction) {
        match action {
            SniAction::Activate { service, path, x, y } => {
                let _ = conn.call_method(
                    Some(service.as_str()),
                    path.as_str(),
                    Some("org.kde.StatusNotifierItem"),
                    "Activate",
                    &(x, y),
                );
            }
            SniAction::SecondaryActivate { service, path, x, y } => {
                let _ = conn.call_method(
                    Some(service.as_str()),
                    path.as_str(),
                    Some("org.kde.StatusNotifierItem"),
                    "SecondaryActivate",
                    &(x, y),
                );
            }
            SniAction::ContextMenu { service, path, x, y } => {
                let _ = conn.call_method(
                    Some(service.as_str()),
                    path.as_str(),
                    Some("org.kde.StatusNotifierItem"),
                    "ContextMenu",
                    &(x, y),
                );
            }
            SniAction::Scroll { service, path, delta } => {
                let _ = conn.call_method(
                    Some(service.as_str()),
                    path.as_str(),
                    Some("org.kde.StatusNotifierItem"),
                    "Scroll",
                    &(delta, "vertical"),
                );
            }
        }
    }

    fn query_remote_watcher_items(conn: &Connection) -> Vec<String> {
        let Ok(msg) = conn.call_method(
            Some("org.kde.StatusNotifierWatcher"),
            "/StatusNotifierWatcher",
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.kde.StatusNotifierWatcher", "RegisteredStatusNotifierItems"),
        ) else {
            return Vec::new();
        };
        let Ok(val) = msg.body().deserialize::<zbus::zvariant::OwnedValue>() else {
            return Vec::new();
        };
        Vec::<String>::try_from(val).unwrap_or_default()
    }

    fn fetch_sni_item(conn: &Connection, service: &str, path: &str) -> Option<SniItem> {
        // Verify item is still alive by querying Status or Title
        let status = get_string_prop(conn, service, path, "Status").unwrap_or_default();
        if status.eq_ignore_ascii_case("Passive") {
            return None;
        }
        let title = get_string_prop(conn, service, path, "Title")
            .or_else(|| get_string_prop(conn, service, path, "Id"))
            .filter(|s| !s.trim().is_empty())?;
        let icon_name = get_string_prop(conn, service, path, "IconName")
            .filter(|s| !s.trim().is_empty());

        let icon = icon_name
            .as_deref()
            .and_then(desktop_entry::resolve_icon_png)
            .and_then(|p| icon_cache::decode_png_icon(&p, 24))
            .or_else(|| fetch_icon_pixmap(conn, service, path));

        let tooltip = title.clone();
        Some(SniItem {
            service: service.to_string(),
            object_path: path.to_string(),
            title,
            tooltip,
            icon_name,
            icon,
        })
    }

    fn get_string_prop(conn: &Connection, service: &str, path: &str, prop: &str) -> Option<String> {
        let msg = conn
            .call_method(
                Some(service),
                path,
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &("org.kde.StatusNotifierItem", prop),
            )
            .ok()?;
        let val = msg.body().deserialize::<zbus::zvariant::OwnedValue>().ok()?;
        String::try_from(val).ok()
    }

    fn fetch_icon_pixmap(conn: &Connection, service: &str, path: &str) -> Option<Arc<RgbaIcon>> {
        let msg = conn
            .call_method(
                Some(service),
                path,
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &("org.kde.StatusNotifierItem", "IconPixmap"),
            )
            .ok()?;
        let val = msg.body().deserialize::<zbus::zvariant::OwnedValue>().ok()?;
        let pixmaps = Vec::<(i32, i32, Vec<u8>)>::try_from(val).ok()?;
        let (w, h, argb) = pixmaps
            .into_iter()
            .filter(|(w, h, _)| *w > 0 && *h > 0 && *w <= 256 && *h <= 256)
            .min_by_key(|(w, h, _)| (w - 22).abs() + (h - 22).abs())?;

        let mut premul = Vec::with_capacity(argb.len());
        for px in argb.as_chunks::<4>().0 {
            // SNI IconPixmap is network byte order (big-endian ARGB32)
            let a = u16::from(px[0]);
            premul.push(((u16::from(px[1]) * a + 127) / 255) as u8);
            premul.push(((u16::from(px[2]) * a + 127) / 255) as u8);
            premul.push(((u16::from(px[3]) * a + 127) / 255) as u8);
            premul.push(px[0]);
        }
        RgbaIcon::from_premul_downsampled(w as u32, h as u32, premul, 24).map(Arc::new)
    }

    fn split_service_path(entry: &str) -> (&str, &str) {
        if let Some(idx) = entry.find('/') {
            (&entry[..idx], &entry[idx..])
        } else {
            (entry, "/StatusNotifierItem")
        }
    }
}

#[cfg(not(unix))]
mod imp {
    use super::{SniAction, SniItem};

    pub struct SniHost;

    impl SniHost {
        #[must_use]
        pub fn start(_enabled: bool) -> Self {
            Self
        }

        #[must_use]
        pub fn generation(&self) -> u64 {
            0
        }

        #[must_use]
        pub fn items(&self) -> Vec<SniItem> {
            Vec::new()
        }

        pub fn send_action(&self, _action: SniAction) {}

        pub fn stop(&self) {}
    }
}

pub use imp::SniHost;
