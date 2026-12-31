//! One Ryme process per desktop session.
//!
//! Closing the card hides it and leaves the call up. A second launch has to
//! reveal that window. Starting another process joins the lobby beside the
//! one that is already there.

use std::sync::Mutex;

use slint::{ComponentHandle, Weak};

static SHOW: Mutex<Option<Weak<crate::MainWindow>>> = Mutex::new(None);

pub fn watch(weak: Weak<crate::MainWindow>) {
    *SHOW.lock().unwrap() = Some(weak);
    #[cfg(unix)]
    spawn_listener();
}

pub fn show_now() {
    let weak = SHOW.lock().unwrap().clone();
    let Some(weak) = weak else {
        return;
    };
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak.upgrade() {
            ui.window().set_minimized(false);
            let _ = ui.window().show();
            if let Some(url) = crate::local::take_staged_invite() {
                ui.invoke_open_invite(url.into());
            }
        }
    });
}

/// Own the session. A handoff retries briefly and does not raise the process
/// that is leaving, so the replacement is not told to exit.
pub fn claim(handoff: bool) -> bool {
    let tries = if handoff { 40 } else { 1 };
    for _ in 0..tries {
        if own(handoff) {
            return true;
        }
        if !handoff {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    false
}

/// Drop the single-instance lock before starting the replacement process.
/// Safe to call repeatedly or concurrently from exit and watchdog paths.
pub fn release() {
    #[cfg(windows)]
    if let Some(handle) = LOCK.lock().unwrap_or_else(|e| e.into_inner()).take() {
        unsafe { CloseHandle(handle as *mut std::ffi::c_void) };
    }
    #[cfg(unix)]
    {
        STOP_LISTENER.store(true, std::sync::atomic::Ordering::Release);
        {
            let (lock, cv) = listener_wake();
            let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
            *stopped = true;
            cv.notify_all();
        }
        *LISTENER.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *SOCKET.lock().unwrap_or_else(|e| e.into_inner()) = None;
        if let Some(handle) = LISTENER_THREAD
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            if handle.thread().id() != std::thread::current().id() {
                let _ = handle.join();
            }
        }
    }
}

fn own(handoff: bool) -> bool {
    #[cfg(windows)]
    {
        win_primary(handoff)
    }
    #[cfg(unix)]
    {
        unix_primary(handoff)
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = handoff;
        true
    }
}

#[cfg(windows)]
pub fn arm() {
    if show_message() != 0 {
        return;
    }
    let name: Vec<u16> = "Ryme.Show\0".encode_utf16().collect();
    let msg = unsafe { RegisterWindowMessageW(name.as_ptr()) };
    if msg != 0 {
        SHOW_MSG.store(msg, std::sync::atomic::Ordering::Release);
    }
}

#[cfg(windows)]
pub fn show_message() -> u32 {
    SHOW_MSG.load(std::sync::atomic::Ordering::Acquire)
}

#[cfg(windows)]
static SHOW_MSG: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

#[cfg(windows)]
static LOCK: Mutex<Option<usize>> = Mutex::new(None);

#[cfg(windows)]
fn win_primary(handoff: bool) -> bool {
    let name: Vec<u16> = "Local\\Ryme\0".encode_utf16().collect();
    let handle = unsafe { CreateMutexW(std::ptr::null(), 1, name.as_ptr()) };
    if handle.is_null() {
        return true;
    }
    if unsafe { GetLastError() } == 183 {
        unsafe { CloseHandle(handle) };
        if !handoff {
            raise_existing();
        }
        return false;
    }
    *LOCK.lock().unwrap() = Some(handle as usize);
    true
}

#[cfg(windows)]
fn raise_existing() {
    let title: Vec<u16> = "ryme\0".encode_utf16().collect();
    let message: Vec<u16> = "Ryme.Show\0".encode_utf16().collect();
    unsafe {
        let hwnd = FindWindowW(std::ptr::null(), title.as_ptr());
        if hwnd.is_null() {
            return;
        }
        let command = if IsIconic(hwnd) != 0 { 9 } else { 5 };
        ShowWindow(hwnd, command);
        SetForegroundWindow(hwnd);
        let msg = RegisterWindowMessageW(message.as_ptr());
        if msg != 0 {
            let mut result = 0usize;
            SendMessageTimeoutW(hwnd, msg, 0, 0, 0x0002, 500, &mut result);
        }
    }
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn CreateMutexW(
        attrs: *const std::ffi::c_void,
        owner: i32,
        name: *const u16,
    ) -> *mut std::ffi::c_void;
    fn GetLastError() -> u32;
    fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
}

#[cfg(windows)]
#[link(name = "user32")]
extern "system" {
    fn FindWindowW(class: *const u16, title: *const u16) -> *mut std::ffi::c_void;
    fn ShowWindow(hwnd: *mut std::ffi::c_void, command: i32) -> i32;
    fn SetForegroundWindow(hwnd: *mut std::ffi::c_void) -> i32;
    fn IsIconic(hwnd: *mut std::ffi::c_void) -> i32;
    fn RegisterWindowMessageW(name: *const u16) -> u32;
    fn SendMessageTimeoutW(
        hwnd: *mut std::ffi::c_void,
        msg: u32,
        wparam: usize,
        lparam: isize,
        flags: u32,
        timeout: u32,
        result: *mut usize,
    ) -> i32;
}

#[cfg(unix)]
static LISTENER: Mutex<Option<std::os::unix::net::UnixListener>> = Mutex::new(None);
#[cfg(unix)]
static LISTENER_THREAD: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);
#[cfg(unix)]
static STOP_LISTENER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
#[cfg(unix)]
static LISTENER_WAKE: std::sync::OnceLock<(Mutex<bool>, std::sync::Condvar)> =
    std::sync::OnceLock::new();

