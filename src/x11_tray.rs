//! i3bar and other X11 trays speak XEmbed, not StatusNotifier.
//!
//! Ryme's StatusNotifier icon can register with a watcher and still stay
//! invisible on i3. When an XEmbed tray manager is present, dock there.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ButtonPressEvent, ClientMessageEvent, ConnectionExt, CreateGCAux, CreateWindowAux, EventMask,
    ImageFormat, PropMode, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::COPY_DEPTH_FROM_PARENT;

const ICON_PNG: &[u8] = include_bytes!("../packaging/icon/ryme-48.png");
const MENU_W: u16 = 88;
const MENU_ROW: u16 = 22;
const SYSTEM_TRAY_REQUEST_DOCK: u32 = 0;
const XEMBED_MAPPED: u32 = 1;

static STARTED: AtomicBool = AtomicBool::new(false);
static STOP_FLAG: AtomicBool = AtomicBool::new(false);
static WAKE: OnceLock<(Mutex<bool>, Condvar)> = OnceLock::new();
static THREAD: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

fn wake() -> &'static (Mutex<bool>, Condvar) {
    WAKE.get_or_init(|| (Mutex::new(false), Condvar::new()))
}

fn wait_stop(dur: Duration) -> bool {
    let (lock, cv) = wake();
    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    if *guard || STOP_FLAG.load(Ordering::Acquire) {
        return true;
    }
    let (guard, _) = cv
        .wait_timeout_while(guard, dur, |stop| !*stop)
        .unwrap_or_else(|e| e.into_inner());
    *guard || STOP_FLAG.load(Ordering::Acquire)
}

pub fn available() -> bool {
    tray_manager().is_some()
}

pub fn install() -> Result<(), String> {
    if STARTED.swap(true, Ordering::AcqRel) {
        return Ok(());
    }
    STOP_FLAG.store(false, Ordering::Release);
    {
        let (lock, _) = wake();
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = false;
    }
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let handle = thread::Builder::new()
        .name("ryme-tray".into())
        .spawn(move || {
            if let Err(err) = run(ready_tx) {
                if !STOP_FLAG.load(Ordering::Acquire) {
                    eprintln!("ryme: tray icon failed ({err})");
                }
            }
            STARTED.store(false, Ordering::Release);
        })
        .map_err(|err| {
            STARTED.store(false, Ordering::Release);
            err.to_string()
        })?;
    match ready_rx.recv_timeout(Duration::from_secs(2)) {
        Ok(Ok(())) => {
            *THREAD.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
            Ok(())
        }
        Ok(Err(err)) => {
            request_stop();
            let _ = handle.join();
            STARTED.store(false, Ordering::Release);
            Err(err)
        }
        Err(_) => {
            request_stop();
            let _ = handle.join();
            STARTED.store(false, Ordering::Release);
            Err("tray did not start".to_string())
        }
    }
}

/// Signal the X11 tray loop to exit promptly without joining it.
pub fn request_stop() {
    STOP_FLAG.store(true, Ordering::Release);
    let (lock, cv) = wake();
    *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
    cv.notify_all();
}

/// Stop and join the X11 tray thread, resetting `STARTED`.
pub fn stop() {
    request_stop();
    if let Some(handle) = THREAD.lock().unwrap_or_else(|e| e.into_inner()).take() {
        if handle.thread().id() != thread::current().id() {
            let _ = handle.join();
        }
    }
    STARTED.store(false, Ordering::Release);
}

fn run(ready: std::sync::mpsc::Sender<Result<(), String>>) -> Result<(), String> {
    let result = dock();
    match result {
        Ok(state) => {
            let _ = ready.send(Ok(()));
            event_loop(state)
        }
        Err(err) => {
            let _ = ready.send(Err(err.clone()));
            Err(err)
        }
    }
}

struct Tray {
    conn: RustConnection,
    icon: u32,
    gc: u32,
    size: u16,
    depth: u8,
    pixels: Vec<u8>,
    menu: Option<u32>,
}

