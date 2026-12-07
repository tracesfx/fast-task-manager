// Hide the console window in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Barebones Fast Task Manager: one window, three treemaps (RAM, GPU %, GPU
//! memory), each including the unused space. Raw Win32 + GDI; it repaints
//! only when new data arrives, the window changes, or the hovered tile does,
//! and does no work at all while minimized.

mod crash;
mod sys;
mod treemap;

use std::cell::RefCell;
use std::collections::HashMap;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use sys::{Gpu, GpuSample, Proc, Procs, Want};
use treemap::{squarify, Rect as TRect};

const TICK_MS: u32 = 2000;
const TIMER_TICK: usize = 1;
const TIMER_FIRST: usize = 2;
const BAR_H: i32 = 28;
const TABS: [&str; 3] = ["RAM", "GPU %", "GPU memory"];
const TAB_W: i32 = 110;
/// Tiles that would be smaller than this many pixels are folded together.
const MIN_TILE_PX: f64 = 900.0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Ram,
    GpuUtil,
    GpuMem,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Proc,
    System,
    Free,
    Small,
}

struct Tile {
    label: String,
    value: f64,
    kind: Kind,
    rect: TRect,
}

struct App {
    mode: Mode,
    procs: Procs,
    list: Vec<Proc>,
    gpu: Option<Gpu>,
    sample: Option<GpuSample>,
    tiles: Vec<Tile>,
    /// Text for the right side of the bar ("Used x of y").
    summary: String,
    note: &'static str,
    hover: Option<usize>,
    size: (i32, i32),
    font: HFONT,
    minimized: bool,
}

thread_local! { static APP: RefCell<Option<App>> = const { RefCell::new(None) }; }

