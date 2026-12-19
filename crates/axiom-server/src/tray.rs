use axiom_shared::{APP_LICENSE, APP_LICENSE_NAME, APP_REPOSITORY_URL};
use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;
use tracing_subscriber::fmt::MakeWriter;

const MAX_LOG_RING_LINES: usize = 500;
const MAX_STARTUP_LOG_BYTES: u64 = 5 * 1024 * 1024;
pub const ICON_SIZE: u32 = 32;

/// Runtime metadata displayed in the system tray tooltip, menu, and About dialog.
#[derive(Clone, Debug)]
pub struct TrayConfig {
    pub port: u16,
    pub data_dir: PathBuf,
    pub log_path: PathBuf,
    pub version: String,
}

impl TrayConfig {
    pub fn app_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    pub fn logs_url(&self) -> String {
        format!("http://127.0.0.1:{}/settings?tab=logs", self.port)
    }

    pub fn about_url(&self) -> String {
        format!("http://127.0.0.1:{}/settings?tab=about", self.port)
    }

    pub fn tooltip(&self) -> String {
        format!("Axiom {} — Online (127.0.0.1:{})", self.version, self.port)
    }

    pub fn status_label(&self) -> String {
        format!("Axiom {} — Online (:{})", self.version, self.port)
    }

    pub fn about_text(&self) -> String {
        format!(
            "Axiom {version}\n\
             Pure-Rust Local-First Email Intelligence Platform\n\n\
             Status: Online at {url}\n\
             Data Directory: {data}\n\
             Log File: {log}\n\n\
             License: {lic_name} ({lic})\n\
             Repository: {repo}",
            version = self.version,
            url = self.app_url(),
            data = self.data_dir.display(),
            log = self.log_path.display(),
            lic_name = APP_LICENSE_NAME,
            lic = APP_LICENSE,
            repo = APP_REPOSITORY_URL,
        )
    }
}

/// Returns `true` when CLI arguments indicate a terminal invocation (help, version,
/// password reset, or explicit `--no-tray`) that should attach to the parent console on Windows.
pub fn should_attach_parent_console(args: &[OsString]) -> bool {
    args.iter().skip(1).any(|arg| {
        let s = arg.to_string_lossy();
        matches!(
            s.as_ref(),
            "-h" | "--help" | "-V" | "--version" | "--reset-admin-password" | "--no-tray"
        ) || s.starts_with("--reset-admin-password=")
    })
}

/// On Windows (`windows_subsystem = "windows"`), attaches to the parent PowerShell/cmd console
/// only when invoked with CLI flags (`--help`, `--reset-admin-password`, `--no-tray`, etc.).
/// Returns `true` if stdout/stderr is attached to a parent console.
pub fn attach_parent_console_if_cli_invoked() -> bool {
    let args: Vec<OsString> = std::env::args_os().collect();
    if !should_attach_parent_console(&args) {
        return false;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
        // SAFETY: Win32 AttachConsole with ATTACH_PARENT_PROCESS is safe before stdout/stderr use.
        unsafe { AttachConsole(ATTACH_PARENT_PROCESS) != 0 }
    }
    #[cfg(not(windows))]
    {
        true
    }
}

/// Thread-safe log tee that writes `tracing` output into:
/// 1. A bounded in-memory ring buffer (`recent_lines`) for instant replay into an on-demand console
/// 2. `<data_dir>/axiom.log` (truncated on startup if > 5 MiB)
/// 3. Standard error (when running in terminal / `--no-tray` mode)
/// 4. The live on-demand Win32 console (on Windows when allocated via Tray → Open Console)
pub struct LogSink {
    log_path: PathBuf,
    ring: Mutex<VecDeque<String>>,
    pending_line: Mutex<String>,
    file: Mutex<Option<File>>,
    write_to_stderr: bool,
    live_console_enabled: AtomicBool,
}

impl LogSink {
    pub fn new(data_dir: &Path, write_to_stderr: bool) -> Arc<Self> {
        let _ = std::fs::create_dir_all(data_dir);
        let log_path = data_dir.join("axiom.log");

        // Prevent unbounded disk growth across long-lived restarts.
        if let Ok(meta) = std::fs::metadata(&log_path) {
            if meta.len() > MAX_STARTUP_LOG_BYTES {
                let _ = OpenOptions::new()
                    .write(true)
                    .truncate(true)
                    .open(&log_path);
            }
        }

        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .ok();

        Arc::new(Self {
            log_path,
            ring: Mutex::new(VecDeque::with_capacity(MAX_LOG_RING_LINES)),
            pending_line: Mutex::new(String::new()),
            file: Mutex::new(file),
            write_to_stderr,
            live_console_enabled: AtomicBool::new(false),
        })
    }

    pub fn log_path(&self) -> &Path {
        &self.log_path
    }