fn dock() -> Result<Tray, String> {
    let (conn, screen_num) = x11rb::connect(None).map_err(|err| err.to_string())?;
    let screen = conn
        .setup()
        .roots
        .get(screen_num)
        .ok_or_else(|| "no X screen".to_string())?
        .clone();
    let tray = tray_manager_on(&conn, screen_num).ok_or_else(|| "no XEmbed tray".to_string())?;
    let tray_geom = conn
        .get_geometry(tray)
        .map_err(|err| err.to_string())?
        .reply()
        .map_err(|err| err.to_string())?;
    let mut size = tray_geom.height.clamp(16, 24);
    let icon = conn.generate_id().map_err(|err| err.to_string())?;
    let colormap = screen.default_colormap;
    // Keep the icon unmapped and out of i3's hands. Mapping it on the root
    // window lets i3 frame it as a normal client, and the bar never shows it.
    conn.create_window(
        screen.root_depth,
        icon,
        screen.root,
        0,
        0,
        size,
        size,
        0,
        WindowClass::INPUT_OUTPUT,
        screen.root_visual,
        &CreateWindowAux::new()
            .override_redirect(1)
            .background_pixel(screen.black_pixel)
            .colormap(colormap)
            .event_mask(
                EventMask::EXPOSURE | EventMask::BUTTON_PRESS | EventMask::STRUCTURE_NOTIFY,
            ),
    )
    .map_err(|err| err.to_string())?
    .check()
    .map_err(|err| err.to_string())?;

    let xembed = intern(&conn, b"_XEMBED_INFO")?;
    conn.change_property32(PropMode::REPLACE, icon, xembed, xembed, &[1, XEMBED_MAPPED])
        .map_err(|err| err.to_string())?
        .check()
        .map_err(|err| err.to_string())?;

    let opcode = intern(&conn, b"_NET_SYSTEM_TRAY_OPCODE")?;
    let dock = ClientMessageEvent::new(32, tray, opcode, [0, SYSTEM_TRAY_REQUEST_DOCK, icon, 0, 0]);
    conn.send_event(false, tray, EventMask::NO_EVENT, dock)
        .map_err(|err| err.to_string())?
        .check()
        .map_err(|err| err.to_string())?;
    conn.flush().map_err(|err| err.to_string())?;

    let mut docked = false;
    for _ in 0..50 {
        let tree = conn
            .query_tree(icon)
            .map_err(|err| err.to_string())?
            .reply()
            .map_err(|err| err.to_string())?;
        if tree.parent != screen.root {
            docked = true;
            break;
        }
        if wait_stop(Duration::from_millis(20)) {
            return Err("tray stopped".into());
        }
    }
    if !docked {
        return Err("tray manager did not dock the icon".into());
    }

    let geom = conn
        .get_geometry(icon)
        .map_err(|err| err.to_string())?
        .reply()
        .map_err(|err| err.to_string())?;
    size = geom.width.min(geom.height).clamp(16, 24);

    let gc = conn.generate_id().map_err(|err| err.to_string())?;
    conn.create_gc(gc, icon, &CreateGCAux::new())
        .map_err(|err| err.to_string())?
        .check()
        .map_err(|err| err.to_string())?;
    let pixels = icon_pixels(size, screen.root_depth)?;
    paint(&conn, icon, gc, size, screen.root_depth, &pixels)?;
    conn.flush().map_err(|err| err.to_string())?;
    Ok(Tray {
        conn,
        icon,
        gc,
        size,
        depth: screen.root_depth,
        pixels,
        menu: None,
    })
}

fn event_loop(mut tray: Tray) -> Result<(), String> {
    while !STOP_FLAG.load(Ordering::Acquire) {
        loop {
            match tray.conn.poll_for_event() {
                Ok(Some(event)) => handle_event(&mut tray, event)?,
                Ok(None) => break,
                Err(err) => return Err(err.to_string()),
            }
        }
        tray.conn.flush().map_err(|err| err.to_string())?;
        if wait_stop(Duration::from_millis(25)) {
            break;
        }
    }
    let _ = close_menu(&mut tray);
    Ok(())
}

