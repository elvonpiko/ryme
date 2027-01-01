#![cfg_attr(windows, windows_subsystem = "windows")]

slint::include_modules!();

mod dsp;
mod ear;
#[cfg(test)]
mod echo_test;
mod intent;
mod live;
mod local;
mod mic;
mod playout;
mod shutdown;
mod update;
#[cfg(test)]
mod voice_test;

mod card_shape;
mod place;
mod single;

#[cfg(target_os = "linux")]
mod linux_tray;
#[cfg(target_os = "linux")]
mod x11_frame;
#[cfg(target_os = "linux")]
mod x11_tray;

#[cfg(windows)]
mod win_frame;

use std::sync::{Arc, Mutex};

fn main() -> Result<(), slint::PlatformError> {
    if let Some(invite) = probe_arg() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio");
        rt.block_on(run_probe(&invite));
        return Ok(());
    }
    // i3 and other plain X11 sessions often leave Xft.dpi unset. Winit then
    // guesses 1.5 from a laptop panel, and the card comes out larger than the
    // rest of the desktop. An explicit DPI or scale is left alone.
    #[cfg(target_os = "linux")]
    x11_frame::pin_unscaled_x11();
    if let Some(url) = std::env::args().find(|arg| arg.starts_with("ryme://")) {
        local::stage_invite(&url);
    }
    let handoff = std::env::args().any(|arg| arg == "--handoff");
    if !single::claim(handoff) {
        return Ok(());
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio");
    let ui = MainWindow::new()?;
    // The dock matches this id to ryme.desktop. It has to be set before the
    // window is created, which is the first time the card is shown.
    let _ = slint::set_xdg_app_id("ryme");
    let shutdown = live::attach(&ui, rt.handle());
    let coordinator = shutdown::ShutdownCoordinator::new();
    shutdown::install_signal_handler(coordinator.clone());
    let watchdog: Arc<Mutex<Option<shutdown::WatchdogHandle>>> = Arc::new(Mutex::new(None));
    let quit_now: Arc<dyn Fn() + Send + Sync> = {
        let coord = coordinator.clone();
        let shutdown = shutdown.clone();
        let watchdog = watchdog.clone();
        Arc::new(move || {
            shutdown::perform_shutdown(
                &coord,
                |max| {
                    let mut wd_slot = watchdog.lock().unwrap_or_else(|e| e.into_inner());
                    if wd_slot.is_none() {
                        *wd_slot = Some(shutdown::spawn_exit_watchdog(
                            shutdown::WATCHDOG_DEADLINE,
                            single::release,
                        ));
                    }
                    drop(wd_slot);
                    if shutdown.hang_up() {
                        shutdown.wait_logout(max);
                    }
                },
                || {
                    shutdown.close_all();
                    #[cfg(target_os = "linux")]
                    linux_tray::request_stop();
                    let _ = slint::quit_event_loop();
                },
                || {
                    // single::release() runs after rt.shutdown_timeout() below,
                    // and inside the watchdog if graceful shutdown stalls.
                },
            );
        })
    };
    shutdown.set_quit_handler(quit_now.clone());
    {
        let sig_coord = coordinator.clone();
        let sig_quit = quit_now.clone();
        rt.spawn(async move {
            sig_coord.wait().await;
            let _ = tokio::task::spawn_blocking(move || sig_quit()).await;
        });
    }
    single::watch(ui.as_weak());

    let weak = ui.as_weak();
    ui.on_minimize(move || {
        crate::ear::release_talk();
        if let Some(ui) = weak.upgrade() {
            ui.window().set_minimized(true);
        }
    });

    // Show before the first paint is pumped, so the card can be centered
    // and the system caption can be turned off while it is still unseen.
    let _ = ui.show();

    #[cfg(target_os = "linux")]
    x11_frame::install(&ui);

    #[cfg(windows)]
    win_frame::install(&ui);

    place::install(&ui);

    // Closing the card hides it only during a live call when minimize-to-tray
    // is enabled and a tray icon is active; otherwise it runs the unified quit path.
    {
        let close_shutdown = shutdown.clone();
        let close_ui = ui.as_weak();
        ui.window().on_close_requested(move || {
            crate::ear::release_talk();
            if close_shutdown.should_hide_on_close() {
                if let Some(ui) = close_ui.upgrade() {
                    live::show_minimize_toast(&ui, &close_shutdown);
                }
                return slint::CloseRequestResponse::HideWindow;
            }
            close_shutdown.request_quit();
            slint::CloseRequestResponse::HideWindow
        });
    }

    // Slint's own tray registers as "slint-tray". GNOME treats that as a
    // second application, so the dock shows two windows. The Linux tray uses
    // the desktop id instead. Other desktops keep Slint's tray.
    #[cfg(target_os = "linux")]
    let result = match linux_tray::install(shutdown.clone()) {
        Ok(()) => {
            shutdown.set_has_tray(true);
            slint::run_event_loop_until_quit()
        }
        Err(shutdown) => keep_in_tray(&ui, shutdown),
    };
    #[cfg(not(target_os = "linux"))]
    let result = keep_in_tray(&ui, shutdown.clone());

    coordinator.trigger();
    shutdown.close_all();
    #[cfg(target_os = "linux")]
    linux_tray::stop();
    rt.shutdown_timeout(shutdown::RT_SHUTDOWN_TIMEOUT);
    single::release();
    if let Some(mut wd) = watchdog.lock().unwrap_or_else(|e| e.into_inner()).take() {
        wd.disarm();
    }
    result
}

fn probe_arg() -> Option<String> {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--probe" {
            return args.next();
        }
        if let Some(invite) = arg.strip_prefix("--probe=") {
            return Some(invite.to_string());
        }
    }
    None
}

async fn run_probe(invite: &str) {
    #[cfg(windows)]
    show_probe_console();
    println!("client {}", env!("CARGO_PKG_VERSION"));
    match ryme_server::probe_invite(invite).await {
        Ok(reports) => {
            if reports.is_empty() {
                println!("no address");
                return;
            }
            for report in reports {
                println!(
                    "{} {} {} {}ms",
                    report.transport, report.address, report.outcome, report.millis
                );
            }
        }
        Err(err) => println!("invite {err:?}"),
    }
}

#[cfg(windows)]
fn show_probe_console() {
    use windows_sys::Win32::System::Console::{AllocConsole, AttachConsole, ATTACH_PARENT_PROCESS};
    unsafe {
        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            AllocConsole();
        }
    }
}

fn keep_in_tray(ui: &MainWindow, shutdown: live::Shutdown) -> Result<(), slint::PlatformError> {
    let tray = RymeTray::new()?;
    let weak = ui.as_weak();
    tray.on_show_window(move || {
        if let Some(ui) = weak.upgrade() {
            ui.window().set_minimized(false);
            let _ = ui.window().show();
        }
    });
    let quit_shutdown = shutdown.clone();
    tray.on_quit(move || {
        quit_shutdown.request_quit();
    });
    tray.show()?;
    shutdown.set_has_tray(true);
    let tray_weak = tray.as_weak();
    let ui_weak = ui.as_weak();
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::Repeated,
        std::time::Duration::from_millis(400),
        move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let Some(tray) = tray_weak.upgrade() else {
                return;
            };
            tray.set_mic_status(ui.get_mic_line());
        },
    );
    let result = ui.run();
    timer.stop();
    result
}