    pub fn recent_lines(&self) -> Vec<String> {
        let guard = self.ring.lock().unwrap_or_else(|e| e.into_inner());
        guard.iter().cloned().collect()
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn set_live_console_enabled(&self, enabled: bool) {
        self.live_console_enabled.store(enabled, Ordering::Release);
    }

    pub fn record_bytes(&self, bytes: &[u8]) {
        let text = String::from_utf8_lossy(bytes);

        if self.write_to_stderr {
            let mut stderr = io::stderr().lock();
            let _ = stderr.write_all(bytes);
        }

        if let Ok(mut file_guard) = self.file.lock() {
            if let Some(ref mut f) = *file_guard {
                let _ = f.write_all(bytes);
                let _ = f.flush();
            }
        }

        #[cfg(windows)]
        if self.live_console_enabled.load(Ordering::Acquire) {
            win_tray::write_to_allocated_console(&text);
        }

        if let (Ok(mut pending), Ok(mut ring)) = (self.pending_line.lock(), self.ring.lock()) {
            pending.push_str(&text);
            while let Some(pos) = pending.find('\n') {
                let mut line = pending.drain(..=pos).collect::<String>();
                if line.ends_with('\n') {
                    line.pop();
                }
                if line.ends_with('\r') {
                    line.pop();
                }
                if ring.len() >= MAX_LOG_RING_LINES {
                    ring.pop_front();
                }
                ring.push_back(line);
            }
            if pending.len() > 8192 {
                let chunk = std::mem::take(&mut *pending);
                if ring.len() >= MAX_LOG_RING_LINES {
                    ring.pop_front();
                }
                ring.push_back(chunk);
            }
        }
    }
}

#[derive(Clone)]
pub struct LogTeeMakeWriter {
    sink: Arc<LogSink>,
}

impl LogTeeMakeWriter {
    pub fn new(sink: Arc<LogSink>) -> Self {
        Self { sink }
    }
}

pub struct LogTeeWriter {
    sink: Arc<LogSink>,
}

impl Write for LogTeeWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.sink.record_bytes(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for LogTeeMakeWriter {
    type Writer = LogTeeWriter;

    fn make_writer(&'a self) -> Self::Writer {
        LogTeeWriter {
            sink: self.sink.clone(),
        }
    }
}

/// Generates a crisp 32x32 RGBA Axiom badge icon matching the Axiom brand mark:
/// - Rounded warm bronze square (#948072) with subtle highlight border
/// - White paper-plane mark pointing up-right
/// - Emerald green online indicator dot in the bottom-right corner
pub fn generate_axiom_icon_rgba() -> (u32, u32, Vec<u8>) {
    let w = ICON_SIZE;
    let h = ICON_SIZE;
    let mut data = vec![0u8; (w * h * 4) as usize];

    let signed_dist_triangle =
        |px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32, cx: f32, cy: f32| -> f32 {
            let edge_dist = |x0: f32, y0: f32, x1: f32, y1: f32| -> (f32, f32) {
                let ex = x1 - x0;
                let ey = y1 - y0;
                let wx = px - x0;
                let wy = py - y0;
                let len_sq = ex * ex + ey * ey;
                let t = if len_sq > 0.0 {
                    ((wx * ex + wy * ey) / len_sq).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let dx = wx - ex * t;
                let dy = wy - ey * t;
                let d = (dx * dx + dy * dy).sqrt();
                let cross = ex * wy - ey * wx;
                (d, cross)
            };
            let (d0, c0) = edge_dist(ax, ay, bx, by);
            let (d1, c1) = edge_dist(bx, by, cx, cy);
            let (d2, c2) = edge_dist(cx, cy, ax, ay);
            let min_d = d0.min(d1).min(d2);
            let all_pos = c0 >= 0.0 && c1 >= 0.0 && c2 >= 0.0;
            let all_neg = c0 <= 0.0 && c1 <= 0.0 && c2 <= 0.0;
            if all_pos || all_neg {
                -min_d
            } else {
                min_d
            }
        };

    for y in 0..h {
        for x in 0..w {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;

            // Signed distance to a rounded square centered at (16, 16), half-size 14.5, radius 6.0
            let rx = (px - 16.0).abs() - 8.5;
            let ry = (py - 16.0).abs() - 8.5;
            let outside = (rx.max(0.0).powi(2) + ry.max(0.0).powi(2)).sqrt();
            let inside = rx.max(ry).min(0.0);
            let sdf_box = outside + inside - 6.0;

            let bg_alpha = (0.75 - sdf_box).clamp(0.0, 1.0);
            let mut r = 0.0f32;
            let mut g = 0.0f32;
            let mut b = 0.0f32;
            let mut a = 0.0f32;

            if bg_alpha > 0.0 {
                let t = (py / h as f32).clamp(0.0, 1.0);
                // Warm brand bronze gradient (#a18d7f -> #8b7667, centered on #948072)
                r = 161.0 * (1.0 - t) + 139.0 * t;
                g = 141.0 * (1.0 - t) + 118.0 * t;
                b = 127.0 * (1.0 - t) + 103.0 * t;
                a = bg_alpha;

                // Subtle crisp rim highlight
                if sdf_box > -1.25 && sdf_box <= 0.0 {
                    let rim = 0.22;
                    r = r * (1.0 - rim) + 245.0 * rim;
                    g = g * (1.0 - rim) + 240.0 * rim;
                    b = b * (1.0 - rim) + 235.0 * rim;
                }

                // Crisp white two-wing paper plane (matching the Axiom bronze square mark)
                let d_top_wing = signed_dist_triangle(px, py, 5.8, 15.0, 23.8, 7.2, 13.6, 16.8);
                let d_bot_wing = signed_dist_triangle(px, py, 15.6, 18.2, 23.8, 7.2, 17.6, 25.0);
                let d_plane = d_top_wing.min(d_bot_wing);
                let glyph_cov = (0.65 - d_plane).clamp(0.0, 1.0);
                if glyph_cov > 0.0 {
                    r = r * (1.0 - glyph_cov) + 255.0 * glyph_cov;
                    g = g * (1.0 - glyph_cov) + 255.0 * glyph_cov;
                    b = b * (1.0 - glyph_cov) + 255.0 * glyph_cov;
                }
            }

            // Emerald online status dot at bottom-right (25.5, 25.5) with dark slate ring
            let d_dot = ((px - 25.5).powi(2) + (py - 25.5).powi(2)).sqrt();
            let ring_cov = (5.4 - d_dot).clamp(0.0, 1.0);
            if ring_cov > 0.0 {
                r = r * (1.0 - ring_cov) + 15.0 * ring_cov;
                g = g * (1.0 - ring_cov) + 23.0 * ring_cov;
                b = b * (1.0 - ring_cov) + 42.0 * ring_cov;
                a = a.max(ring_cov);
            }
            let dot_cov = (3.8 - d_dot).clamp(0.0, 1.0);
            if dot_cov > 0.0 {
                r = r * (1.0 - dot_cov) + 34.0 * dot_cov;
                g = g * (1.0 - dot_cov) + 197.0 * dot_cov;
                b = b * (1.0 - dot_cov) + 94.0 * dot_cov;
                a = a.max(dot_cov);
            }

            let idx = ((y * w + x) * 4) as usize;
            data[idx] = r.round().clamp(0.0, 255.0) as u8;
            data[idx + 1] = g.round().clamp(0.0, 255.0) as u8;
            data[idx + 2] = b.round().clamp(0.0, 255.0) as u8;
            data[idx + 3] = (a * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }

    (w, h, data)
}

/// Converts RGBA8 pixels to network-byte-order ARGB32 (`[A, R, G, B]`) required by Freedesktop/KDE SNI.
pub fn rgba_to_argb_be(rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rgba.len());
    for &[r, g, b, a] in rgba.as_chunks::<4>().0 {
        out.extend_from_slice(&[a, r, g, b]);
    }
    out
}

/// Converts RGBA8 pixels to Win32 32-bit DIB BGRA (`[B, G, R, A]`) format.
pub fn rgba_to_bgra(rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rgba.len());
    for &[r, g, b, a] in rgba.as_chunks::<4>().0 {
        out.extend_from_slice(&[b, g, r, a]);
    }
    out
}

fn open_url_detached(url: String) {
    std::thread::spawn(move || {
        if let Err(err) = open::that(&url) {
            tracing::warn!(%url, %err, "Failed to open URL in default browser");
        }
    });
}

/// On Windows GUI launches, shows a native error dialog if server startup fails
/// (for example, if the configured port is already in use by another Axiom instance).
pub fn show_startup_error_dialog(message: &str) {
    #[cfg(windows)]
    {
        win_tray::show_error_dialog(message);
    }
    #[cfg(not(windows))]
    {
        let _ = message;
    }
}

/// Handle controlling the lifetime of the active OS system tray icon.
pub struct TrayHandle {
    #[cfg(target_os = "linux")]
    linux_handle: Arc<tokio::sync::Mutex<Option<ksni::Handle<linux_tray::AxiomLinuxTray>>>>,
    #[cfg(windows)]
    win_handle: Option<win_tray::WinTrayHandle>,
}

impl TrayHandle {
    pub fn noop() -> Self {
        Self {
            #[cfg(target_os = "linux")]
            linux_handle: Arc::new(tokio::sync::Mutex::new(None)),
            #[cfg(windows)]
            win_handle: None,
        }
    }

    pub async fn shutdown(self) {
        #[cfg(target_os = "linux")]
        if let Some(handle) = self.linux_handle.lock().await.take() {
            handle.shutdown().await;
        }
        #[cfg(windows)]
        if let Some(handle) = self.win_handle {
            handle.shutdown();
        }
    }
}

/// Spawns the OS-native system tray icon when `enabled == true`.
/// On headless Linux environments without a StatusNotifierWatcher, logs and continues cleanly.
pub async fn spawn_tray(
    enabled: bool,
    cfg: TrayConfig,
    log_sink: Arc<LogSink>,
    shutdown_token: CancellationToken,
) -> TrayHandle {
    if !enabled {
        return TrayHandle::noop();
    }

    #[cfg(target_os = "linux")]
    {
        let _ = log_sink;
        linux_tray::spawn(cfg, shutdown_token).await
    }

    #[cfg(windows)]
    {
        win_tray::spawn(cfg, log_sink, shutdown_token)
    }

    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = (cfg, log_sink, shutdown_token);
        TrayHandle::noop()
    }
}

#[cfg(target_os = "linux")]
mod linux_tray {
    use super::*;
    use ksni::{menu::StandardItem, Category, Icon, MenuItem, Status, ToolTip, Tray, TrayMethods};
    use std::process::{Command, Stdio};

    pub struct AxiomLinuxTray {
        cfg: TrayConfig,
        shutdown_token: CancellationToken,
    }

    fn open_linux_console_or_logs(log_path: PathBuf, fallback_logs_url: String) {
        std::thread::spawn(move || {
            let log_str = log_path.to_string_lossy().to_string();
            let candidates: &[(&str, &[&str])] = &[
                ("x-terminal-emulator", &["-e", "tail", "-n", "200", "-f", &log_str]),
                ("konsole", &["-e", "tail", "-n", "200", "-f", &log_str]),
                ("gnome-terminal", &["--", "tail", "-n", "200", "-f", &log_str]),
                ("xfce4-terminal", &["-e", &format!("tail -n 200 -f '{log_str}'")]),
                ("alacritty", &["-e", "tail", "-n", "200", "-f", &log_str]),
                ("kitty", &["tail", "-n", "200", "-f", &log_str]),
                ("xterm", &["-e", "tail", "-n", "200", "-f", &log_str]),
            ];

            for (bin, args) in candidates {
                if Command::new(bin)
                    .args(*args)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .is_ok()
                {
                    return;
                }
            }

            let _ = open::that(&fallback_logs_url);
        });
    }

    impl Tray for AxiomLinuxTray {
        const MENU_ON_ACTIVATE: bool = false;

        fn id(&self) -> String {
            "axiom-server".to_string()
        }

        fn category(&self) -> Category {
            Category::ApplicationStatus
        }

        fn title(&self) -> String {
            format!("Axiom {}", self.cfg.version)
        }

        fn status(&self) -> Status {
            Status::Active
        }

        fn icon_pixmap(&self) -> Vec<Icon> {
            let (w, h, rgba) = generate_axiom_icon_rgba();
            vec![Icon {
                width: w as i32,
                height: h as i32,
                data: rgba_to_argb_be(&rgba),
            }]
        }

        fn tool_tip(&self) -> ToolTip {
            ToolTip {
                icon_name: String::new(),
                icon_pixmap: Vec::new(),
                title: format!("Axiom {}", self.cfg.version),
                description: format!("Online at {}", self.cfg.app_url()),
            }
        }

        fn activate(&mut self, _x: i32, _y: i32) {
            open_url_detached(self.cfg.app_url());
        }

        fn menu(&self) -> Vec<MenuItem<Self>> {
            vec![
                MenuItem::Standard(StandardItem {
                    label: self.cfg.status_label(),
                    enabled: false,
                    ..Default::default()
                }),
                MenuItem::Separator,
                MenuItem::Standard(StandardItem {
                    label: "Open Axiom".to_string(),
                    activate: Box::new(|this: &mut Self| {
                        open_url_detached(this.cfg.app_url());
                    }),
                    ..Default::default()
                }),
                MenuItem::Standard(StandardItem {
                    label: "Open Console (Logs)".to_string(),
                    activate: Box::new(|this: &mut Self| {
                        open_linux_console_or_logs(
                            this.cfg.log_path.clone(),
                            this.cfg.logs_url(),
                        );
                    }),
                    ..Default::default()
                }),
                MenuItem::Standard(StandardItem {
                    label: "About Axiom".to_string(),
                    activate: Box::new(|this: &mut Self| {
                        open_url_detached(this.cfg.about_url());
                    }),
                    ..Default::default()
                }),
                MenuItem::Separator,
                MenuItem::Standard(StandardItem {
                    label: "Exit Axiom".to_string(),
                    activate: Box::new(|this: &mut Self| {
                        tracing::info!("Exit requested from Linux system tray");
                        this.shutdown_token.cancel();
                    }),
                    ..Default::default()
                }),
            ]
        }
    }

    pub async fn spawn(cfg: TrayConfig, shutdown_token: CancellationToken) -> TrayHandle {
        let tray = AxiomLinuxTray {
            cfg,
            shutdown_token: shutdown_token.clone(),
        };
        match tray.spawn().await {
            Ok(handle) => {
                tracing::info!("Linux system tray icon registered via D-Bus StatusNotifierItem");
                let shared = Arc::new(tokio::sync::Mutex::new(Some(handle)));
                let shared_bg = shared.clone();
                tokio::spawn(async move {
                    shutdown_token.cancelled().await;
                    if let Some(h) = shared_bg.lock().await.take() {
                        h.shutdown().await;
                    }
                });
                TrayHandle {
                    linux_handle: shared,
                }
            }
            Err(err) => {
                tracing::info!(
                    %err,
                    "Linux system tray unavailable (headless or no StatusNotifierWatcher); continuing without tray icon"
                );
                TrayHandle {
                    linux_handle: Arc::new(tokio::sync::Mutex::new(None)),
                }
            }
        }
    }
}

#[cfg(windows)]
mod win_tray {
    use super::*;
    use std::ffi::c_void;
    use std::mem::{size_of, zeroed};
    use std::ptr::{null, null_mut};
    use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
    use std::sync::{mpsc, OnceLock};
    use windows_sys::core::BOOL;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{
        CreateBitmap, CreateDIBSection, DeleteObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
        DIB_RGB_COLORS,
    };
    use windows_sys::Win32::System::Console::{
        AllocConsole, GetConsoleWindow, GetStdHandle, SetConsoleCtrlHandler, SetConsoleTitleW,
        WriteConsoleW, CTRL_BREAK_EVENT, CTRL_CLOSE_EVENT, CTRL_C_EVENT, STD_OUTPUT_HANDLE,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
        DeleteMenu, DestroyIcon, DestroyMenu, DispatchMessageW, GetCursorPos, GetMessageW,
        GetSystemMenu, MessageBoxW, PostMessageW, PostQuitMessage, RegisterClassW,
        RegisterWindowMessageW, SetForegroundWindow, ShowWindow, TrackPopupMenu, TranslateMessage,
        HICON, ICONINFO, MB_ICONERROR, MB_ICONINFORMATION, MB_OK, MF_BYCOMMAND, MF_DISABLED,
        MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG, SC_CLOSE, SW_HIDE, SW_SHOW, TPM_BOTTOMALIGN,
        TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTALIGN, WM_APP, WM_CLOSE, WM_CONTEXTMENU, WM_DESTROY,
        WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WNDCLASSW,
    };

    const WM_TRAY_ICON: u32 = WM_APP + 1;
    const TRAY_UID: u32 = 1;
    const ID_STATUS: usize = 1000;
    const ID_OPEN_APP: usize = 1001;
    const ID_TOGGLE_CONSOLE: usize = 1002;
    const ID_ABOUT: usize = 1003;
    const ID_EXIT: usize = 1004;

    struct WinTrayState {
        cfg: TrayConfig,
        log_sink: Arc<LogSink>,
        shutdown_token: CancellationToken,
        console_allocated: AtomicBool,
        console_visible: AtomicBool,
        hicon: AtomicIsize,
        taskbar_created_msg: AtomicU32,
    }

    static TRAY_STATE: OnceLock<Arc<WinTrayState>> = OnceLock::new();
    static CONSOLE_SHUTDOWN: OnceLock<CancellationToken> = OnceLock::new();

    pub struct WinTrayHandle {
        hwnd: Arc<AtomicIsize>,
        join: Option<std::thread::JoinHandle<()>>,
    }

    impl WinTrayHandle {
        pub fn shutdown(mut self) {
            let raw = self.hwnd.swap(0, Ordering::AcqRel);
            if raw != 0 {
                // SAFETY: Valid hidden tray window HWND owned by our tray thread.
                unsafe {
                    PostMessageW(raw as HWND, WM_CLOSE, 0, 0);
                }
            }
            if let Some(j) = self.join.take() {
                let _ = j.join();
            }
        }
    }

    pub fn show_error_dialog(message: &str) {
        let body_w = to_wide_null(message);
        let title_w = to_wide_null("Axiom — Startup Error");
        // SAFETY: Standard Win32 informational error MessageBoxW.
        unsafe {
            MessageBoxW(
                null_mut(),
                body_w.as_ptr(),
                title_w.as_ptr(),
                MB_OK | MB_ICONERROR,
            );
        }
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn write_to_allocated_console(text: &str) {
        if text.is_empty() {
            return;
        }
        // SAFETY: Writes UTF-16 text directly to the active Win32 console handle if present.
        unsafe {
            let handle = GetStdHandle(STD_OUTPUT_HANDLE);
            if handle.is_null() || handle as isize == -1 {
                return;
            }
            let wide: Vec<u16> = text.encode_utf16().collect();
            let mut written: u32 = 0;
            let _ = WriteConsoleW(
                handle,
                wide.as_ptr(),
                wide.len() as u32,
                &mut written,
                null(),
            );
        }
    }

    unsafe extern "system" fn console_ctrl_handler(ctrl_type: u32) -> BOOL {
        if matches!(ctrl_type, CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT) {
            if let Some(tok) = CONSOLE_SHUTDOWN.get() {
                tok.cancel();
            }
            1
        } else {
            0
        }
    }

    fn toggle_console(state: &WinTrayState) {
        if !state.console_allocated.load(Ordering::Acquire) {
            // SAFETY: AllocConsole creates a dedicated conhost window controllable via ShowWindow.
            unsafe {
                let mut console_hwnd = GetConsoleWindow();
                if console_hwnd.is_null() {
                    if AllocConsole() == 0 {
                        open_url_detached(state.cfg.logs_url());
                        return;
                    }
                    console_hwnd = GetConsoleWindow();
                }

                let title = to_wide_null(&format!(
                    "Axiom {} — Live Server Console",
                    state.cfg.version
                ));
                let _ = SetConsoleTitleW(title.as_ptr());

                // Disable the console window's [X] close button so closing it cannot abruptly
                // terminate the background server without WAL checkpointing.
                if !console_hwnd.is_null() {
                    let sys_menu = GetSystemMenu(console_hwnd, 0);
                    if !sys_menu.is_null() {
                        let _ = DeleteMenu(sys_menu, SC_CLOSE, MF_BYCOMMAND);
                    }
                    ShowWindow(console_hwnd, SW_SHOW);
                    SetForegroundWindow(console_hwnd);
                }

                let _ = CONSOLE_SHUTDOWN.set(state.shutdown_token.clone());
                let _ = SetConsoleCtrlHandler(Some(console_ctrl_handler), 1);
            }

            state.console_allocated.store(true, Ordering::Release);
            state.console_visible.store(true, Ordering::Release);
            state.log_sink.set_live_console_enabled(true);

            write_to_allocated_console(&format!(
                "=== Axiom {} Live Server Console ({}) ===\r\n\
                 Use Tray -> Hide Console to hide this window, or Tray -> Exit Axiom to shut down cleanly.\r\n\r\n",
                state.cfg.version,
                state.cfg.app_url()
            ));
            for line in state.log_sink.recent_lines() {
                write_to_allocated_console(&format!("{line}\r\n"));
            }
            return;
        }

        // SAFETY: Console window already exists; toggle visibility safely without killing server.
        unsafe {
            let console_hwnd = GetConsoleWindow();
            if console_hwnd.is_null() {
                return;
            }
            let currently_visible = state.console_visible.load(Ordering::Acquire);
            if currently_visible {
                ShowWindow(console_hwnd, SW_HIDE);
                state.console_visible.store(false, Ordering::Release);
            } else {
                ShowWindow(console_hwnd, SW_SHOW);
                SetForegroundWindow(console_hwnd);
                state.console_visible.store(true, Ordering::Release);
            }
        }
    }

    unsafe fn create_axiom_hicon() -> HICON {
        let (w, h, rgba) = generate_axiom_icon_rgba();
        let bgra = rgba_to_bgra(&rgba);

        let mut bmi: BITMAPINFO = zeroed();
        bmi.bmiHeader = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w as i32,
            biHeight: -(h as i32), // top-down 32-bit BGRA DIB
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            biSizeImage: bgra.len() as u32,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        };

        let mut bits: *mut c_void = null_mut();
        let hbm_color = CreateDIBSection(
            null_mut(),
            &bmi,
            DIB_RGB_COLORS,
            &mut bits,
            null_mut(),
            0,
        );
        if hbm_color.is_null() || bits.is_null() {
            return null_mut();
        }
        std::ptr::copy_nonoverlapping(bgra.as_ptr(), bits as *mut u8, bgra.len());

        let hbm_mask = CreateBitmap(w as i32, h as i32, 1, 1, null());
        let icon_info = ICONINFO {
            fIcon: 1,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: hbm_mask,
            hbmColor: hbm_color,
        };
        let hicon = CreateIconIndirect(&icon_info);

        let _ = DeleteObject(hbm_color);
        if !hbm_mask.is_null() {
            let _ = DeleteObject(hbm_mask);
        }
        hicon
    }

    unsafe fn build_notify_data(hwnd: HWND, hicon: HICON, tip: &str) -> NOTIFYICONDATAW {
        let mut nid: NOTIFYICONDATAW = zeroed();
        nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = TRAY_UID;
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = WM_TRAY_ICON;
        nid.hIcon = hicon;

        let tip_wide: Vec<u16> = tip.encode_utf16().collect();
        let copy_len = tip_wide.len().min(nid.szTip.len().saturating_sub(1));
        nid.szTip[..copy_len].copy_from_slice(&tip_wide[..copy_len]);
        nid.szTip[copy_len] = 0;
        nid
    }

    unsafe fn show_context_menu(hwnd: HWND, state: &WinTrayState) {
        let hmenu = CreatePopupMenu();
        if hmenu.is_null() {
            return;
        }

        let status_w = to_wide_null(&state.cfg.status_label());
        let open_w = to_wide_null("Open Axiom");
        let console_label = if state.console_visible.load(Ordering::Acquire) {
            "Hide Console"
        } else {
            "Open Console"
        };
        let console_w = to_wide_null(console_label);
        let about_w = to_wide_null("About Axiom");
        let exit_w = to_wide_null("Exit Axiom");

        let _ = AppendMenuW(
            hmenu,
            MF_STRING | MF_GRAYED | MF_DISABLED,
            ID_STATUS,
            status_w.as_ptr(),
        );
        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, null());
        let _ = AppendMenuW(hmenu, MF_STRING, ID_OPEN_APP, open_w.as_ptr());
        let _ = AppendMenuW(hmenu, MF_STRING, ID_TOGGLE_CONSOLE, console_w.as_ptr());
        let _ = AppendMenuW(hmenu, MF_STRING, ID_ABOUT, about_w.as_ptr());
        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, null());
        let _ = AppendMenuW(hmenu, MF_STRING, ID_EXIT, exit_w.as_ptr());

        let mut pt = POINT { x: 0, y: 0 };
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);