fn handle_event(tray: &mut Tray, event: Event) -> Result<(), String> {
    match event {
        Event::Expose(expose) if expose.window == tray.icon => {
            paint(
                &tray.conn,
                tray.icon,
                tray.gc,
                tray.size,
                tray.depth,
                &tray.pixels,
            )?;
        }
        Event::ButtonPress(press) if press.event == tray.icon => {
            on_icon_click(tray, press)?;
        }
        Event::ButtonPress(press) if tray.menu == Some(press.event) => {
            on_menu_click(tray, press)?;
        }
        Event::Expose(expose) if tray.menu == Some(expose.window) => {
            if let Some(menu) = tray.menu {
                paint_menu(&tray.conn, menu)?;
            }
        }
        Event::ConfigureNotify(configure) if configure.window == tray.icon => {
            let size = configure.width.min(configure.height).clamp(16, 24);
            if size != tray.size {
                tray.size = size;
                tray.pixels = icon_pixels(size, tray.depth)?;
            }
            paint(
                &tray.conn,
                tray.icon,
                tray.gc,
                tray.size,
                tray.depth,
                &tray.pixels,
            )?;
        }
        Event::ClientMessage(_) | Event::DestroyNotify(_) | Event::ReparentNotify(_) => {}
        _ => {}
    }
    Ok(())
}

fn on_icon_click(tray: &mut Tray, press: ButtonPressEvent) -> Result<(), String> {
    if press.detail == 1 {
        close_menu(tray)?;
        crate::single::show_now();
        return Ok(());
    }
    if press.detail == 3 {
        open_menu(tray, press.root_x, press.root_y)?;
    }
    Ok(())
}

fn on_menu_click(tray: &mut Tray, press: ButtonPressEvent) -> Result<(), String> {
    let row = (press.event_y.max(0) as u16) / MENU_ROW;
    close_menu(tray)?;
    match row {
        0 => crate::single::show_now(),
        1 => {
            if let Some(stop) = crate::linux_tray::shutdown() {
                stop.toggle_mute();
            }
        }
        2 => crate::linux_tray::quit(),
        _ => {}
    }
    Ok(())
}

fn open_menu(tray: &mut Tray, x: i16, y: i16) -> Result<(), String> {
    close_menu(tray)?;
    let screen = &tray.conn.setup().roots[0];
    let menu = tray.conn.generate_id().map_err(|err| err.to_string())?;
    let height = MENU_ROW * 3;
    let top = y.saturating_sub(height as i16 + 4);
    tray.conn
        .create_window(
            COPY_DEPTH_FROM_PARENT,
            menu,
            screen.root,
            x.saturating_sub(MENU_W as i16 / 2),
            top,
            MENU_W,
            height,
            1,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new()
                .override_redirect(1)
                .background_pixel(0x00181925)
                .border_pixel(0x0045475a)
                .event_mask(EventMask::EXPOSURE | EventMask::BUTTON_PRESS),
        )
        .map_err(|err| err.to_string())?
        .check()
        .map_err(|err| err.to_string())?;
    tray.conn
        .map_window(menu)
        .map_err(|err| err.to_string())?
        .check()
        .map_err(|err| err.to_string())?;
    tray.menu = Some(menu);
    paint_menu(&tray.conn, menu)?;
    Ok(())
}

fn close_menu(tray: &mut Tray) -> Result<(), String> {
    if let Some(menu) = tray.menu.take() {
        tray.conn
            .destroy_window(menu)
            .map_err(|err| err.to_string())?
            .check()
            .map_err(|err| err.to_string())?;
    }
    Ok(())
}