#[cfg(unix)]
fn listener_wake() -> &'static (Mutex<bool>, std::sync::Condvar) {
    LISTENER_WAKE.get_or_init(|| (Mutex::new(false), std::sync::Condvar::new()))
}

/// RAII guard for a claimed Unix domain socket path. Dropping it closes the
/// listener and unlinks the socket file so no stale socket is left behind.
#[cfg(unix)]
pub struct SocketGuard {
    path: std::path::PathBuf,
    listener: Option<std::os::unix::net::UnixListener>,
}

#[cfg(unix)]
impl SocketGuard {
    #[cfg(test)]
    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    #[allow(dead_code)]
    pub fn listener(&self) -> Option<&std::os::unix::net::UnixListener> {
        self.listener.as_ref()
    }
}

#[cfg(unix)]
impl Drop for SocketGuard {
    fn drop(&mut self) {
        self.listener = None;
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Claim an arbitrary Unix socket path for single-instance ownership. Returns
/// `None` if a live listener already accepts connections at `path` or binding
/// fails.
#[cfg(unix)]
pub fn claim_path(path: &std::path::Path) -> Option<SocketGuard> {
    if poke(path) {
        return None;
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::remove_file(path);
    let listener = std::os::unix::net::UnixListener::bind(path).ok()?;
    Some(SocketGuard {
        path: path.to_path_buf(),
        listener: Some(listener),
    })
}

#[cfg(unix)]
fn unix_primary(handoff: bool) -> bool {
    let path = socket_path();
    let _ = handoff;
    let Some(mut guard) = claim_path(&path) else {
        return false;
    };
    let listener = guard.listener.take();
    *LISTENER.lock().unwrap_or_else(|e| e.into_inner()) = listener;
    *SOCKET.lock().unwrap_or_else(|e| e.into_inner()) = Some(guard);
    true
}

#[cfg(unix)]
fn poke(path: &std::path::Path) -> bool {
    std::os::unix::net::UnixStream::connect(path).is_ok()
}

#[cfg(unix)]
fn spawn_listener() {
    let listener = LISTENER
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|listener| listener.try_clone().ok());
    let Some(listener) = listener else {
        return;
    };
    let _ = listener.set_nonblocking(true);
    STOP_LISTENER.store(false, std::sync::atomic::Ordering::Release);
    {
        let (lock, _) = listener_wake();
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = false;
    }
    let handle = std::thread::Builder::new()
        .name("ryme-single".into())
        .spawn(move || loop {
            if STOP_LISTENER.load(std::sync::atomic::Ordering::Acquire) {
                break;
            }
            match listener.accept() {
                Ok(_) => {
                    if STOP_LISTENER.load(std::sync::atomic::Ordering::Acquire) {
                        break;
                    }
                    show_now();
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    let (lock, cv) = listener_wake();
                    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if !*guard {
                        let _ = cv.wait_timeout(guard, std::time::Duration::from_millis(50));
                    }
                }
                Err(_) => break,
            }
        });
    if let Ok(handle) = handle {
        *LISTENER_THREAD.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
    }
}

#[cfg(unix)]
fn socket_path() -> std::path::PathBuf {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            let user = std::env::var("USER").unwrap_or_else(|_| "user".into());
            std::path::PathBuf::from(format!("/tmp/ryme-{user}"))
        });
    dir.join("ryme.sock")
}

#[cfg(unix)]
static SOCKET: Mutex<Option<SocketGuard>> = Mutex::new(None);

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn claim_path_is_exclusive_and_unlinks_on_drop() {
        let dir = std::env::temp_dir().join(format!("ryme-single-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let sock = dir.join("test.sock");
        {
            let guard = claim_path(&sock).expect("first claim should succeed");
            assert!(guard.path().exists());
            assert!(claim_path(&sock).is_none());
        }
        assert!(!sock.exists(), "socket file should be removed on drop");
        release();
        release();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