        let cmd = TrackPopupMenu(
            hmenu,
            TPM_RIGHTALIGN | TPM_BOTTOMALIGN | TPM_RETURNCMD | TPM_NONOTIFY,
            pt.x,
            pt.y,
            0,
            hwnd,
            null(),
        ) as usize;
        let _ = DestroyMenu(hmenu);
        let _ = PostMessageW(hwnd, WM_NULL, 0, 0);

        match cmd {
            ID_OPEN_APP => open_url_detached(state.cfg.app_url()),
            ID_TOGGLE_CONSOLE => toggle_console(state),
            ID_ABOUT => {
                let text = state.cfg.about_text();
                std::thread::spawn(move || {
                    let body_w = to_wide_null(&text);
                    let title_w = to_wide_null("About Axiom");
                    // SAFETY: Independent thread shows modal informational dialog without blocking tray pump.
                    unsafe {
                        MessageBoxW(
                            null_mut(),
                            body_w.as_ptr(),
                            title_w.as_ptr(),
                            MB_OK | MB_ICONINFORMATION,
                        );
                    }
                });
            }
            ID_EXIT => {
                tracing::info!("Exit requested from Windows system tray");
                state.shutdown_token.cancel();
                let _ = PostMessageW(hwnd, WM_CLOSE, 0, 0);
            }
            _ => {}
        }
    }

    unsafe extern "system" fn tray_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if let Some(state) = TRAY_STATE.get() {
            let taskbar_msg = state.taskbar_created_msg.load(Ordering::Acquire);
            if taskbar_msg != 0 && msg == taskbar_msg {
                let hicon = state.hicon.load(Ordering::Acquire) as HICON;
                let nid = build_notify_data(hwnd, hicon, &state.cfg.tooltip());
                let _ = Shell_NotifyIconW(NIM_ADD, &nid);
                return 0;
            }

            if msg == WM_TRAY_ICON {
                let event = (lparam as u32) & 0xFFFF;
                match event {
                    WM_LBUTTONUP | WM_LBUTTONDBLCLK => {
                        open_url_detached(state.cfg.app_url());
                        return 0;
                    }
                    WM_RBUTTONUP | WM_CONTEXTMENU => {
                        show_context_menu(hwnd, state);
                        return 0;
                    }
                    _ => {}
                }
            }

            if msg == WM_CLOSE {
                let hicon = state.hicon.swap(0, Ordering::AcqRel) as HICON;
                let nid = build_notify_data(hwnd, hicon, "");
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
                if !hicon.is_null() {
                    let _ = DestroyIcon(hicon);
                }
                PostQuitMessage(0);
                return 0;
            }

            if msg == WM_DESTROY {
                PostQuitMessage(0);
                return 0;
            }
        }

        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    pub fn spawn(
        cfg: TrayConfig,
        log_sink: Arc<LogSink>,
        shutdown_token: CancellationToken,
    ) -> TrayHandle {
        let bg_tok = shutdown_token.clone();
        let state = Arc::new(WinTrayState {
            cfg,
            log_sink,
            shutdown_token,
            console_allocated: AtomicBool::new(false),
            console_visible: AtomicBool::new(false),
            hicon: AtomicIsize::new(0),
            taskbar_created_msg: AtomicU32::new(0),
        });
        let _ = TRAY_STATE.set(state.clone());

        let (tx, rx) = mpsc::channel::<isize>();
        let join = std::thread::Builder::new()
            .name("axiom-win-tray".to_string())
            .spawn(move || {
                // SAFETY: Dedicated Win32 GUI message loop thread owns its hidden window and icon.
                unsafe {
                    let hinstance = GetModuleHandleW(null());
                    let class_name = to_wide_null("AxiomTrayWindowClass");
                    let wc = WNDCLASSW {
                        style: 0,
                        lpfnWndProc: Some(tray_wnd_proc),
                        cbClsExtra: 0,
                        cbWndExtra: 0,
                        hInstance: hinstance,
                        hIcon: null_mut(),
                        hCursor: null_mut(),
                        hbrBackground: null_mut(),
                        lpszMenuName: null(),
                        lpszClassName: class_name.as_ptr(),
                    };
                    let _ = RegisterClassW(&wc);

                    let taskbar_msg_name = to_wide_null("TaskbarCreated");
                    let taskbar_msg = RegisterWindowMessageW(taskbar_msg_name.as_ptr());
                    state.taskbar_created_msg.store(taskbar_msg, Ordering::Release);

                    let win_title = to_wide_null("Axiom Tray");
                    let hwnd = CreateWindowExW(
                        0,
                        class_name.as_ptr(),
                        win_title.as_ptr(),
                        0,
                        0,
                        0,
                        0,
                        0,
                        null_mut(),
                        null_mut(),
                        hinstance,
                        null(),
                    );
                    if hwnd.is_null() {
                        let _ = tx.send(0);
                        return;
                    }

                    let hicon = create_axiom_hicon();
                    state.hicon.store(hicon as isize, Ordering::Release);
                    let nid = build_notify_data(hwnd, hicon, &state.cfg.tooltip());
                    let _ = Shell_NotifyIconW(NIM_ADD, &nid);
                    let _ = tx.send(hwnd as isize);

                    let mut msg: MSG = zeroed();
                    while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
            })
            .ok();

        let hwnd_val = rx.recv().unwrap_or(0);
        let shared_hwnd = Arc::new(AtomicIsize::new(hwnd_val));
        if hwnd_val != 0 {
            tracing::info!("Windows system tray icon registered");
            let bg_hwnd = shared_hwnd.clone();
            tokio::spawn(async move {
                bg_tok.cancelled().await;
                let raw = bg_hwnd.swap(0, Ordering::AcqRel);
                if raw != 0 {
                    // SAFETY: Posts WM_CLOSE immediately when shutdown starts so no ghost tray icon lingers.
                    unsafe {
                        PostMessageW(raw as HWND, WM_CLOSE, 0, 0);
                    }
                }
            });
        }
        TrayHandle {
            win_handle: Some(WinTrayHandle {
                hwnd: shared_hwnd,
                join,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn axiom_icon_rgba_and_swizzles_have_valid_dimensions_monogram_and_online_dot() {
        let (w, h, rgba) = generate_axiom_icon_rgba();
        assert_eq!((w, h), (32, 32));
        assert_eq!(rgba.len(), 32 * 32 * 4);

        // Top-left corner outside rounded square must be fully transparent.
        assert_eq!(rgba[3], 0, "outer corner should be transparent");

        // Online emerald dot centered around (25, 25) should be opaque green-dominant.
        let dot_idx = (25 * 32 + 25) * 4;
        assert!(rgba[dot_idx + 3] > 200, "online dot should be opaque");
        assert!(
            rgba[dot_idx + 1] > rgba[dot_idx] && rgba[dot_idx + 1] > rgba[dot_idx + 2],
            "online dot should be green: {:?}",
            &rgba[dot_idx..dot_idx + 4]
        );

        let argb = rgba_to_argb_be(&rgba);
        assert_eq!(argb.len(), rgba.len());
        assert_eq!(argb[dot_idx], rgba[dot_idx + 3]);
        assert_eq!(argb[dot_idx + 1], rgba[dot_idx]);
        assert_eq!(argb[dot_idx + 2], rgba[dot_idx + 1]);
        assert_eq!(argb[dot_idx + 3], rgba[dot_idx + 2]);

        let bgra = rgba_to_bgra(&rgba);
        assert_eq!(bgra.len(), rgba.len());
        assert_eq!(bgra[dot_idx], rgba[dot_idx + 2]);
        assert_eq!(bgra[dot_idx + 1], rgba[dot_idx + 1]);
        assert_eq!(bgra[dot_idx + 2], rgba[dot_idx]);
        assert_eq!(bgra[dot_idx + 3], rgba[dot_idx + 3]);
    }

    #[test]
    fn log_sink_persists_to_file_caps_ring_buffer_and_rotates_oversized_log() {
        let dir = tempfile::tempdir().unwrap();
        let sink = LogSink::new(dir.path(), false);

        for i in 0..(MAX_LOG_RING_LINES + 25) {
            sink.record_bytes(format!("line-{i}\n").as_bytes());
        }

        let recent = sink.recent_lines();
        assert_eq!(recent.len(), MAX_LOG_RING_LINES);
        assert_eq!(recent.first().unwrap(), "line-25");
        assert_eq!(
            recent.last().unwrap(),
            &format!("line-{}", MAX_LOG_RING_LINES + 24)
        );

        let on_disk = std::fs::read_to_string(sink.log_path()).unwrap();
        assert!(on_disk.contains("line-0\n"));
        assert!(on_disk.contains(&format!("line-{}\n", MAX_LOG_RING_LINES + 24)));

        // Verify >5 MiB startup rotation truncates old oversized log cleanly.
        let big = vec![b'x'; (MAX_STARTUP_LOG_BYTES as usize) + 64];
        std::fs::write(sink.log_path(), &big).unwrap();
        let sink2 = LogSink::new(dir.path(), false);
        sink2.record_bytes(b"fresh-start\n");
        let rotated = std::fs::read_to_string(sink2.log_path()).unwrap();
        assert_eq!(rotated, "fresh-start\n");
    }

    #[test]
    fn tray_config_and_cli_console_attach_heuristics_behave_as_expected() {
        let cfg = TrayConfig {
            port: 3300,
            data_dir: PathBuf::from("data"),
            log_path: PathBuf::from("data/axiom.log"),
            version: "v0.1.0-alpha".to_string(),
        };
        assert_eq!(cfg.app_url(), "http://127.0.0.1:3300");
        assert_eq!(cfg.logs_url(), "http://127.0.0.1:3300/settings?tab=logs");
        assert_eq!(cfg.about_url(), "http://127.0.0.1:3300/settings?tab=about");
        assert!(cfg.tooltip().contains("Online"));
        assert!(cfg.status_label().contains(":3300"));
        assert!(cfg.about_text().contains("Apache-2.0"));
        assert!(cfg.about_text().contains(APP_REPOSITORY_URL));

        let as_os = |items: &[&str]| items.iter().map(OsString::from).collect::<Vec<_>>();
        assert!(!should_attach_parent_console(&as_os(&["axiom-server.exe"])));
        assert!(!should_attach_parent_console(&as_os(&[
            "axiom-server.exe",
            "--port",
            "3300",
            "--open"
        ])));
        assert!(should_attach_parent_console(&as_os(&[
            "axiom-server.exe",
            "--help"
        ])));
        assert!(should_attach_parent_console(&as_os(&[
            "axiom-server.exe",
            "--reset-admin-password",
            "NewPass123!"
        ])));
        assert!(should_attach_parent_console(&as_os(&[
            "axiom-server.exe",
            "--reset-admin-password=NewPass123!"
        ])));
        assert!(should_attach_parent_console(&as_os(&[
            "axiom-server.exe",
            "--no-tray"
        ])));
    }
}
