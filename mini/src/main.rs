//! A deliberately small GPU / RAM treemap viewer.
//!
//! Three treemaps, one GDI window, no GUI framework:
//!   * GPU utilization per app (busiest engine),
//!   * GPU memory per app (dedicated + shared), and
//!   * RAM per app (private working set).
//!
//! Everything is sampled every few seconds on the UI thread and drawn only on
//! `WM_PAINT`; the data comes from one `NtQuerySystemInformation` call plus a
//! handful of PDH wildcard counters. The window is also repainted only when a
//! sample arrives, so idle CPU stays near zero.
//!
//! The header holds a refresh-rate slider. Clicking a tile selects its app
//! group; `Del` (or the End task button) terminates every process in it after
//! a confirmation, refusing critical Windows processes.
//!
//! Each panel includes an "Empty" tile for free capacity and, when needed, a
//! "System / shared" tile for used memory the process counters do not
//! attribute.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod sample;
mod squarify;

use std::ffi::c_void;
use std::mem::zeroed;
use std::ptr;

use windows_sys::Win32::Foundation::{CloseHandle, COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW, CreateSolidBrush,
    DeleteDC, DeleteObject, DrawTextW, EndPaint, FillRect, InvalidateRect, SelectObject, SetBkMode,
    SetTextColor, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH,
    DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_TOP, DT_VCENTER, FF_DONTCARE,
    FW_NORMAL, FW_SEMIBOLD, HBRUSH, HBITMAP, HDC, HFONT, OUT_DEFAULT_PRECIS, PAINTSTRUCT, SRCCOPY,
    TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, OpenProcess, SetPriorityClass, TerminateProcess,
    BELOW_NORMAL_PRIORITY_CLASS, PROCESS_TERMINATE,
};
use windows_sys::Win32::UI::HiDpi::{
    GetDpiForSystem, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetMessageW,
    GetSystemMetrics, GetWindowLongPtrW, IsIconic, KillTimer, LoadCursorW, MessageBoxW,
    PostQuitMessage, RegisterClassW, SetTimer, SetWindowLongPtrW, SetWindowTextW, TranslateMessage,
    CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, GWLP_USERDATA, IDC_ARROW, IDYES, MB_ICONWARNING, MB_OK,
    MB_YESNO, MSG, SM_CXSCREEN, SM_CYSCREEN, WM_CREATE, WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_NCDESTROY, WM_PAINT, WM_TIMER, WNDCLASSW,
    WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

const CLASS_NAME: &str = "TreemapLite";
const WINDOW_TITLE: &str = "GPU / RAM Treemaps";
const TIMER_ID: usize = 1;
const FIRST_TICK_MS: u32 = 500;
const MIN_INTERVAL_S: u32 = 1;
const MAX_INTERVAL_S: u32 = 30;
const DEFAULT_INTERVAL_S: u32 = 5;
const MAX_TILES: usize = 36;
const PALETTE_STEPS: usize = 48;
const PANEL_TITLES: [&str; 3] = ["GPU USAGE", "GPU MEMORY", "RAM"];

/// Processes that would take Windows down with them.
const CRITICAL_NAMES: [&str; 12] = [
    "system",
    "system idle process",
    "registry",
    "memory compression",
    "secure system",
    "smss",
    "csrss",
    "wininit",
    "winlogon",
    "services",
    "lsass",
    "lsm",
];

const BG: COLORREF = rgb(13, 15, 18);
const PANEL_BG: COLORREF = rgb(21, 24, 30);
const SYSTEM_BG: COLORREF = rgb(62, 68, 78);
const EMPTY_BG: COLORREF = rgb(31, 34, 40);
const TEXT: COLORREF = rgb(238, 242, 247);
const TEXT_DIM: COLORREF = rgb(172, 180, 192);
const ACCENT: COLORREF = rgb(0, 150, 210);

/// Low -> high gradient for each panel.
const PALETTES: [(COLORREF, COLORREF); 3] = [
    (rgb(24, 38, 50), rgb(0, 150, 210)),
    (rgb(44, 30, 60), rgb(158, 68, 210)),
    (rgb(26, 46, 30), rgb(60, 176, 84)),
];

const VK_ESCAPE: u32 = 0x1B;
const VK_F5: u32 = 0x74;
const VK_DELETE: u32 = 0x2E;

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    r as u32 | (g as u32) << 8 | (b as u32) << 16
}

