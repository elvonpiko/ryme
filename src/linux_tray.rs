//! Tray icon whose id is the desktop file id.
//!
//! Slint's tray always registers as "slint-tray". GNOME's indicator extension
//! turns that into a second dock entry. This icon is "ryme", and it is a
//! system service so it stays in the top bar instead of the window list.

use std::sync::Mutex;

use ksni::blocking::TrayMethods;
use ksni::menu::StandardItem;

static STOP: Mutex<Option<crate::live::Shutdown>> = Mutex::new(None);
static STATUS: Mutex<String> = Mutex::new(String::new());
static HANDLE: Mutex<Option<ksni::blocking::Handle<LinuxTray>>> = Mutex::new(None);

pub fn set_status(text: &str) {
    *STATUS.lock().unwrap_or_else(|e| e.into_inner()) = text.to_string();
}

struct LinuxTray;

impl ksni::Tray for LinuxTray {
    fn id(&self) -> String {
        "ryme".into()
    }

    fn category(&self) -> ksni::Category {
        ksni::Category::SystemServices
    }

    fn icon_name(&self) -> String {
        "ryme".into()
    }

    fn title(&self) -> String {
        "Ryme".into()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        let description = STATUS.lock().unwrap_or_else(|e| e.into_inner()).clone();
        ksni::ToolTip {
            title: "Ryme".into(),
            description,
            ..Default::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        crate::single::show_now();
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        vec![
            StandardItem {
                label: "Show".into(),
                activate: Box::new(|_| crate::single::show_now()),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Mute".into(),
                activate: Box::new(|_| {
                    if let Some(stop) = STOP.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                        stop.toggle_mute();
                    }
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Quit".into(),
                activate: Box::new(|_| quit()),
                ..Default::default()
            }
            .into(),
        ]
    }
}

pub fn shutdown() -> Option<crate::live::Shutdown> {
    STOP.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

pub fn quit() {
    let stop = STOP.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(stop) = stop {
        stop.request_quit();
    } else {
        let _ = slint::quit_event_loop();
    }
}

/// Signal any active Linux tray thread to exit without blocking or self-joining.
pub fn request_stop() {
    crate::x11_tray::request_stop();
    if let Some(handle) = HANDLE.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        let _ = handle.shutdown();
    }
}

/// Cleanly shut down and join the active tray backend. Call from the main
/// thread after the UI event loop exits.
pub fn stop() {
    crate::x11_tray::stop();
    if let Some(handle) = HANDLE.lock().unwrap_or_else(|e| e.into_inner()).take() {
        handle.shutdown().wait();
    }
    *STOP.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// `Ok` when the icon is up. The shutdown handle comes back when the desktop
/// has no status notifier, so the caller can fall back to another tray.
pub fn install(shutdown: crate::live::Shutdown) -> Result<(), crate::live::Shutdown> {
    *STOP.lock().unwrap_or_else(|e| e.into_inner()) = Some(shutdown);
    // i3bar shows XEmbed icons. A StatusNotifier watcher can still be running
    // from a login helper, and that icon never appears on the i3 bar.
    if crate::x11_tray::available() {
        match crate::x11_tray::install() {
            Ok(()) => return Ok(()),
            Err(err) => eprintln!("ryme: XEmbed tray failed ({err})"),
        }
    }
    match LinuxTray.spawn() {
        Ok(handle) => {
            *HANDLE.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
            Ok(())
        }
        Err(_) => Err(STOP
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .expect("shutdown")),
    }
}