fn paint_menu(conn: &RustConnection, menu: u32) -> Result<(), String> {
    let gc = conn.generate_id().map_err(|err| err.to_string())?;
    conn.create_gc(
        gc,
        menu,
        &CreateGCAux::new()
            .foreground(0x00cdd6f4)
            .background(0x00181925),
    )
    .map_err(|err| err.to_string())?
    .check()
    .map_err(|err| err.to_string())?;
    let font = conn.generate_id().map_err(|err| err.to_string())?;
    conn.open_font(font, b"fixed")
        .map_err(|err| err.to_string())?
        .check()
        .map_err(|err| err.to_string())?;
    conn.change_gc(gc, &x11rb::protocol::xproto::ChangeGCAux::new().font(font))
        .map_err(|err| err.to_string())?
        .check()
        .map_err(|err| err.to_string())?;
    for (i, label) in ["Show", "Mute", "Quit"].iter().enumerate() {
        let y = (i as i16 + 1) * MENU_ROW as i16 - 7;
        conn.image_text8(menu, gc, 10, y, label.as_bytes())
            .map_err(|err| err.to_string())?;
    }
    conn.close_font(font).map_err(|err| err.to_string())?;
    conn.free_gc(gc).map_err(|err| err.to_string())?;
    Ok(())
}

fn paint(
    conn: &RustConnection,
    window: u32,
    gc: u32,
    size: u16,
    depth: u8,
    pixels: &[u8],
) -> Result<(), String> {
    conn.put_image(
        ImageFormat::Z_PIXMAP,
        window,
        gc,
        size,
        size,
        0,
        0,
        0,
        depth,
        pixels,
    )
    .map_err(|err| err.to_string())?;
    Ok(())
}

fn icon_pixels(size: u16, depth: u8) -> Result<Vec<u8>, String> {
    let (src_w, src_h, rgba) = decode_icon()?;
    let mut out = Vec::with_capacity(size as usize * size as usize * 4);
    for y in 0..size {
        for x in 0..size {
            let sx = (x as u32 * src_w / size as u32) as usize;
            let sy = (y as u32 * src_h / size as u32) as usize;
            let i = (sy * src_w as usize + sx) * 4;
            let r = rgba[i];
            let g = rgba[i + 1];
            let b = rgba[i + 2];
            let a = rgba[i + 3] as u16;
            let bg = 0x18u16;
            let blend = |c: u8| -> u8 { ((c as u16 * a + bg * (255 - a)) / 255) as u8 };
            let (r, g, b) = (blend(r), blend(g), blend(b));
            if depth > 24 {
                out.extend_from_slice(&[b, g, r, 255]);
            } else {
                out.extend_from_slice(&[b, g, r, 0]);
            }
        }
    }
    Ok(out)
}

fn decode_icon() -> Result<(u32, u32, Vec<u8>), String> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(ICON_PNG));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().map_err(|err| err.to_string())?;
    let mut buf = vec![0; reader.output_buffer_size().ok_or("icon too large")?];
    let info = reader.next_frame(&mut buf).map_err(|err| err.to_string())?;
    let rgba = match info.color_type {
        png::ColorType::Rgba => buf[..info.buffer_size()].to_vec(),
        png::ColorType::Rgb => buf[..info.buffer_size()]
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|px| [px[0], px[1], px[2], 255])
            .collect(),
        other => return Err(format!("icon color {other:?}")),
    };
    Ok((info.width, info.height, rgba))
}

fn tray_manager() -> Option<u32> {
    let (conn, screen) = x11rb::connect(None).ok()?;
    tray_manager_on(&conn, screen)
}

fn tray_manager_on(conn: &RustConnection, screen: usize) -> Option<u32> {
    let name = format!("_NET_SYSTEM_TRAY_S{screen}");
    let atom = intern(conn, name.as_bytes()).ok()?;
    let owner = conn.get_selection_owner(atom).ok()?.reply().ok()?.owner;
    (owner != 0).then_some(owner)
}

fn intern(conn: &RustConnection, name: &[u8]) -> Result<u32, String> {
    Ok(conn
        .intern_atom(false, name)
        .map_err(|err| err.to_string())?
        .reply()
        .map_err(|err| err.to_string())?
        .atom)
}
