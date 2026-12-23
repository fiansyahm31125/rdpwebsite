//! Local running Windows application window enumeration, capture, and input forwarding.

use std::time::Duration;

use anyhow::{Result, bail};
use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AppWindowInfo {
    pub hwnd: String,
    pub title: String,
    pub process_name: String,
    pub pid: u32,
    pub width: i32,
    pub height: i32,
    pub minimized: bool,
    #[serde(default)]
    pub is_electron: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppWindowsResponse {
    pub supported: bool,
    pub windows: Vec<AppWindowInfo>,
    pub message: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppRestoreRequest {
    pub hwnd: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppRestartCdpRequest {
    pub hwnd: String,
    #[serde(default = "default_electron_cdp_port")]
    pub port: u16,
}

fn default_electron_cdp_port() -> u16 {
    9333
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppRestartCdpResponse {
    pub ok: bool,
    pub process_name: String,
    pub port: u16,
    pub message: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppWsQuery {
    pub hwnd: String,
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub fps: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum AppInputEvent {
    MouseDown {
        x: f64,
        y: f64,
        #[serde(default)]
        button: String,
    },
    MouseMove {
        x: f64,
        y: f64,
    },
    MouseUp {
        x: f64,
        y: f64,
        #[serde(default)]
        button: String,
    },
    Wheel {
        x: f64,
        y: f64,
        #[serde(default, rename = "deltaX")]
        delta_x: f64,
        #[serde(default, rename = "deltaY")]
        delta_y: f64,
    },
    KeyDown {
        key: String,
        #[serde(default)]
        code: String,
        #[serde(default)]
        ctrl: bool,
        #[serde(default)]
        alt: bool,
        #[serde(default)]
        #[allow(dead_code)]
        shift: bool,
        #[serde(default)]
        meta: bool,
    },
    KeyUp {
        key: String,
        #[serde(default)]
        code: String,
        #[serde(default)]
        ctrl: bool,
        #[serde(default)]
        alt: bool,
        #[serde(default)]
        #[allow(dead_code)]
        shift: bool,
        #[serde(default)]
        meta: bool,
    },
    Text {
        text: String,
    },
    SetMode {
        mode: String,
    },
    Pause,
    Resume,
}

pub fn parse_hwnd(raw: &str) -> Result<usize> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 24 || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        bail!("Handle window (HWND) tidak valid.");
    }
    let val: usize = trimmed
        .parse()
        .map_err(|_| anyhow::anyhow!("Handle window (HWND) tidak valid."))?;
    if val == 0 {
        bail!("Handle window (HWND) tidak boleh 0.");
    }
    Ok(val)
}

pub fn normalize_input_mode(raw: &str) -> &'static str {
    if raw.trim().eq_ignore_ascii_case("background") {
        "background"
    } else {
        "compatible"
    }
}

pub fn clamp_norm_coord(v: f64) -> f64 {
    if !v.is_finite() {
        0.0
    } else {
        v.clamp(0.0, 1.0)
    }
}

pub fn map_norm_to_rect(
    norm_x: f64,
    norm_y: f64,
    left: i32,
    top: i32,
    width: i32,
    height: i32,
) -> (i32, i32) {
    let nx = clamp_norm_coord(norm_x);
    let ny = clamp_norm_coord(norm_y);
    let w = width.max(1) as f64;
    let h = height.max(1) as f64;
    let x = left + ((nx * (w - 1.0)).round() as i32);
    let y = top + ((ny * (h - 1.0)).round() as i32);
    (x, y)
}

pub fn encode_frame_packet(width: u32, height: u32, jpeg: &[u8]) -> Vec<u8> {
    let mut packet = Vec::with_capacity(8 + jpeg.len());
    packet.extend_from_slice(&width.to_le_bytes());
    packet.extend_from_slice(&height.to_le_bytes());
    packet.extend_from_slice(jpeg);
    packet
}

#[cfg(any(target_os = "windows", test))]
pub fn is_electron_process(process_name: &str, exe_path: &str) -> bool {
    let name = process_name.trim().to_ascii_lowercase();
    if matches!(
        name.as_str(),
        "chrome.exe" | "brave.exe" | "msedge.exe" | "opera.exe" | "firefox.exe" | "vivaldi.exe"
    ) {
        return false;
    }
    if matches!(
        name.as_str(),
        "githubdesktop.exe"
            | "code.exe"
            | "code - insiders.exe"
            | "cursor.exe"
            | "windsurf.exe"
            | "antigravity.exe"
            | "discord.exe"
            | "discordptb.exe"
            | "discordcanary.exe"
            | "slack.exe"
            | "spotify.exe"
            | "notion.exe"
            | "obsidian.exe"
            | "postman.exe"
            | "insomnia.exe"
            | "figma.exe"
            | "teams.exe"
            | "ms-teams.exe"
            | "signal.exe"
            | "mattermost.exe"
            | "linear.exe"
            | "bruno.exe"
            | "hyper.exe"
            | "tabby.exe"
            | "element.exe"
            | "bitwarden.exe"
    ) {
        return true;
    }
    if !exe_path.is_empty()
        && let Some(dir) = std::path::Path::new(exe_path).parent()
    {
        let candidates = [
            dir.join("resources").join("app.asar"),
            dir.join("resources").join("electron.asar"),
            dir.join("libcef.dll"),
            dir.join("vk_swiftshader.dll"),
        ];
        if candidates.iter().any(|p| p.exists()) {
            return true;
        }
    }
    false
}

#[cfg(any(target_os = "windows", test))]
fn slice_is_all_zero(slice: &[u8]) -> bool {
    if slice.is_empty() {
        return true;
    }
    let step = (slice.len() / 512).max(4) & !3;
    let mut i = 0;
    while i < slice.len() {
        if slice[i] != 0 {
            return false;
        }
        i += step;
    }
    slice.iter().all(|&b| b == 0)
}

pub fn list_windows() -> AppWindowsResponse {
    #[cfg(target_os = "windows")]
    {
        match imp::enum_windows() {
            Ok(windows) => AppWindowsResponse {
                supported: true,
                windows,
                message: None,
            },
            Err(err) => AppWindowsResponse {
                supported: true,
                windows: Vec::new(),
                message: Some(err.to_string()),
            },
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        AppWindowsResponse {
            supported: false,
            windows: Vec::new(),
            message: Some("Fitur App / Window lokal hanya mendukung host Windows.".into()),
        }
    }
}

pub fn restore_window(hwnd_raw: &str) -> Result<()> {
    let hwnd = parse_hwnd(hwnd_raw)?;
    #[cfg(target_os = "windows")]
    {
        imp::restore_window(hwnd)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = hwnd;
        bail!("Fitur App / Window lokal hanya mendukung host Windows.");
    }
}

pub fn restart_electron_with_cdp(hwnd_raw: &str, port: u16) -> Result<AppRestartCdpResponse> {
    let hwnd = parse_hwnd(hwnd_raw)?;
    if port == 0 {
        bail!("Port CDP harus antara 1 sampai 65535.");
    }
    #[cfg(target_os = "windows")]
    {
        imp::restart_electron_with_cdp(hwnd, port)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = hwnd;
        bail!("Fitur Restart dengan CDP hanya mendukung host Windows.");
    }
}

pub async fn relay_window_session(
    socket: WebSocket,
    hwnd_raw: String,
    initial_mode: String,
    fps_opt: Option<u64>,
) {
    let hwnd = match parse_hwnd(&hwnd_raw) {
        Ok(h) => h,
        Err(err) => {
            let (mut tx, _) = socket.split();
            let _ = tx
                .send(Message::Text(
                    serde_json::json!({ "type": "error", "message": err.to_string() })
                        .to_string()
                        .into(),
                ))
                .await;
            return;
        }
    };

    #[cfg(not(target_os = "windows"))]
    {
        let _ = (hwnd, initial_mode, fps_opt);
        let (mut tx, _) = socket.split();
        let _ = tx
            .send(Message::Text(
                serde_json::json!({
                    "type": "error",
                    "message": "Fitur App / Window lokal hanya mendukung host Windows."
                })
                .to_string()
                .into(),
            ))
            .await;
        return;
    }

    #[cfg(target_os = "windows")]
    {
        let fps = fps_opt.unwrap_or(15).clamp(2, 30);
        let frame_interval = Duration::from_millis((1000 / fps).max(33));
        let (mut ws_tx, mut ws_rx) = socket.split();
        let mut mode = normalize_input_mode(&initial_mode).to_string();
        let mut paused = false;
        let mut last_state = String::new();
        let mut ticker = tokio::time::interval(frame_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                _ = ticker.tick(), if !paused => {
                    let cap_res = tokio::task::spawn_blocking(move || imp::capture_window(hwnd, 78)).await;
                    match cap_res {
                        Ok(Ok(imp::CaptureOutcome::Frame { width, height, jpeg })) => {
                            if last_state != "active" {
                                last_state = "active".into();
                                let _ = ws_tx.send(Message::Text(
                                    serde_json::json!({ "type": "status", "state": "active", "width": width, "height": height }).to_string().into()
                                )).await;
                            }
                            let packet = encode_frame_packet(width, height, &jpeg);
                            if ws_tx.send(Message::Binary(packet.into())).await.is_err() {
                                break;
                            }
                        }
                        Ok(Ok(imp::CaptureOutcome::Minimized)) => {
                            if last_state != "minimized" {
                                last_state = "minimized".into();
                                if ws_tx.send(Message::Text(
                                    serde_json::json!({ "type": "status", "state": "minimized", "message": "Jendela aplikasi sedang di-minimize." }).to_string().into()
                                )).await.is_err() {
                                    break;
                                }
                            }
                        }
                        Ok(Ok(imp::CaptureOutcome::Closed)) | Ok(Err(_)) => {
                            let _ = ws_tx.send(Message::Text(
                                serde_json::json!({ "type": "status", "state": "closed", "message": "Jendela aplikasi telah ditutup." }).to_string().into()
                            )).await;
                            break;
                        }
                        Err(_) => break,
                    }
                }
                msg = ws_rx.next() => {
                    match msg {
                        Some(Ok(Message::Text(txt))) => {
                            if let Ok(evt) = serde_json::from_str::<AppInputEvent>(&txt) {
                                match evt {
                                    AppInputEvent::SetMode { mode: next_mode } => {
                                        mode = normalize_input_mode(&next_mode).to_string();
                                    }
                                    AppInputEvent::Pause => {
                                        paused = true;
                                    }
                                    AppInputEvent::Resume => {
                                        paused = false;
                                        last_state.clear();
                                    }
                                    other => {
                                        let mode_c = mode.clone();
                                        let _ = tokio::task::spawn_blocking(move || imp::dispatch_input(hwnd, &mode_c, &other)).await;
                                    }
                                }
                            }
                        }
                        Some(Ok(Message::Close(_))) | None => break,
                        Some(Ok(_)) => {}
                        Some(Err(_)) => break,
                    }
                }
            }
        }
    }
}

#[cfg(target_os = "windows")]
mod imp {
    use super::{AppInputEvent, AppWindowInfo, map_norm_to_rect};
    use anyhow::{Result, bail};
    use std::ffi::c_void;
    use std::path::Path;
    use std::ptr::null_mut;

    type Hwnd = *mut c_void;
    type Hdc = *mut c_void;
    type Hbitmap = *mut c_void;
    type Hgdiobj = *mut c_void;
    type Handle = *mut c_void;
    type Bool = i32;

    const GWL_EXSTYLE: i32 = -20;
    const WS_EX_TOOLWINDOW: isize = 0x0000_0080;
    const SW_RESTORE: i32 = 9;
    const PW_RENDERFULLCONTENT: u32 = 0x0000_0002;
    const SRCCOPY: u32 = 0x00CC_0020;
    const DIB_RGB_COLORS: u32 = 0;
    const BI_RGB: u32 = 0;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;

    const INPUT_MOUSE: u32 = 0;
    const INPUT_KEYBOARD: u32 = 1;
    const MOUSEEVENTF_LEFTDOWN: u32 = 0x0002;
    const MOUSEEVENTF_LEFTUP: u32 = 0x0004;
    const MOUSEEVENTF_RIGHTDOWN: u32 = 0x0008;
    const MOUSEEVENTF_RIGHTUP: u32 = 0x0010;
    const MOUSEEVENTF_MIDDLEDOWN: u32 = 0x0020;
    const MOUSEEVENTF_MIDDLEUP: u32 = 0x0040;
    const MOUSEEVENTF_WHEEL: u32 = 0x0800;
    const MOUSEEVENTF_HWHEEL: u32 = 0x1000;

    const KEYEVENTF_EXTENDEDKEY: u32 = 0x0001;
    const KEYEVENTF_KEYUP: u32 = 0x0002;
    const KEYEVENTF_UNICODE: u32 = 0x0004;

    const WM_MOUSEMOVE: u32 = 0x0200;
    const WM_LBUTTONDOWN: u32 = 0x0201;
    const WM_LBUTTONUP: u32 = 0x0202;
    const WM_RBUTTONDOWN: u32 = 0x0204;
    const WM_RBUTTONUP: u32 = 0x0205;
    const WM_MBUTTONDOWN: u32 = 0x0207;
    const WM_MBUTTONUP: u32 = 0x0208;
    const WM_KEYDOWN: u32 = 0x0100;
    const WM_KEYUP: u32 = 0x0101;
    const WM_CHAR: u32 = 0x0102;

    const MK_LBUTTON: usize = 0x0001;
    const MK_RBUTTON: usize = 0x0002;
    const MK_MBUTTON: usize = 0x0010;
    const DWMWA_CLOAKED: u32 = 14;

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct BitmapInfoHeader {
        bi_size: u32,
        bi_width: i32,
        bi_height: i32,
        bi_planes: u16,
        bi_bit_count: u16,
        bi_compression: u32,
        bi_size_image: u32,
        bi_x_pels_per_meter: i32,
        bi_y_pels_per_meter: i32,
        bi_clr_used: u32,
        bi_clr_important: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct BitmapInfo {
        bmi_header: BitmapInfoHeader,
        bmi_colors: [u32; 1],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MouseInput {
        dx: i32,
        dy: i32,
        mouse_data: u32,
        dw_flags: u32,
        time: u32,
        dw_extra_info: usize,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct KeybdInput {
        w_vk: u16,
        w_scan: u16,
        dw_flags: u32,
        time: u32,
        dw_extra_info: usize,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct HardwareInput {
        u_msg: u32,
        w_param_l: u16,
        w_param_h: u16,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    union InputUnion {
        mi: MouseInput,
        ki: KeybdInput,
        hi: HardwareInput,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Input {
        r#type: u32,
        u: InputUnion,
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn EnumWindows(
            cb: unsafe extern "system" fn(Hwnd, isize) -> Bool,
            lparam: isize,
        ) -> Bool;
        fn IsWindow(hwnd: Hwnd) -> Bool;
        fn IsWindowVisible(hwnd: Hwnd) -> Bool;
        fn IsIconic(hwnd: Hwnd) -> Bool;
        fn GetWindowTextLengthW(hwnd: Hwnd) -> i32;
        fn GetWindowTextW(hwnd: Hwnd, lp_string: *mut u16, n_max_count: i32) -> i32;
        fn GetWindowLongPtrW(hwnd: Hwnd, n_index: i32) -> isize;
        fn GetWindowThreadProcessId(hwnd: Hwnd, lpdw_process_id: *mut u32) -> u32;
        fn GetWindowRect(hwnd: Hwnd, lp_rect: *mut Rect) -> Bool;
        fn ScreenToClient(hwnd: Hwnd, lp_point: *mut Point) -> Bool;
        fn ShowWindow(hwnd: Hwnd, n_cmd_show: i32) -> Bool;
        fn GetForegroundWindow() -> Hwnd;
        fn SetForegroundWindow(hwnd: Hwnd) -> Bool;
        fn SetCursorPos(x: i32, y: i32) -> Bool;
        fn SendInput(c_inputs: u32, p_inputs: *const Input, cb_size: i32) -> u32;
        fn PostMessageW(hwnd: Hwnd, msg: u32, w_param: usize, l_param: isize) -> Bool;
        fn PrintWindow(hwnd: Hwnd, hdc_blt: Hdc, n_flags: u32) -> Bool;
        fn GetDC(hwnd: Hwnd) -> Hdc;
        fn ReleaseDC(hwnd: Hwnd, hdc: Hdc) -> i32;
    }

    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn CreateCompatibleDC(hdc: Hdc) -> Hdc;
        fn DeleteDC(hdc: Hdc) -> Bool;
        fn SelectObject(hdc: Hdc, h: Hgdiobj) -> Hgdiobj;
        fn DeleteObject(ho: Hgdiobj) -> Bool;
        fn CreateDIBSection(
            hdc: Hdc,
            pbmi: *const BitmapInfo,
            usage: u32,
            ppv_bits: *mut *mut c_void,
            h_section: Handle,
            offset: u32,
        ) -> Hbitmap;
        fn BitBlt(
            hdc: Hdc,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            hdc_src: Hdc,
            x1: i32,
            y1: i32,
            rop: u32,
        ) -> Bool;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcessId() -> u32;
        fn OpenProcess(dw_desired_access: u32, b_inherit_handle: Bool, dw_process_id: u32) -> Handle;
        fn QueryFullProcessImageNameW(
            h_process: Handle,
            dw_flags: u32,
            lp_exe_name: *mut u16,
            lpdw_size: *mut u32,
        ) -> Bool;
        fn CloseHandle(h_object: Handle) -> Bool;
    }

    #[link(name = "dwmapi")]
    unsafe extern "system" {
        fn DwmGetWindowAttribute(
            hwnd: Hwnd,
            dw_attribute: u32,
            pv_attribute: *mut c_void,
            cb_attribute: u32,
        ) -> i32;
    }

    fn is_window_cloaked(hwnd: Hwnd) -> bool {
        let mut cloaked: u32 = 0;
        let hr = unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                (&mut cloaked as *mut u32).cast::<c_void>(),
                std::mem::size_of::<u32>() as u32,
            )
        };
        hr == 0 && cloaked != 0
    }

    pub enum CaptureOutcome {
        Frame { width: u32, height: u32, jpeg: Vec<u8> },
        Minimized,
        Closed,
    }

    fn process_image_info(pid: u32) -> (String, String) {
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return (String::new(), String::new());
            }
            let mut buf = vec![0u16; 512];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len);
            CloseHandle(handle);
            if ok == 0 || len == 0 {
                return (String::new(), String::new());
            }
            let full = String::from_utf16_lossy(&buf[..len as usize]);
            let base = Path::new(&full)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&full)
                .to_string();
            (base, full)
        }
    }

    struct EnumCtx {
        self_pid: u32,
        list: Vec<AppWindowInfo>,
    }

    unsafe extern "system" fn enum_cb(hwnd: Hwnd, lparam: isize) -> Bool {
        unsafe {
            if IsWindowVisible(hwnd) == 0 || is_window_cloaked(hwnd) {
                return 1;
            }
            let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            if (ex_style & WS_EX_TOOLWINDOW) != 0 {
                return 1;
            }
            let title_len = GetWindowTextLengthW(hwnd);
            if title_len <= 0 {
                return 1;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut pid);
            let ctx = &mut *(lparam as *mut EnumCtx);
            if pid == 0 || pid == ctx.self_pid {
                return 1;
            }
            let minimized = IsIconic(hwnd) != 0;
            let mut rect = Rect::default();
            if GetWindowRect(hwnd, &mut rect) == 0 {
                return 1;
            }
            let width = rect.right - rect.left;
            let height = rect.bottom - rect.top;
            if !minimized && (width < 80 || height < 60) {
                return 1;
            }
            let mut title_buf = vec![0u16; (title_len as usize) + 2];
            let copied = GetWindowTextW(hwnd, title_buf.as_mut_ptr(), title_buf.len() as i32);
            if copied <= 0 {
                return 1;
            }
            let title = String::from_utf16_lossy(&title_buf[..copied as usize]).trim().to_string();
            if title.is_empty() || title == "Program Manager" || title == "Windows Input Experience" {
                return 1;
            }
            let (process_name, exe_path) = process_image_info(pid);
            let is_electron = super::is_electron_process(&process_name, &exe_path);
            ctx.list.push(AppWindowInfo {
                hwnd: (hwnd as usize).to_string(),
                title,
                process_name,
                pid,
                width: width.max(0),
                height: height.max(0),
                minimized,
                is_electron,
            });
            1
        }
    }

    pub fn enum_windows() -> Result<Vec<AppWindowInfo>> {
        let mut ctx = EnumCtx {
            self_pid: unsafe { GetCurrentProcessId() },
            list: Vec::new(),
        };
        unsafe {
            EnumWindows(enum_cb, (&mut ctx as *mut EnumCtx) as isize);
        }
        ctx.list.sort_by(|a, b| {
            a.minimized
                .cmp(&b.minimized)
                .then_with(|| a.process_name.to_lowercase().cmp(&b.process_name.to_lowercase()))
                .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase()))
        });
        Ok(ctx.list)
    }

    fn validate_target_hwnd(hwnd_val: usize) -> Result<Hwnd> {
        let hwnd = hwnd_val as Hwnd;
        unsafe {
            if IsWindow(hwnd) == 0 {
                bail!("Jendela aplikasi sudah tidak tersedia.");
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if pid == 0 || pid == GetCurrentProcessId() {
                bail!("Target window tidak diizinkan.");
            }
        }
        Ok(hwnd)
    }

    pub fn restore_window(hwnd_val: usize) -> Result<()> {
        let hwnd = validate_target_hwnd(hwnd_val)?;
        unsafe {
            if IsIconic(hwnd) != 0 {
                ShowWindow(hwnd, SW_RESTORE);
            }
            SetForegroundWindow(hwnd);
        }
        Ok(())
    }

    pub fn restart_electron_with_cdp(hwnd_val: usize, port: u16) -> Result<super::AppRestartCdpResponse> {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let hwnd = validate_target_hwnd(hwnd_val)?;
        let mut pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(hwnd, &mut pid);
        }
        let (process_name, exe_path) = process_image_info(pid);
        if exe_path.is_empty() || process_name.is_empty() {
            bail!("Tidak dapat menemukan path executable aplikasi target.");
        }
        if !super::is_electron_process(&process_name, &exe_path) {
            bail!("Aplikasi '{process_name}' bukan aplikasi Electron/CDP yang didukung.");
        }

        // Terminate the existing process tree so Electron releases its single-instance lock.
        let _ = std::process::Command::new("taskkill")
            .args(["/IM", &process_name, "/T", "/F"])
            .creation_flags(CREATE_NO_WINDOW)
            .output();

        std::thread::sleep(std::time::Duration::from_millis(900));

        std::process::Command::new(&exe_path)
            .arg(format!("--remote-debugging-port={port}"))
            .spawn()
            .map_err(|err| anyhow::anyhow!("Gagal menjalankan ulang '{process_name}': {err}"))?;

        Ok(super::AppRestartCdpResponse {
            ok: true,
            process_name: process_name.clone(),
            port,
            message: format!("{process_name} dijalankan ulang dengan --remote-debugging-port={port}."),
        })
    }

    pub fn capture_window(hwnd_val: usize, quality: u8) -> Result<CaptureOutcome> {
        let hwnd = match validate_target_hwnd(hwnd_val) {
            Ok(h) => h,
            Err(_) => return Ok(CaptureOutcome::Closed),
        };
        unsafe {
            if IsIconic(hwnd) != 0 {
                return Ok(CaptureOutcome::Minimized);
            }
            let mut rect = Rect::default();
            if GetWindowRect(hwnd, &mut rect) == 0 {
                return Ok(CaptureOutcome::Closed);
            }
            let width = (rect.right - rect.left).clamp(1, 3840);
            let height = (rect.bottom - rect.top).clamp(1, 2160);

            let screen_dc = GetDC(null_mut());
            if screen_dc.is_null() {
                bail!("Gagal mengambil screen DC.");
            }
            let mem_dc = CreateCompatibleDC(screen_dc);
            if mem_dc.is_null() {
                ReleaseDC(null_mut(), screen_dc);
                bail!("Gagal membuat compatible DC.");
            }

            let bmi = BitmapInfo {
                bmi_header: BitmapInfoHeader {
                    bi_size: std::mem::size_of::<BitmapInfoHeader>() as u32,
                    bi_width: width,
                    bi_height: -height,
                    bi_planes: 1,
                    bi_bit_count: 32,
                    bi_compression: BI_RGB,
                    bi_size_image: 0,
                    bi_x_pels_per_meter: 0,
                    bi_y_pels_per_meter: 0,
                    bi_clr_used: 0,
                    bi_clr_important: 0,
                },
                bmi_colors: [0],
            };

            let mut bits: *mut c_void = null_mut();
            let hbm = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            if hbm.is_null() || bits.is_null() {
                DeleteDC(mem_dc);
                ReleaseDC(null_mut(), screen_dc);
                bail!("Gagal membuat DIB section.");
            }
            let old = SelectObject(mem_dc, hbm);

            let byte_len = (width as usize) * (height as usize) * 4;

            let mut ok = PrintWindow(hwnd, mem_dc, PW_RENDERFULLCONTENT);
            if ok == 0 || super::slice_is_all_zero(std::slice::from_raw_parts(bits as *const u8, byte_len)) {
                ok = PrintWindow(hwnd, mem_dc, 0);
            }
            if ok == 0 || super::slice_is_all_zero(std::slice::from_raw_parts(bits as *const u8, byte_len)) {
                ok = BitBlt(mem_dc, 0, 0, width, height, screen_dc, rect.left, rect.top, SRCCOPY);
            }

            let bgra = std::slice::from_raw_parts(bits as *const u8, byte_len);
            let mut rgb = Vec::with_capacity((width as usize) * (height as usize) * 3);
            for px in bgra.chunks_exact(4) {
                rgb.push(px[2]);
                rgb.push(px[1]);
                rgb.push(px[0]);
            }

            SelectObject(mem_dc, old);
            DeleteObject(hbm);
            DeleteDC(mem_dc);
            ReleaseDC(null_mut(), screen_dc);

            if ok == 0 {
                bail!("Gagal menangkap gambar jendela.");
            }

            let mut jpeg = Vec::with_capacity(byte_len / 8);
            let encoder = jpeg_encoder::Encoder::new(&mut jpeg, quality);
            encoder.encode(&rgb, width as u16, height as u16, jpeg_encoder::ColorType::Rgb)?;

            Ok(CaptureOutcome::Frame {
                width: width as u32,
                height: height as u32,
                jpeg,
            })
        }
    }

    fn send_mouse_input(flags: u32, mouse_data: u32) {
        let input = Input {
            r#type: INPUT_MOUSE,
            u: InputUnion {
                mi: MouseInput {
                    dx: 0,
                    dy: 0,
                    mouse_data,
                    dw_flags: flags,
                    time: 0,
                    dw_extra_info: 0,
                },
            },
        };
        unsafe {
            SendInput(1, &input, std::mem::size_of::<Input>() as i32);
        }
    }

    fn send_vk_input(vk: u16, is_up: bool, extended: bool) {
        let mut flags = 0u32;
        if is_up {
            flags |= KEYEVENTF_KEYUP;
        }
        if extended {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        let input = Input {
            r#type: INPUT_KEYBOARD,
            u: InputUnion {
                ki: KeybdInput {
                    w_vk: vk,
                    w_scan: 0,
                    dw_flags: flags,
                    time: 0,
                    dw_extra_info: 0,
                },
            },
        };
        unsafe {
            SendInput(1, &input, std::mem::size_of::<Input>() as i32);
        }
    }

    fn send_unicode_str(text: &str) {
        for unit in text.encode_utf16() {
            let down = Input {
                r#type: INPUT_KEYBOARD,
                u: InputUnion {
                    ki: KeybdInput {
                        w_vk: 0,
                        w_scan: unit,
                        dw_flags: KEYEVENTF_UNICODE,
                        time: 0,
                        dw_extra_info: 0,
                    },
                },
            };
            let up = Input {
                r#type: INPUT_KEYBOARD,
                u: InputUnion {
                    ki: KeybdInput {
                        w_vk: 0,
                        w_scan: unit,
                        dw_flags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                        time: 0,
                        dw_extra_info: 0,
                    },
                },
            };
            let pair = [down, up];
            unsafe {
                SendInput(2, pair.as_ptr(), std::mem::size_of::<Input>() as i32);
            }
        }
    }

    fn map_js_key_to_vk(key: &str, code: &str) -> Option<(u16, bool)> {
        match key {
            "Backspace" => return Some((0x08, false)),
            "Tab" => return Some((0x09, false)),
            "Enter" => return Some((0x0D, code == "NumpadEnter")),
            "Shift" => return Some((0x10, false)),
            "Control" => return Some((0x11, false)),
            "Alt" => return Some((0x12, false)),
            "Pause" => return Some((0x13, false)),
            "CapsLock" => return Some((0x14, false)),
            "Escape" => return Some((0x1B, false)),
            " " | "Spacebar" => return Some((0x20, false)),
            "PageUp" => return Some((0x21, true)),
            "PageDown" => return Some((0x22, true)),
            "End" => return Some((0x23, true)),
            "Home" => return Some((0x24, true)),
            "ArrowLeft" => return Some((0x25, true)),
            "ArrowUp" => return Some((0x26, true)),
            "ArrowRight" => return Some((0x27, true)),
            "ArrowDown" => return Some((0x28, true)),
            "Insert" => return Some((0x2D, true)),
            "Delete" => return Some((0x2E, true)),
            "Meta" | "OS" => return Some((0x5B, true)),
            _ => {}
        }
        if key.starts_with('F')
            && let Ok(n) = key[1..].parse::<u16>()
            && (1..=12).contains(&n)
        {
            return Some((0x6F + n, false));
        }
        if code.starts_with("Key") && code.len() == 4 {
            let ch = code.as_bytes()[3];
            if ch.is_ascii_uppercase() {
                return Some((u16::from(ch), false));
            }
        }
        if code.starts_with("Digit") && code.len() == 6 {
            let ch = code.as_bytes()[5];
            if ch.is_ascii_digit() {
                return Some((u16::from(ch), false));
            }
        }
        if key.len() == 1 {
            let ch = key.as_bytes()[0].to_ascii_uppercase();
            if ch.is_ascii_alphanumeric() {
                return Some((u16::from(ch), false));
            }
        }
        None
    }

    fn ensure_foreground(hwnd: Hwnd) {
        unsafe {
            if IsIconic(hwnd) != 0 {
                ShowWindow(hwnd, SW_RESTORE);
            }
            if GetForegroundWindow() != hwnd {
                SetForegroundWindow(hwnd);
            }
        }
    }

    pub fn dispatch_input(hwnd_val: usize, mode: &str, event: &AppInputEvent) -> Result<()> {
        let hwnd = validate_target_hwnd(hwnd_val)?;
        let mut rect = Rect::default();
        unsafe {
            if GetWindowRect(hwnd, &mut rect) == 0 {
                return Ok(());
            }
        }
        let width = (rect.right - rect.left).max(1);
        let height = (rect.bottom - rect.top).max(1);

        if mode == "background" {
            unsafe {
                match event {
                    AppInputEvent::MouseDown { x, y, button } => {
                        let (sx, sy) = map_norm_to_rect(*x, *y, rect.left, rect.top, width, height);
                        let mut pt = Point { x: sx, y: sy };
                        ScreenToClient(hwnd, &mut pt);
                        let lp = ((pt.y as isize) << 16) | ((pt.x as isize) & 0xFFFF);
                        let (msg, mk) = match button.as_str() {
                            "right" => (WM_RBUTTONDOWN, MK_RBUTTON),
                            "middle" => (WM_MBUTTONDOWN, MK_MBUTTON),
                            _ => (WM_LBUTTONDOWN, MK_LBUTTON),
                        };
                        PostMessageW(hwnd, msg, mk, lp);
                    }
                    AppInputEvent::MouseMove { x, y } => {
                        let (sx, sy) = map_norm_to_rect(*x, *y, rect.left, rect.top, width, height);
                        let mut pt = Point { x: sx, y: sy };
                        ScreenToClient(hwnd, &mut pt);
                        let lp = ((pt.y as isize) << 16) | ((pt.x as isize) & 0xFFFF);
                        PostMessageW(hwnd, WM_MOUSEMOVE, 0, lp);
                    }
                    AppInputEvent::MouseUp { x, y, button } => {
                        let (sx, sy) = map_norm_to_rect(*x, *y, rect.left, rect.top, width, height);
                        let mut pt = Point { x: sx, y: sy };
                        ScreenToClient(hwnd, &mut pt);
                        let lp = ((pt.y as isize) << 16) | ((pt.x as isize) & 0xFFFF);
                        let msg = match button.as_str() {
                            "right" => WM_RBUTTONUP,
                            "middle" => WM_MBUTTONUP,
                            _ => WM_LBUTTONUP,
                        };
                        PostMessageW(hwnd, msg, 0, lp);
                    }
                    AppInputEvent::KeyDown { key, code, .. } => {
                        if let Some((vk, _)) = map_js_key_to_vk(key, code) {
                            PostMessageW(hwnd, WM_KEYDOWN, usize::from(vk), 0);
                        }
                    }
                    AppInputEvent::KeyUp { key, code, .. } => {
                        if let Some((vk, _)) = map_js_key_to_vk(key, code) {
                            PostMessageW(hwnd, WM_KEYUP, usize::from(vk), 0);
                        }
                    }
                    AppInputEvent::Text { text } => {
                        for unit in text.encode_utf16() {
                            PostMessageW(hwnd, WM_CHAR, usize::from(unit), 0);
                        }
                    }
                    _ => {}
                }
            }
            return Ok(());
        }

        // Compatible mode: focus window + SendInput
        match event {
            AppInputEvent::MouseDown { x, y, button } => {
                ensure_foreground(hwnd);
                let (sx, sy) = map_norm_to_rect(*x, *y, rect.left, rect.top, width, height);
                unsafe { SetCursorPos(sx, sy); }
                let flag = match button.as_str() {
                    "right" => MOUSEEVENTF_RIGHTDOWN,
                    "middle" => MOUSEEVENTF_MIDDLEDOWN,
                    _ => MOUSEEVENTF_LEFTDOWN,
                };
                send_mouse_input(flag, 0);
            }
            AppInputEvent::MouseMove { x, y } => {
                let (sx, sy) = map_norm_to_rect(*x, *y, rect.left, rect.top, width, height);
                unsafe { SetCursorPos(sx, sy); }
            }
            AppInputEvent::MouseUp { x, y, button } => {
                let (sx, sy) = map_norm_to_rect(*x, *y, rect.left, rect.top, width, height);
                unsafe { SetCursorPos(sx, sy); }
                let flag = match button.as_str() {
                    "right" => MOUSEEVENTF_RIGHTUP,
                    "middle" => MOUSEEVENTF_MIDDLEUP,
                    _ => MOUSEEVENTF_LEFTUP,
                };
                send_mouse_input(flag, 0);
            }
            AppInputEvent::Wheel { x, y, delta_x, delta_y } => {
                ensure_foreground(hwnd);
                let (sx, sy) = map_norm_to_rect(*x, *y, rect.left, rect.top, width, height);
                unsafe { SetCursorPos(sx, sy); }
                if delta_y.abs() > 0.01 {
                    let step = ((-delta_y).signum() * 120.0) as i32;
                    send_mouse_input(MOUSEEVENTF_WHEEL, step as u32);
                }
                if delta_x.abs() > 0.01 {
                    let step = (delta_x.signum() * 120.0) as i32;
                    send_mouse_input(MOUSEEVENTF_HWHEEL, step as u32);
                }
            }
            AppInputEvent::KeyDown { key, code, ctrl, alt, meta, .. } => {
                ensure_foreground(hwnd);
                let has_shortcut = *ctrl || *alt || *meta;
                let is_printable = key.chars().count() == 1 && !has_shortcut;
                if is_printable {
                    send_unicode_str(key);
                } else if let Some((vk, ext)) = map_js_key_to_vk(key, code) {
                    send_vk_input(vk, false, ext);
                }
            }
            AppInputEvent::KeyUp { key, code, ctrl, alt, meta, .. } => {
                let has_shortcut = *ctrl || *alt || *meta;
                let is_printable = key.chars().count() == 1 && !has_shortcut;
                if !is_printable
                    && let Some((vk, ext)) = map_js_key_to_vk(key, code)
                {
                    send_vk_input(vk, true, ext);
                }
            }
            AppInputEvent::Text { text } => {
                ensure_foreground(hwnd);
                send_unicode_str(text);
            }
            _ => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_hwnd_accepts_positive_digits_and_rejects_invalid() {
        assert_eq!(parse_hwnd("197420").unwrap(), 197420);
        assert!(parse_hwnd("0").is_err());
        assert!(parse_hwnd("").is_err());
        assert!(parse_hwnd("abc").is_err());
        assert!(parse_hwnd("-12").is_err());
    }

    #[test]
    fn map_norm_to_rect_clamps_and_scales() {
        assert_eq!(map_norm_to_rect(0.0, 0.0, 100, 200, 1000, 500), (100, 200));
        assert_eq!(map_norm_to_rect(1.0, 1.0, 100, 200, 1000, 500), (1099, 699));
        assert_eq!(map_norm_to_rect(-0.5, 2.0, 0, 0, 101, 201), (0, 200));
        assert_eq!(map_norm_to_rect(f64::NAN, 0.5, 10, 20, 101, 201), (10, 120));
    }

    #[test]
    fn encode_frame_packet_writes_dimensions_and_payload() {
        let packet = encode_frame_packet(1280, 720, &[0xFF, 0xD8, 0xFF]);
        assert_eq!(&packet[0..4], &1280u32.to_le_bytes());
        assert_eq!(&packet[4..8], &720u32.to_le_bytes());
        assert_eq!(&packet[8..], &[0xFF, 0xD8, 0xFF]);
    }

    #[test]
    fn slice_is_all_zero_detects_empty_and_non_empty_buffers() {
        assert!(slice_is_all_zero(&[]));
        assert!(slice_is_all_zero(&[0u8; 4096]));
        let mut buf = vec![0u8; 4096];
        buf[2001] = 255;
        assert!(!slice_is_all_zero(&buf));
    }

    #[test]
    fn is_electron_process_detects_known_apps_and_excludes_browsers() {
        assert!(is_electron_process("GitHubDesktop.exe", ""));
        assert!(is_electron_process("Code.exe", ""));
        assert!(is_electron_process("Discord.exe", ""));
        assert!(is_electron_process("obsidian.exe", ""));
        assert!(!is_electron_process("mspaint.exe", ""));
        assert!(!is_electron_process("CalculatorApp.exe", ""));
        assert!(!is_electron_process("chrome.exe", ""));
        assert!(!is_electron_process("brave.exe", ""));
    }
}