fn main() {
    crash::install();
    unsafe {
        SetProcessDPIAware();
        let hinst = GetModuleHandleW(null());
        let class = wide("FastTaskManagerTreemap");
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst,
            hIcon: LoadImageW(hinst, 1 as _, IMAGE_ICON, 0, 0, LR_DEFAULTSIZE) as _,
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            lpszClassName: class.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassW(&wc);
        let font = CreateFontW(
            -15, 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, CLEARTYPE_QUALITY as u32, 0, wide("Segoe UI").as_ptr(),
        );
        APP.with(|a| {
            *a.borrow_mut() = Some(App {
                mode: Mode::Ram,
                procs: Procs::default(),
                list: Vec::new(),
                gpu: None,
                sample: None,
                tiles: Vec::new(),
                summary: String::new(),
                note: "",
                hover: None,
                size: (0, 0),
                font,
                minimized: false,
            })
        });
        let title = wide("Fast Task Manager");
        let hwnd = CreateWindowExW(
            0, class.as_ptr(), title.as_ptr(), WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            CW_USEDEFAULT, CW_USEDEFAULT, 1000, 680, null_mut(), null_mut(), hinst, null(),
        );
        if hwnd.is_null() {
            return;
        }
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // Messages sent while the app is already borrowed (nested) are ignored.
    let handled = APP.with(|cell| {
        let Ok(mut guard) = cell.try_borrow_mut() else { return None };
        let app = guard.as_mut()?;
        match msg {
            WM_CREATE => {
                SetTimer(hwnd, TIMER_TICK, TICK_MS, None);
                app.refresh(hwnd, true);
                Some(0)
            }
            WM_SIZE => {
                app.size = ((lp & 0xFFFF) as i32, ((lp >> 16) & 0xFFFF) as i32);
                if wp as u32 == SIZE_MINIMIZED {
                    // Stop all work and give memory back while minimized.
                    app.minimized = true;
                    KillTimer(hwnd, TIMER_TICK);
                    KillTimer(hwnd, TIMER_FIRST);
                    app.gpu = None;
                    SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
                } else {
                    if app.minimized {
                        app.minimized = false;
                        SetTimer(hwnd, TIMER_TICK, TICK_MS, None);
                        app.refresh(hwnd, true);
                    }
                    app.layout();
                    InvalidateRect(hwnd, null(), 0);
                }
                Some(0)
            }
            WM_TIMER => {
                if wp == TIMER_FIRST {
                    KillTimer(hwnd, TIMER_FIRST);
                }
                app.refresh(hwnd, false);
                Some(0)
            }
            WM_MOUSEMOVE => {
                let (x, y) = ((lp & 0xFFFF) as i16 as i32, ((lp >> 16) & 0xFFFF) as i16 as i32);
                let hover = app.tiles.iter().position(|t| t.rect.contains(x as f64, y as f64));
                if hover != app.hover {
                    app.hover = hover;
                    let bar = RECT { left: 0, top: 0, right: app.size.0, bottom: BAR_H };
                    InvalidateRect(hwnd, &bar, 0);
                }
                Some(0)
            }
            WM_LBUTTONDOWN => {
                let (x, y) = ((lp & 0xFFFF) as i16 as i32, ((lp >> 16) & 0xFFFF) as i16 as i32);
                if y < BAR_H && x < TAB_W * 3 {
                    app.set_mode(hwnd, [Mode::Ram, Mode::GpuUtil, Mode::GpuMem][(x / TAB_W) as usize]);
                }
                Some(0)
            }
            WM_KEYDOWN => {
                let next = match wp as u8 {
                    b'1' => Some(Mode::Ram),
                    b'2' => Some(Mode::GpuUtil),
                    b'3' => Some(Mode::GpuMem),
                    0x09 => Some(match app.mode {
                        Mode::Ram => Mode::GpuUtil,
                        Mode::GpuUtil => Mode::GpuMem,
                        Mode::GpuMem => Mode::Ram,
                    }),
                    0x74 => {
                        app.refresh(hwnd, true);
                        None
                    }
                    _ => None,
                };
                if let Some(m) = next {
                    app.set_mode(hwnd, m);
                }
                Some(0)
            }
            WM_ERASEBKGND => Some(1),
            WM_PAINT => {
                app.paint(hwnd);
                Some(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                Some(0)
            }
            _ => None,
        }
    });
    match handled {
        Some(r) => r,
        None => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

impl App {
    fn set_mode(&mut self, hwnd: HWND, mode: Mode) {
        if mode == self.mode {
            return;
        }
        crash::trace_next(60);
        crash::trace("switch: start");
        self.mode = mode;
        self.gpu = None;
        self.sample = None;
        self.hover = None;
        self.refresh(hwnd, true);
    }

    /// Reads fresh data and redraws. `restart` rebuilds the GPU query when a
    /// GPU view needs one (its first reading is only a baseline, so the real
    /// sample comes shortly after).
    fn refresh(&mut self, hwnd: HWND, restart: bool) {
        let want = match self.mode {
            Mode::Ram => None,
            Mode::GpuUtil => Some(Want::Util),
            Mode::GpuMem => Some(Want::Memory),
        };
        crash::trace("refresh: read processes");
        self.procs.read(&mut self.list);
        crash::trace("refresh: processes read");
        match want {
            None => self.gpu = None,
            Some(w) => {
                if self.gpu.is_none() || (restart && self.sample.is_none()) {
                    crash::trace("refresh: Gpu::new");
                    self.gpu = Some(Gpu::new(w));
                    crash::trace("refresh: Gpu::new done");
                    self.sample = None;
                    unsafe { SetTimer(hwnd, TIMER_FIRST, 700, None) };
                } else if let Some(g) = &mut self.gpu {
                    crash::trace("refresh: sample");
                    self.sample = Some(g.sample());
                    crash::trace("refresh: sample done");
                }
            }
        }
        crash::trace("refresh: build");
        self.build();
        crash::trace("refresh: layout");
        self.layout();
        crash::trace("refresh: invalidate");
        unsafe { InvalidateRect(hwnd, null(), 0) };
    }

    /// Builds the tile list (values only) for the current mode.
    fn build(&mut self) {
        self.tiles.clear();
        self.note = "";
        self.summary.clear();
        let mut by_name: HashMap<String, f64> = HashMap::new();
        let mut add = |name: &str, v: f64| {
            if v > 0.0 {
                *by_name.entry(name.to_ascii_lowercase()).or_insert(0.0) += v;
            }
        };
        match self.mode {
            Mode::Ram => {
                let (total, avail) = sys::memory();
                for p in &self.list {
                    add(&p.name, p.private as f64);
                }
                let procs: f64 = by_name.values().sum();
                let in_use = (total - avail.min(total)) as f64;
                self.push_groups(by_name);
                self.push_special(Kind::System, "System, shared and cache", in_use - procs);
                self.push_special(Kind::Free, "Available", avail as f64);
                self.summary = format!("{} used of {}", bytes(in_use), bytes(total as f64));
            }
            Mode::GpuUtil | Mode::GpuMem => {
                let Some(s) = &self.sample else {
                    self.note = if self.gpu.as_ref().is_some_and(|g| !g.available()) { "No GPU counters available" } else { "Sampling…" };
                    return;
                };
                let (cap, used) = (s.total as f64, s.used);
                for p in &self.list {
                    add(&p.name, s.per_pid.get(&p.pid).copied().unwrap_or(0.0));
                }
                let procs: f64 = by_name.values().sum();
                if self.mode == Mode::GpuUtil {
                    // Busiest-engine figures can add up past 100.
                    let total = procs.max(100.0);
                    self.push_groups(by_name);
                    self.push_special(Kind::Free, "Idle", total - procs);
                    self.summary = format!("{} of {} busy", pct(procs), pct(total));
                } else {
                    let total = cap.max(used).max(procs);
                    let in_use = used.max(procs);
                    self.push_groups(by_name);
                    self.push_special(Kind::System, "Other / system", used - procs);
                    self.push_special(Kind::Free, "Free", total - in_use);
                    self.summary = format!("{} of {} in use", bytes(in_use), bytes(total));
                    if total <= 0.0 {
                        self.note = "No GPU counters available";
                    }
                }
            }
        }
    }

    fn push_groups(&mut self, groups: HashMap<String, f64>) {
        for (label, value) in groups {
            self.tiles.push(Tile { label, value, kind: Kind::Proc, rect: TRect::default() });
        }
    }

    fn push_special(&mut self, kind: Kind, label: &str, value: f64) {
        if value > 0.0 {
            self.tiles.push(Tile { label: label.into(), value, kind, rect: TRect::default() });
        }
    }

    /// Sorts, folds tiny tiles into one, and computes rectangles.
    fn layout(&mut self) {
        let (w, h) = (self.size.0 as f64, (self.size.1 - BAR_H) as f64);
        if w <= 0.0 || h <= 0.0 || self.tiles.is_empty() {
            return;
        }
        self.tiles.retain(|t| t.kind != Kind::Small);
        self.tiles.sort_by(|a, b| b.value.total_cmp(&a.value).then_with(|| a.label.cmp(&b.label)));
        let total: f64 = self.tiles.iter().map(|t| t.value).sum();
        let min_value = total * MIN_TILE_PX / (w * h);
        let first_small = self.tiles.iter().position(|t| t.value < min_value);
        if let Some(i) = first_small {
            let rest = self.tiles.split_off(i);
            if rest.len() == 1 {
                self.tiles.extend(rest);
            } else {
                let value = rest.iter().map(|t| t.value).sum();
                let label = format!("{} smaller", rest.len());
                let at = self.tiles.iter().position(|t| t.value < value).unwrap_or(self.tiles.len());
                self.tiles.insert(at, Tile { label, value, kind: Kind::Small, rect: TRect::default() });
            }
        }
        let values: Vec<f64> = self.tiles.iter().map(|t| t.value).collect();
        let rects = squarify(&values, TRect { x0: 0.0, y0: BAR_H as f64, x1: w, y1: BAR_H as f64 + h });
        for (t, r) in self.tiles.iter_mut().zip(rects) {
            t.rect = r;
        }
        self.hover = None;
    }

    fn paint(&mut self, hwnd: HWND) {
        crash::trace("paint");
        unsafe {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            let (w, h) = self.size;
            if w > 0 && h > 0 {
                let mem = CreateCompatibleDC(hdc);
                let bmp = CreateCompatibleBitmap(hdc, w, h);
                let old_bmp = SelectObject(mem, bmp);
                let old_font = SelectObject(mem, self.font);
                SetBkMode(mem, TRANSPARENT as i32);
                self.draw(mem, w, h);
                BitBlt(hdc, 0, 0, w, h, mem, 0, 0, SRCCOPY);
                SelectObject(mem, old_font);
                SelectObject(mem, old_bmp);
                DeleteObject(bmp);
                DeleteDC(mem);
            }
            EndPaint(hwnd, &ps);
        }
    }

    unsafe fn draw(&self, dc: HDC, w: i32, h: i32) {
        fill(dc, RECT { left: 0, top: 0, right: w, bottom: h }, rgb(24, 24, 27));
        // Tab bar.
        fill(dc, RECT { left: 0, top: 0, right: w, bottom: BAR_H }, rgb(38, 38, 43));
        let active = match self.mode {
            Mode::Ram => 0,
            Mode::GpuUtil => 1,
            Mode::GpuMem => 2,
        };
        for (i, name) in TABS.iter().enumerate() {
            let r = RECT { left: i as i32 * TAB_W, top: 0, right: (i as i32 + 1) * TAB_W, bottom: BAR_H };
            if i == active {
                fill(dc, r, rgb(70, 110, 190));
            }
            SetTextColor(dc, rgb(240, 240, 240));
            text(dc, name, r, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        }
        // Hovered tile (or the summary) on the right of the tabs.
        let fmt = if self.mode == Mode::GpuUtil { pct as fn(f64) -> String } else { bytes };
        let info = match self.hover.and_then(|i| self.tiles.get(i)) {
            Some(t) => format!("{}: {}", t.label, fmt(t.value)),
            None => self.summary.clone(),
        };
        SetTextColor(dc, rgb(200, 200, 205));
        text(dc, &info, RECT { left: TAB_W * 3 + 12, top: 0, right: w - 8, bottom: BAR_H }, DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);

        if self.tiles.is_empty() {
            SetTextColor(dc, rgb(160, 160, 165));
            let note = if self.note.is_empty() { "Nothing to show" } else { self.note };
            text(dc, note, RECT { left: 0, top: BAR_H, right: w, bottom: h }, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            return;
        }
        for (i, t) in self.tiles.iter().enumerate() {
            let r = RECT {
                left: t.rect.x0.round() as i32 + 1,
                top: t.rect.y0.round() as i32 + 1,
                right: t.rect.x1.round() as i32,
                bottom: t.rect.y1.round() as i32,
            };
            if r.right <= r.left || r.bottom <= r.top {
                continue;
            }
            let color = match t.kind {
                Kind::Free => rgb(16, 16, 18),
                Kind::System => rgb(84, 86, 98),
                Kind::Small => rgb(96, 78, 78),
                Kind::Proc => hue_color(&t.label),
            };
            fill(dc, r, if self.hover == Some(i) { lighten(color) } else { color });
            if t.kind == Kind::Free {
                let brush = CreateSolidBrush(rgb(60, 60, 66));
                FrameRect(dc, &r, brush);
                DeleteObject(brush);
            }
            let (tw, th) = (r.right - r.left, r.bottom - r.top);
            if tw >= 56 && th >= 20 {
                SetTextColor(dc, if t.kind == Kind::Free { rgb(150, 150, 156) } else { rgb(245, 245, 245) });
                let inner = RECT { left: r.left + 5, top: r.top + 3, right: r.right - 4, bottom: r.bottom - 2 };
                text(dc, &t.label, inner, DT_LEFT | DT_TOP | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX);
                if th >= 40 {
                    let line2 = RECT { top: inner.top + 17, ..inner };
                    text(dc, &fmt(t.value), line2, DT_LEFT | DT_TOP | DT_SINGLELINE | DT_END_ELLIPSIS);
                }
            }
        }
    }
}

unsafe fn fill(dc: HDC, r: RECT, color: u32) {
    let b = CreateSolidBrush(color);
    FillRect(dc, &r, b);
    DeleteObject(b);
}

unsafe fn text(dc: HDC, s: &str, mut r: RECT, flags: u32) {
    let w: Vec<u16> = s.encode_utf16().collect();
    DrawTextW(dc, w.as_ptr(), w.len() as i32, &mut r, flags);
}

fn rgb(r: u8, g: u8, b: u8) -> u32 {
    r as u32 | (g as u32) << 8 | (b as u32) << 16
}

fn lighten(c: u32) -> u32 {
    let ch = |s: u32| (((c >> s) & 0xFF) + 36).min(255) as u8;
    rgb(ch(0), ch(8), ch(16))
}

/// A stable muted color per name.
fn hue_color(name: &str) -> u32 {
    let mut h: u32 = 2166136261;
    for b in name.bytes() {
        h = (h ^ b as u32).wrapping_mul(16777619);
    }
    let hue = (h % 360) as f32;
    let (s, l) = (0.42f32, 0.36f32);
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let x = c * (1.0 - ((hue / 60.0) % 2.0 - 1.0).abs());
    let m = l - c / 2.0;
    let (r, g, b) = match (hue / 60.0) as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let q = |v: f32| ((v + m) * 255.0) as u8;
    rgb(q(r), q(g), q(b))
}

fn bytes(v: f64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let (mut v, mut i) = (v.max(0.0), 0);
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i < 2 { format!("{v:.0} {}", U[i]) } else { format!("{v:.1} {}", U[i]) }
}

fn pct(v: f64) -> String {
    format!("{v:.1}%")
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        assert_eq!(bytes(512.0), "512 B");
        assert_eq!(bytes(3.5 * 1024.0 * 1024.0 * 1024.0), "3.5 GB");
        assert_eq!(pct(12.34), "12.3%");
        assert_eq!(hue_color("a"), hue_color("a"));
    }
}