fn main() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        // The sampler and renderer are not latency-critical.
        SetPriorityClass(GetCurrentProcess(), BELOW_NORMAL_PRIORITY_CLASS);
    }

    let dpi = unsafe { GetDpiForSystem() }.max(96);
    let scale = (dpi as f32 / 96.0).clamp(1.0, 3.0);
    let screen_w = unsafe { GetSystemMetrics(SM_CXSCREEN) };
    let screen_h = unsafe { GetSystemMetrics(SM_CYSCREEN) };
    let width = ((1200.0 * scale) as i32).min((screen_w - 80).max(640));
    let height = ((720.0 * scale) as i32).min((screen_h - 80).max(400));

    let class_name = wide(CLASS_NAME);
    let title = wide(WINDOW_TITLE);

    unsafe {
        let hinstance = GetModuleHandleW(ptr::null());
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: ptr::null_mut(),
            hCursor: LoadCursorW(ptr::null_mut(), IDC_ARROW),
            hbrBackground: ptr::null_mut(),
            lpszMenuName: ptr::null(),
            lpszClassName: class_name.as_ptr(),
        };
        if RegisterClassW(&wc) == 0 {
            return;
        }

        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            width,
            height,
            ptr::null_mut(),
            ptr::null_mut(),
            hinstance,
            ptr::null(),
        );
        if hwnd.is_null() {
            return;
        }

        SetTimer(hwnd, TIMER_ID, FIRST_TICK_MS, None);

        let mut msg: MSG = zeroed();
        while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let app = || {
        let p = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut App;
        (!p.is_null()).then_some(&mut *p)
    };

    match msg {
        WM_CREATE => {
            // Created after the class exists; freed in WM_NCDESTROY.
            let ptr = Box::into_raw(Box::new(App::new()));
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
            0
        }
        WM_ERASEBKGND => 1, // the back buffer paints every pixel
        WM_TIMER => {
            if let Some(app) = app() {
                if IsIconic(hwnd) == 0 {
                    app.sample();
                    InvalidateRect(hwnd, ptr::null(), 0);
                }
                if app.first_tick {
                    app.first_tick = false;
                    KillTimer(hwnd, TIMER_ID);
                    SetTimer(hwnd, TIMER_ID, app.interval_s * 1000, None);
                }
            }
            0
        }
        WM_LBUTTONDOWN => {
            if let Some(app) = app() {
                let (x, y) = lparam_xy(lparam);
                app.on_press(hwnd, x, y);
            }
            0
        }
        WM_MOUSEMOVE => {
            if let Some(app) = app() {
                if app.dragging {
                    let (x, _) = lparam_xy(lparam);
                    let (w, _) = client_size(hwnd);
                    let (track, _) = app.header_layout(w);
                    let seconds = app.interval_from_x(x, track);
                    app.set_interval(hwnd, seconds);
                }
            }
            0
        }
        WM_LBUTTONUP => {
            if let Some(app) = app() {
                app.dragging = false;
            }
            0
        }
        WM_KEYDOWN => {
            match wparam as u32 {
                VK_ESCAPE => {
                    DestroyWindow(hwnd);
                    return 0;
                }
                VK_F5 => {
                    if let Some(app) = app() {
                        app.sample();
                        InvalidateRect(hwnd, ptr::null(), 0);
                    }
                }
                VK_DELETE => {
                    if let Some(app) = app() {
                        app.kill_selected(hwnd);
                    }
                }
                _ => return DefWindowProcW(hwnd, msg, wparam, lparam),
            }
            0
        }
        WM_PAINT => {
            if let Some(app) = app() {
                app.paint(hwnd);
            } else {
                let mut ps: PAINTSTRUCT = zeroed();
                let _ = BeginPaint(hwnd, &mut ps);
                EndPaint(hwnd, &ps);
            }
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        WM_NCDESTROY => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut App;
            if !ptr.is_null() {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(ptr));
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn lparam_xy(lparam: LPARAM) -> (i32, i32) {
    let x = (lparam & 0xFFFF) as u16 as i16 as i32;
    let y = ((lparam >> 16) & 0xFFFF) as u16 as i16 as i32;
    (x, y)
}

unsafe fn client_size(hwnd: HWND) -> (i32, i32) {
    let mut rc: RECT = zeroed();
    GetClientRect(hwnd, &mut rc);
    (rc.right - rc.left, rc.bottom - rc.top)
}

fn contains(rect: &RECT, x: i32, y: i32) -> bool {
    x >= rect.left && x < rect.right && y >= rect.top && y < rect.bottom
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TileKind {
    App,
    System,
    Empty,
}

struct Tile {
    name: String,
    value: f64,
    kind: TileKind,
}

/// A drawn app tile, kept so mouse clicks can find it again.
struct TileHit {
    name: String,
    rect: RECT,
}

struct App {
    scale: f32,
    title_font: HFONT,
    label_font: HFONT,
    small_font: HFONT,
    bg: HBRUSH,
    panel: HBRUSH,
    system_brush: HBRUSH,
    empty_brush: HBRUSH,
    accent_brush: HBRUSH,
    knob_brush: HBRUSH,
    palettes: [Vec<HBRUSH>; 3],
    snapshot: sample::Snapshot,
    sampler: sample::Sampler,
    interval_s: u32,
    dragging: bool,
    selected: Option<String>,
    /// Tile rects from the last paint, per panel.
    hits: [Vec<TileHit>; 3],
    first_tick: bool,
    mem_dc: HDC,
    mem_bmp: HBITMAP,
    mem_old: *mut c_void,
    mem_size: (i32, i32),
}

impl App {
    fn new() -> Self {
        let dpi = unsafe { GetDpiForSystem() }.max(96);
        let scale = (dpi as f32 / 96.0).clamp(1.0, 3.0);
        let face = wide("Segoe UI");

        let font = |px: f32, weight: i32| unsafe {
            CreateFontW(
                -(px * scale).round() as i32,
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET as u32,
                OUT_DEFAULT_PRECIS as u32,
                CLIP_DEFAULT_PRECIS as u32,
                CLEARTYPE_QUALITY as u32,
                DEFAULT_PITCH as u32 | FF_DONTCARE as u32,
                face.as_ptr(),
            )
        };

        let palettes = std::array::from_fn(|i| {
            let (lo, hi) = PALETTES[i];
            (0..PALETTE_STEPS)
                .map(|step| {
                    let t = (step as f32 / (PALETTE_STEPS - 1) as f32).powf(0.85);
                    unsafe { CreateSolidBrush(lerp_color(lo, hi, t)) }
                })
                .collect()
        });

        let mut sampler = sample::Sampler::new();
        let snapshot = sampler.sample();

        Self {
            scale,
            title_font: font(14.0, FW_SEMIBOLD as i32),
            label_font: font(12.0, FW_NORMAL as i32),
            small_font: font(11.0, FW_NORMAL as i32),
            bg: unsafe { CreateSolidBrush(BG) },
            panel: unsafe { CreateSolidBrush(PANEL_BG) },
            system_brush: unsafe { CreateSolidBrush(SYSTEM_BG) },
            empty_brush: unsafe { CreateSolidBrush(EMPTY_BG) },
            accent_brush: unsafe { CreateSolidBrush(ACCENT) },
            knob_brush: unsafe { CreateSolidBrush(TEXT) },
            palettes,
            snapshot,
            sampler,
            interval_s: DEFAULT_INTERVAL_S,
            dragging: false,
            selected: None,
            hits: Default::default(),
            first_tick: true,
            mem_dc: ptr::null_mut(),
            mem_bmp: ptr::null_mut(),
            mem_old: ptr::null_mut(),
            mem_size: (0, 0),
        }
    }

    fn sample(&mut self) {
        self.snapshot = self.sampler.sample();
        // A killed (or exited) app must not stay selected forever.
        if let Some(selected) = &self.selected {
            if !self
                .snapshot
                .rows
                .iter()
                .any(|row| row.name.eq_ignore_ascii_case(selected))
            {
                self.selected = None;
            }
        }
    }

    /// Header geometry: the refresh slider and the End task button.
    fn header_layout(&self, w: i32) -> (RECT, RECT) {
        let s = self.scale;
        let margin = (8.0 * s).round() as i32;
        let row_h = (26.0 * s).round() as i32;
        let label_w = (70.0 * s).round() as i32; // "Refresh"
        let track_h = (6.0 * s).round() as i32;
        let mid = margin + row_h / 2;
        let track = RECT {
            left: margin + label_w,
            top: mid - track_h / 2,
            right: margin + label_w + (180.0 * s).round() as i32,
            bottom: mid - track_h / 2 + track_h,
        };
        let button_w = (120.0 * s).round() as i32;
        let button = RECT {
            left: w - margin - button_w,
            top: margin,
            right: w - margin,
            bottom: margin + row_h,
        };
        (track, button)
    }

    fn interval_from_x(&self, x: i32, track: RECT) -> u32 {
        let width = (track.right - track.left).max(1);
        let t = ((x - track.left) as f32 / width as f32).clamp(0.0, 1.0);
        MIN_INTERVAL_S + (t * (MAX_INTERVAL_S - MIN_INTERVAL_S) as f32).round() as u32
    }

    fn knob_x(&self, track: RECT) -> i32 {
        let t = (self.interval_s - MIN_INTERVAL_S) as f32 / (MAX_INTERVAL_S - MIN_INTERVAL_S) as f32;
        track.left + (t * (track.right - track.left) as f32).round() as i32
    }

    fn set_interval(&mut self, hwnd: HWND, seconds: u32) {
        let seconds = seconds.clamp(MIN_INTERVAL_S, MAX_INTERVAL_S);
        if seconds == self.interval_s {
            return;
        }
        self.interval_s = seconds;
        unsafe {
            SetTimer(hwnd, TIMER_ID, seconds * 1000, None);
            InvalidateRect(hwnd, ptr::null(), 0);
        }
    }

    fn update_title(&self, hwnd: HWND) {
        let title = match &self.selected {
            Some(name) => format!("{WINDOW_TITLE} - {name}"),
            None => WINDOW_TITLE.to_owned(),
        };
        let w = wide(&title);
        unsafe { SetWindowTextW(hwnd, w.as_ptr()) };
    }

    fn on_press(&mut self, hwnd: HWND, x: i32, y: i32) {
        let (w, _) = unsafe { client_size(hwnd) };
        let (track, button) = self.header_layout(w);

        // A generous grab zone around the thin track.
        let grab = (8.0 * self.scale).round() as i32;
        let knob_w = (10.0 * self.scale).round() as i32;
        let zone = RECT {
            left: track.left - knob_w,
            top: track.top - grab,
            right: track.right + knob_w,
            bottom: track.bottom + grab,
        };
        if zone.right < button.left && contains(&zone, x, y) {
            self.dragging = true;
            let seconds = self.interval_from_x(x, track);
            self.set_interval(hwnd, seconds);
            return;
        }

        if contains(&button, x, y) {
            self.kill_selected(hwnd);
            return;
        }

        let hit = self
            .hits
            .iter()
            .flat_map(|tiles| tiles.iter())
            .find(|hit| contains(&hit.rect, x, y))
            .map(|hit| hit.name.clone());
        if let Some(name) = hit {
            self.selected = if self.selected.as_deref() == Some(name.as_str()) {
                None
            } else {
                Some(name)
            };
            self.update_title(hwnd);
            unsafe { InvalidateRect(hwnd, ptr::null(), 0) };
        }
    }

    fn kill_selected(&mut self, hwnd: HWND) {
        let Some(name) = self.selected.clone() else { return };
        if is_critical(&name) {
            unsafe {
                message(
                    hwnd,
                    &format!("{name} is a critical Windows process and can't be ended."),
                    "End task",
                    MB_OK | MB_ICONWARNING,
                )
            };
            return;
        }
        let own = unsafe { GetCurrentProcessId() };
        let pids: Vec<u32> = self
            .snapshot
            .rows
            .iter()
            .find(|row| row.name.eq_ignore_ascii_case(&name))
            .map(|row| row.pids.iter().copied().filter(|&pid| pid != own).collect())
            .unwrap_or_default();
        if pids.is_empty() {
            unsafe {
                message(hwnd, &format!("No running processes found for {name}."), "End task", MB_OK)
            };
            return;
        }

        let text = format!(
            "End {name}?\n\nThis will terminate {} process{}. Unsaved work may be lost.",
            pids.len(),
            if pids.len() == 1 { "" } else { "es" }
        );
        let answer = unsafe { message(hwnd, &text, "End task", MB_YESNO | MB_ICONWARNING) };
        if answer != IDYES {
            return;
        }

        let (killed, failed) = terminate_pids(&pids);
        if failed > 0 {
            unsafe {
                message(
                    hwnd,
                    &format!(
                        "Ended {killed} process{}; {failed} could not be ended (protected, or already exited).",
                        if killed == 1 { "" } else { "es" }
                    ),
                    "End task",
                    MB_OK,
                )
            };
        }
        self.sample();
        self.update_title(hwnd);
        unsafe { InvalidateRect(hwnd, ptr::null(), 0) };
    }

    unsafe fn paint(&mut self, hwnd: HWND) {
        let mut ps: PAINTSTRUCT = zeroed();
        let hdc = BeginPaint(hwnd, &mut ps);
        let mut rc: RECT = zeroed();
        GetClientRect(hwnd, &mut rc);
        let (w, h) = (rc.right - rc.left, rc.bottom - rc.top);

        if w > 0 && h > 0 {
            self.ensure_backbuffer(hdc, w, h);
            let dc = if self.mem_dc.is_null() { hdc } else { self.mem_dc };
            FillRect(dc, &rc, self.bg);
            self.draw(dc, w, h);
            if dc != hdc {
                BitBlt(hdc, 0, 0, w, h, dc, 0, 0, SRCCOPY);
            }
        }
        EndPaint(hwnd, &ps);
    }

    unsafe fn ensure_backbuffer(&mut self, hdc: HDC, w: i32, h: i32) {
        if !self.mem_dc.is_null() && self.mem_size == (w, h) {
            return;
        }
        self.release_backbuffer();

        let dc = CreateCompatibleDC(hdc);
        if dc.is_null() {
            return;
        }
        let bmp = CreateCompatibleBitmap(hdc, w, h);
        if bmp.is_null() {
            DeleteDC(dc);
            return;
        }
        self.mem_old = SelectObject(dc, bmp);
        self.mem_dc = dc;
        self.mem_bmp = bmp;
        self.mem_size = (w, h);
    }

    unsafe fn release_backbuffer(&mut self) {
        if !self.mem_dc.is_null() {
            if !self.mem_old.is_null() {
                SelectObject(self.mem_dc, self.mem_old);
            }
            DeleteDC(self.mem_dc);
            self.mem_dc = ptr::null_mut();
        }
        if !self.mem_bmp.is_null() {
            DeleteObject(self.mem_bmp);
            self.mem_bmp = ptr::null_mut();
        }
        self.mem_old = ptr::null_mut();
        self.mem_size = (0, 0);
    }

    unsafe fn draw(&mut self, dc: HDC, w: i32, h: i32) {
        let s = self.scale;
        let margin = (8.0 * s).round() as i32;
        let gap = (8.0 * s).round() as i32;
        let header_h = (26.0 * s).round() as i32;
        self.draw_header(dc, w);

        let top = margin + header_h + gap;
        let bottom = h - margin;
        let usable = w - margin * 2 - gap * 2;
        if usable < 30 || bottom - top < 40 {
            return;
        }
        let panel_w = usable / 3;

        for (panel, title) in PANEL_TITLES.iter().enumerate() {
            let left = margin + panel as i32 * (panel_w + gap);
            let right = if panel == 2 { w - margin } else { left + panel_w };
            if right - left < 20 {
                return;
            }

            let bg_rect = RECT {
                left,
                top,
                right,
                bottom,
            };
            FillRect(dc, &bg_rect, self.panel);

            let pad = (12.0 * s).round() as i32;
            let header_top = top + (8.0 * s).round() as i32;
            let title_h = (18.0 * s).round() as i32;
            let sub_h = (14.0 * s).round() as i32;

            let title_rect = RECT {
                left: left + pad,
                top: header_top,
                right: right - pad,
                bottom: header_top + title_h,
            };
            draw_text(
                dc,
                title,
                self.title_font,
                TEXT,
                title_rect,
                DT_LEFT | DT_TOP | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
            );

            let sub_rect = RECT {
                left: left + pad,
                top: header_top + title_h + (2.0 * s).round() as i32,
                right: right - pad,
                bottom: header_top + title_h + sub_h,
            };
            draw_text(
                dc,
                &self.subtitle(panel),
                self.small_font,
                TEXT_DIM,
                sub_rect,
                DT_LEFT | DT_TOP | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
            );

            let inner = (6.0 * s).round() as i32;
            let area = RECT {
                left: left + inner,
                top: top + (50.0 * s).round() as i32,
                right: right - inner,
                bottom: bottom - inner,
            };
            if area.right > area.left && area.bottom > area.top {
                self.draw_treemap(dc, area, panel);
            }
        }
    }

    unsafe fn draw_header(&self, dc: HDC, w: i32) {
        let s = self.scale;
        let margin = (8.0 * s).round() as i32;
        let (track, button) = self.header_layout(w);
        let row_h = (26.0 * s).round() as i32;
        let top = margin;

        let label_rect = RECT {
            left: margin,
            top,
            right: track.left - (8.0 * s).round() as i32,
            bottom: top + row_h,
        };
        draw_text(
            dc,
            "Refresh",
            self.label_font,
            TEXT,
            label_rect,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );

        FillRect(dc, &track, self.empty_brush);
        let knob_x = self.knob_x(track);
        let filled = RECT {
            right: knob_x,
            ..track
        };
        FillRect(dc, &filled, self.accent_brush);

        let knob_w = (10.0 * s).round() as i32;
        let knob_h = (16.0 * s).round() as i32;
        let mid = (track.top + track.bottom) / 2;
        let knob = RECT {
            left: knob_x - knob_w / 2,
            top: mid - knob_h / 2,
            right: knob_x + knob_w / 2,
            bottom: mid + knob_h / 2,
        };
        FillRect(dc, &knob, self.knob_brush);

        let value_rect = RECT {
            left: track.right + (10.0 * s).round() as i32,
            top,
            right: track.right + (70.0 * s).round() as i32,
            bottom: top + row_h,
        };
        draw_text(
            dc,
            &format!("{} s", self.interval_s),
            self.label_font,
            TEXT,
            value_rect,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );

        let selected = self.selected.as_deref().map(|name| {
            let procs = self
                .snapshot
                .rows
                .iter()
                .find(|row| row.name.eq_ignore_ascii_case(name))
                .map(|row| row.pids.len())
                .unwrap_or(0);
            format!(
                "Selected: {name} ({} process{})",
                procs,
                if procs == 1 { "" } else { "es" }
            )
        });
        let sel_text = selected.as_deref().unwrap_or("Click a tile to select");
        let sel_rect = RECT {
            left: value_rect.right + (12.0 * s).round() as i32,
            top,
            right: button.left - (8.0 * s).round() as i32,
            bottom: top + row_h,
        };
        if sel_rect.right > sel_rect.left {
            draw_text(
                dc,
                sel_text,
                self.small_font,
                TEXT_DIM,
                sel_rect,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
            );
        }

        let enabled = self.selected.is_some();
        FillRect(dc, &button, if enabled { self.system_brush } else { self.empty_brush });
        draw_text(
            dc,
            "End task (Del)",
            self.label_font,
            if enabled { TEXT } else { TEXT_DIM },
            button,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
    }

    fn subtitle(&self, panel: usize) -> String {
        let count = self
            .snapshot
            .rows
            .iter()
            .filter(|row| metric(row, panel) > 0.0)
            .count();
        let used = self.used_total(panel);
        let capacity = self.capacity(panel);
        let empty = (capacity - used.max(self.app_total(panel))).max(0.0);
        match panel {
            0 => format!(
                "{count} apps  ·  {} used  ·  {} empty",
                format_pct(used),
                format_pct(empty)
            ),
            1 if capacity > 0.0 => format!(
                "{count} apps  ·  {} / {}  ·  {} empty",
                format_bytes(used as u64),
                format_bytes(capacity as u64),
                format_bytes(empty as u64)
            ),
            1 => format!("{count} apps  ·  {}", format_bytes(self.app_total(panel) as u64)),
            _ if capacity > 0.0 => format!(
                "{count} apps  ·  {} / {}  ·  {} empty",
                format_bytes(used as u64),
                format_bytes(capacity as u64),
                format_bytes(empty as u64)
            ),
            _ => format!("{count} apps  ·  {} in use", format_bytes(self.app_total(panel) as u64)),
        }
    }

    fn app_total(&self, panel: usize) -> f64 {
        self.snapshot
            .rows
            .iter()
            .map(|row| metric(row, panel))
            .filter(|v| *v > 0.0)
            .sum()
    }

    fn capacity(&self, panel: usize) -> f64 {
        match panel {
            0 => 100.0,
            1 => self.snapshot.totals.gpu_mem_total as f64,
            _ => self.snapshot.totals.ram_total as f64,
        }
    }

    fn used_total(&self, panel: usize) -> f64 {
        let app = self.app_total(panel);
        let capacity = self.capacity(panel);
        let used = match panel {
            0 => app,
            1 => (self.snapshot.totals.gpu_mem_used as f64).max(app),
            _ => {
                let total = self.snapshot.totals.ram_total as f64;
                let avail = self.snapshot.totals.ram_avail as f64;
                (total - avail).max(app)
            }
        };
        used.min(capacity)
    }

    unsafe fn draw_treemap(&mut self, dc: HDC, area: RECT, panel: usize) {
        let mut apps: Vec<Tile> = self
            .snapshot
            .rows
            .iter()
            .map(|row| Tile {
                name: row.name.clone(),
                value: metric(row, panel),
                kind: TileKind::App,
            })
            .filter(|tile| tile.value > 0.0)
            .collect();
        apps.sort_by(|a, b| b.value.total_cmp(&a.value));

        let app_total: f64 = apps.iter().map(|tile| tile.value).sum();
        let max_app = apps.first().map(|tile| tile.value).unwrap_or(0.0);
        if apps.len() > MAX_TILES {
            let rest: f64 = apps[MAX_TILES..].iter().map(|tile| tile.value).sum();
            apps.truncate(MAX_TILES);
            if rest > 0.0 {
                apps.push(Tile {
                    name: "Other".into(),
                    value: rest,
                    kind: TileKind::App,
                });
            }
        }

        // Fill the remainder of each resource with what the process list
        // cannot attribute. "Empty" is the free capacity; "System / shared"
        // is used memory outside the per-process counters.
        let capacity = self.capacity(panel);
        let mut items = apps;
        if capacity > 0.0 {
            let used = self.used_total(panel);
            let system = (used - app_total).max(0.0);
            if system > 0.0 {
                items.push(Tile {
                    name: "System / shared".into(),
                    value: system,
                    kind: TileKind::System,
                });
            }
            let empty = (capacity - used.max(app_total)).max(0.0);
            if empty > 0.0 {
                items.push(Tile {
                    name: "Empty".into(),
                    value: empty,
                    kind: TileKind::Empty,
                });
            }
        }

        self.hits[panel].clear();
        if items.is_empty() {
            draw_text(
                dc,
                "No data",
                self.small_font,
                TEXT_DIM,
                area,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );
            return;
        }
        items.sort_by(|a, b| b.value.total_cmp(&a.value));

        let values: Vec<f64> = items.iter().map(|tile| tile.value).collect();
        let bounds = squarify::Rect::new(
            area.left as f32,
            area.top as f32,
            area.right as f32,
            area.bottom as f32,
        );
        let rects = squarify::squarify(&values, bounds);
        let max_ln = max_app.ln_1p();

        for (item, r) in items.iter().zip(rects.iter()) {
            let mut tile = RECT {
                left: r.x0.round() as i32,
                top: r.y0.round() as i32,
                right: r.x1.round() as i32,
                bottom: r.y1.round() as i32,
            };
            if tile.right <= tile.left || tile.bottom <= tile.top {
                continue;
            }
            // 1 px gap so neighbouring tiles never blur together.
            if tile.right - tile.left > 2 {
                tile.left += 1;
                tile.right -= 1;
            }
            if tile.bottom - tile.top > 2 {
                tile.top += 1;
                tile.bottom -= 1;
            }

            let (brush, name_color) = match item.kind {
                TileKind::App => {
                    let t = if max_ln > 0.0 {
                        (item.value.ln_1p() / max_ln).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let idx = (t * (PALETTE_STEPS - 1) as f64).round() as usize;
                    (self.palettes[panel][idx], TEXT)
                }
                TileKind::System => (self.system_brush, TEXT),
                TileKind::Empty => (self.empty_brush, TEXT_DIM),
            };
            FillRect(dc, &tile, brush);
            self.draw_tile_text(dc, tile, &item.name, item.value, panel, name_color);

            if item.kind == TileKind::App {
                let selected = self
                    .selected
                    .as_ref()
                    .is_some_and(|sel| sel.eq_ignore_ascii_case(&item.name));
                if selected {
                    draw_frame(dc, tile, self.accent_brush, (2.0 * self.scale).round() as i32);
                }
                self.hits[panel].push(TileHit {
                    name: item.name.clone(),
                    rect: tile,
                });
            }
        }
    }

    unsafe fn draw_tile_text(
        &self,
        dc: HDC,
        tile: RECT,
        name: &str,
        value: f64,
        panel: usize,
        name_color: COLORREF,
    ) {
        let s = self.scale;
        let pad = (4.0 * s).round() as i32;
        let tw = tile.right - tile.left;
        let th = tile.bottom - tile.top;
        if tw < (34.0 * s) as i32 || th < (15.0 * s) as i32 {
            return;
        }

        let flags = DT_LEFT | DT_TOP | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX;
        if th >= (28.0 * s) as i32 && tw >= (52.0 * s) as i32 {
            let line = (14.0 * s).round() as i32;
            let name_rect = RECT {
                left: tile.left + pad,
                top: tile.top + pad,
                right: tile.right - pad,
                bottom: (tile.top + pad + line).min(tile.bottom - pad),
            };
            if name_rect.bottom > name_rect.top {
                draw_text(dc, name, self.label_font, name_color, name_rect, flags);
            }

            let value_rect = RECT {
                left: tile.left + pad,
                top: name_rect.bottom,
                right: tile.right - pad,
                bottom: (name_rect.bottom + line).min(tile.bottom - pad),
            };
            if value_rect.bottom > value_rect.top {
                draw_text(
                    dc,
                    &format_value(panel, value),
                    self.small_font,
                    TEXT_DIM,
                    value_rect,
                    flags,
                );
            }
        } else {
            let text_rect = RECT {
                left: tile.left + pad,
                top: tile.top,
                right: tile.right - pad,
                bottom: tile.bottom,
            };
            draw_text(
                dc,
                name,
                self.small_font,
                name_color,
                text_rect,
                flags | DT_VCENTER,
            );
        }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        unsafe {
            self.release_backbuffer();
            for palette in &self.palettes {
                for &brush in palette {
                    DeleteObject(brush);
                }
            }
            DeleteObject(self.bg);
            DeleteObject(self.panel);
            DeleteObject(self.system_brush);
            DeleteObject(self.empty_brush);
            DeleteObject(self.accent_brush);
            DeleteObject(self.knob_brush);
            DeleteObject(self.title_font);
            DeleteObject(self.label_font);
            DeleteObject(self.small_font);
        }
    }
}

fn metric(row: &sample::Row, panel: usize) -> f64 {
    match panel {
        0 => f64::from(row.gpu),
        1 => row.gpu_mem as f64,
        _ => row.ram as f64,
    }
}

fn is_critical(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    CRITICAL_NAMES.contains(&lower.as_str())
}

/// Terminates each PID; returns (terminated, failed). A process that already
/// exited counts as failed, like one that is protected.
fn terminate_pids(pids: &[u32]) -> (usize, usize) {
    let mut killed = 0;
    let mut failed = 0;
    for &pid in pids {
        unsafe {
            let handle = OpenProcess(PROCESS_TERMINATE, 0, pid);
            if handle.is_null() {
                failed += 1;
                continue;
            }
            if TerminateProcess(handle, 1) != 0 {
                killed += 1;
            } else {
                failed += 1;
            }
            CloseHandle(handle);
        }
    }
    (killed, failed)
}

unsafe fn message(hwnd: HWND, text: &str, caption: &str, style: u32) -> i32 {
    let t = wide(text);
    let c = wide(caption);
    MessageBoxW(hwnd, t.as_ptr(), c.as_ptr(), style)
}

fn format_pct(v: f64) -> String {
    if v >= 99.5 {
        "100%".into()
    } else if v >= 10.0 {
        format!("{v:.0}%")
    } else if v >= 1.0 {
        format!("{v:.1}%")
    } else if v >= 0.05 {
        format!("{v:.2}%")
    } else {
        "<0.1%".into()
    }
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        return format!("{bytes} B");
    }
    let digits = if value >= 100.0 {
        0
    } else if value >= 10.0 {
        1
    } else {
        2
    };
    format!("{value:.digits$} {}", UNITS[unit])
}

fn format_value(panel: usize, value: f64) -> String {
    match panel {
        0 => format_pct(value),
        _ => format_bytes(value as u64),
    }
}

fn lerp_color(a: COLORREF, b: COLORREF, t: f32) -> COLORREF {
    let mix = |x: u32, y: u32| -> u32 { (x as f32 + (y as f32 - x as f32) * t).round() as u32 };
    let r = mix(a & 0xFF, b & 0xFF);
    let g = mix((a >> 8) & 0xFF, (b >> 8) & 0xFF);
    let bl = mix((a >> 16) & 0xFF, (b >> 16) & 0xFF);
    r | g << 8 | bl << 16
}

unsafe fn draw_text(
    dc: HDC,
    text: &str,
    font: HFONT,
    color: COLORREF,
    mut rect: RECT,
    flags: u32,
) {
    if text.is_empty() || rect.right <= rect.left || rect.bottom <= rect.top {
        return;
    }
    let old = SelectObject(dc, font);
    SetBkMode(dc, TRANSPARENT as i32);
    SetTextColor(dc, color);
    let buf: Vec<u16> = text.encode_utf16().collect();
    DrawTextW(dc, buf.as_ptr(), buf.len() as i32, &mut rect, flags);
    SelectObject(dc, old);
}

/// A rectangular outline `thickness` px wide, drawn inside `rect`.
unsafe fn draw_frame(dc: HDC, rect: RECT, brush: HBRUSH, thickness: i32) {
    let t = thickness.min((rect.right - rect.left) / 2).min((rect.bottom - rect.top) / 2);
    if t <= 0 {
        return;
    }
    let bars = [
        RECT {
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: rect.top + t,
        },
        RECT {
            left: rect.left,
            top: rect.bottom - t,
            right: rect.right,
            bottom: rect.bottom,
        },
        RECT {
            left: rect.left,
            top: rect.top + t,
            right: rect.left + t,
            bottom: rect.bottom - t,
        },
        RECT {
            left: rect.right - t,
            top: rect.top + t,
            right: rect.right,
            bottom: rect.bottom - t,
        },
    ];
    for bar in &bars {
        FillRect(dc, bar, brush);
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interval_maps_to_the_track() {
        let track = RECT {
            left: 100,
            top: 0,
            right: 280,
            bottom: 6,
        };
        // Without an App instance the mapping helpers are plain math, so
        // check them through a stand-in struct with the same fields.
        let t = |x: i32| {
            let width = (track.right - track.left).max(1);
            let f = ((x - track.left) as f32 / width as f32).clamp(0.0, 1.0);
            MIN_INTERVAL_S + (f * (MAX_INTERVAL_S - MIN_INTERVAL_S) as f32).round() as u32
        };
        assert_eq!(t(track.left), MIN_INTERVAL_S);
        assert_eq!(t(track.right), MAX_INTERVAL_S);
        assert_eq!(t(track.left - 50), MIN_INTERVAL_S);
        assert_eq!(t(track.right + 50), MAX_INTERVAL_S);
    }

    #[test]
    fn critical_processes_are_refused() {
        assert!(is_critical("lsass"));
        assert!(is_critical("System"));
        assert!(is_critical("csrss"));
        assert!(!is_critical("chrome"));
        assert!(!is_critical("explorer"));
    }

    #[test]
    fn terminates_a_child_process() {
        let mut child = std::process::Command::new("cmd")
            .args(["/C", "ping -n 30 127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn child");
        let pid = child.id();
        let (killed, failed) = terminate_pids(&[pid]);
        assert_eq!((killed, failed), (1, 0));
        // Ends promptly instead of waiting out the ping.
        let status = child.wait().expect("wait for child");
        assert!(!status.success());
        assert_eq!(terminate_pids(&[u32::MAX]), (0, 1));
    }
}
