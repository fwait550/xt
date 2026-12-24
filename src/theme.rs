//! System color-scheme detection and live monitoring via XDG Desktop Portal.

use std::ffi::OsStr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use gio::prelude::CancellableExt;
use gio::{BusType, Cancellable, DBusCallFlags, DBusConnection, DBusSignalFlags};
use glib::prelude::ToVariant;

use crate::config::ColorScheme;

const PORTAL_BUS: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const SETTINGS_INTERFACE: &str = "org.freedesktop.portal.Settings";
const APPEARANCE_NAMESPACE: &str = "org.freedesktop.appearance";
const COLOR_SCHEME_KEY: &str = "color-scheme";
const QUERY_TIMEOUT_MS: i32 = 200;
const INIT_WAIT: Duration = Duration::from_millis(250);
const MAX_VARIANT_DEPTH: usize = 4;

struct WatcherControl {
    stopped: AtomicBool,
    cancellable: Cancellable,
    main_loop: Mutex<Option<glib::MainLoop>>,
}

impl WatcherControl {
    fn new() -> Self {
        Self {
            stopped: AtomicBool::new(false),
            cancellable: Cancellable::new(),
            main_loop: Mutex::new(None),
        }
    }

    fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        self.cancellable.cancel();
        let main_loop = self
            .main_loop
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(main_loop) = main_loop {
            let quit_loop = main_loop.clone();
            main_loop.context().invoke(move || {
                quit_loop.quit();
            });
        }
    }
}

/// Watches `org.freedesktop.appearance` `color-scheme` changes on the session bus.
pub struct ThemeWatcher {
    receiver: Receiver<ColorScheme>,
    control: Arc<WatcherControl>,
}

impl ThemeWatcher {
    /// Query the initial system color scheme and start watching for live changes.
    ///
    /// Returns `(ColorScheme::Dark, None)` immediately when no session D-Bus is
    /// configured, avoiding `dbus-launch` autolaunch stalls in headless sessions.
    pub fn spawn(wake: impl Fn() + Send + Sync + 'static) -> (ColorScheme, Option<Self>) {
        if !session_bus_available(
            std::env::var_os("DBUS_SESSION_BUS_ADDRESS").as_deref(),
            std::env::var_os("XDG_RUNTIME_DIR").as_deref(),
        ) {
            return (ColorScheme::Dark, None);
        }

        let (ready_tx, ready_rx) = mpsc::sync_channel::<ColorScheme>(1);
        let (update_tx, update_rx) = mpsc::channel::<ColorScheme>();
        let control = Arc::new(WatcherControl::new());
        let worker_control = Arc::clone(&control);
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(wake);

        let spawned = thread::Builder::new()
            .name("xt-theme-watcher".to_owned())
            .spawn(move || {
                watcher_thread(worker_control, ready_tx, update_tx, wake);
            });
        if spawned.is_err() {
            return (ColorScheme::Dark, None);
        }

        let initial = match ready_rx.recv_timeout(INIT_WAIT) {
            Ok(scheme) => scheme,
            Err(mpsc::RecvTimeoutError::Disconnected) => return (ColorScheme::Dark, None),
            Err(mpsc::RecvTimeoutError::Timeout) => ColorScheme::Dark,
        };
        (
            initial,
            Some(Self {
                receiver: update_rx,
                control,
            }),
        )
    }

    pub fn try_recv(&self) -> Result<ColorScheme, TryRecvError> {
        self.receiver.try_recv()
    }
}

impl Drop for ThemeWatcher {
    fn drop(&mut self) {
        self.control.stop();
    }
}

fn watcher_thread(
    control: Arc<WatcherControl>,
    ready_tx: mpsc::SyncSender<ColorScheme>,
    update_tx: mpsc::Sender<ColorScheme>,
    wake: Arc<dyn Fn() + Send + Sync>,
) {
    let context = glib::MainContext::new();
    let main_loop = glib::MainLoop::new(Some(&context), false);
    {
        let mut slot = control
            .main_loop
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if control.stopped.load(Ordering::Acquire) {
            return;
        }
        *slot = Some(main_loop.clone());
    }

    let _ = context.with_thread_default(|| {
        let Ok(connection) = gio::bus_get_sync(BusType::Session, Some(&control.cancellable)) else {
            return;
        };
        if control.stopped.load(Ordering::Acquire) {
            return;
        }

        let last_scheme = Arc::new(Mutex::new(None::<ColorScheme>));
        let signal_last = Arc::clone(&last_scheme);
        let signal_tx = update_tx.clone();
        let signal_wake = Arc::clone(&wake);
        let _subscription = connection.subscribe_to_signal(
            Some(PORTAL_BUS),
            Some(SETTINGS_INTERFACE),
            Some("SettingChanged"),
            Some(PORTAL_PATH),
            Some(APPEARANCE_NAMESPACE),
            DBusSignalFlags::NONE,
            move |signal| {
                let Some(scheme) = parse_setting_changed(signal.parameters) else {
                    return;
                };
                let mut last = signal_last
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if *last == Some(scheme) {
                    return;
                }
                *last = Some(scheme);
                drop(last);
                if signal_tx.send(scheme).is_ok() {
                    signal_wake();
                }
            },
        );

        let initial = query_portal_scheme(&connection, &control.cancellable).unwrap_or_default();
        {
            let mut last = last_scheme
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *last = Some(initial);
        }
        if ready_tx.send(initial).is_err() && update_tx.send(initial).is_ok() {
            wake();
        }
        if control.stopped.load(Ordering::Acquire) {
            return;
        }
        main_loop.run();
    });
}

fn query_portal_scheme(
    connection: &DBusConnection,
    cancellable: &Cancellable,
) -> Option<ColorScheme> {
    let params = (APPEARANCE_NAMESPACE, COLOR_SCHEME_KEY).to_variant();
    for method in ["ReadOne", "Read"] {
        if let Ok(reply) = connection.call_sync(
            Some(PORTAL_BUS),
            PORTAL_PATH,
            SETTINGS_INTERFACE,
            method,
            Some(&params),
            None,
            DBusCallFlags::NONE,
            QUERY_TIMEOUT_MS,
            Some(cancellable),
        ) {
            return parse_read_reply(&reply);
        }
    }
    None
}

fn session_bus_available(dbus_address: Option<&OsStr>, runtime_dir: Option<&OsStr>) -> bool {
    if dbus_address.is_some_and(|value| !value.is_empty()) {
        return true;
    }
    runtime_dir.is_some_and(|dir| !dir.is_empty() && Path::new(dir).join("bus").exists())
}

fn parse_read_reply(reply: &glib::Variant) -> Option<ColorScheme> {
    extract_u32(reply, 0).and_then(parse_portal_color_scheme)
}

fn parse_setting_changed(parameters: &glib::Variant) -> Option<ColorScheme> {
    if !parameters.is_container() || parameters.n_children() < 3 {
        return None;
    }
    let namespace = parameters.child_value(0).get::<String>()?;
    let key = parameters.child_value(1).get::<String>()?;
    if namespace != APPEARANCE_NAMESPACE || key != COLOR_SCHEME_KEY {
        return None;
    }
    let value = parameters.child_value(2);
    extract_u32(&value, 0).and_then(parse_portal_color_scheme)
}

fn extract_u32(variant: &glib::Variant, depth: usize) -> Option<u32> {
    if depth >= MAX_VARIANT_DEPTH {
        return None;
    }
    if let Some(value) = variant.get::<u32>() {
        return Some(value);
    }
    if variant.type_() == glib::VariantTy::VARIANT {
        return variant
            .get::<glib::Variant>()
            .and_then(|inner| extract_u32(&inner, depth + 1));
    }
    if variant.type_().is_tuple() && variant.n_children() == 1 {
        return extract_u32(&variant.child_value(0), depth + 1);
    }
    None
}

fn parse_portal_color_scheme(value: u32) -> Option<ColorScheme> {
    match value {
        // 0 = no preference (fall back to dark), 1 = prefer dark, 2 = prefer light.
        0 | 1 => Some(ColorScheme::Dark),
        2 => Some(ColorScheme::Light),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicUsize;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "xt-theme-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).expect("create temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn parses_read_one_and_legacy_read_replies() {
        // ReadOne returns (v) where v wraps u32.
        let read_one_light = (2u32.to_variant(),).to_variant();
        let read_one_dark = (1u32.to_variant(),).to_variant();
        let read_one_none = (0u32.to_variant(),).to_variant();
        let read_one_unknown = (99u32.to_variant(),).to_variant();
        assert_eq!(parse_read_reply(&read_one_light), Some(ColorScheme::Light));
        assert_eq!(parse_read_reply(&read_one_dark), Some(ColorScheme::Dark));
        assert_eq!(parse_read_reply(&read_one_none), Some(ColorScheme::Dark));
        assert_eq!(parse_read_reply(&read_one_unknown), None);

        // Legacy Read returns (v) where v wraps another v wrapping u32.
        let read_v1_light = (2u32.to_variant().to_variant(),).to_variant();
        let read_v1_dark = (1u32.to_variant().to_variant(),).to_variant();
        assert_eq!(parse_read_reply(&read_v1_light), Some(ColorScheme::Light));
        assert_eq!(parse_read_reply(&read_v1_dark), Some(ColorScheme::Dark));

        // Wrong type is rejected cleanly.
        let bad_type = ("light".to_variant(),).to_variant();
        assert_eq!(parse_read_reply(&bad_type), None);
    }

    #[test]
    fn parses_setting_changed_signals_and_filters_other_keys() {
        let light = (APPEARANCE_NAMESPACE, COLOR_SCHEME_KEY, 2u32.to_variant()).to_variant();
        assert_eq!(parse_setting_changed(&light), Some(ColorScheme::Light));

        let dark = (APPEARANCE_NAMESPACE, COLOR_SCHEME_KEY, 1u32.to_variant()).to_variant();
        assert_eq!(parse_setting_changed(&dark), Some(ColorScheme::Dark));

        let no_pref = (APPEARANCE_NAMESPACE, COLOR_SCHEME_KEY, 0u32.to_variant()).to_variant();
        assert_eq!(parse_setting_changed(&no_pref), Some(ColorScheme::Dark));

        let other_key = (APPEARANCE_NAMESPACE, "accent-color", 2u32.to_variant()).to_variant();
        assert_eq!(parse_setting_changed(&other_key), None);

        let other_ns = (
            "org.gnome.desktop.interface",
            COLOR_SCHEME_KEY,
            2u32.to_variant(),
        )
            .to_variant();
        assert_eq!(parse_setting_changed(&other_ns), None);

        let wrong_arity = (APPEARANCE_NAMESPACE, COLOR_SCHEME_KEY).to_variant();
        assert_eq!(parse_setting_changed(&wrong_arity), None);
    }

    #[test]
    fn detects_session_bus_availability() {
        assert!(session_bus_available(
            Some(OsStr::new("unix:path=/run/user/1000/bus")),
            None
        ));
        assert!(!session_bus_available(Some(OsStr::new("")), None));
        assert!(!session_bus_available(None, None));

        let dir = TempDir::new();
        assert!(!session_bus_available(None, Some(dir.0.as_os_str())));
        std::fs::write(dir.0.join("bus"), b"").unwrap();
        assert!(session_bus_available(None, Some(dir.0.as_os_str())));
    }
}
