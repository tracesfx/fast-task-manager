// Hide the console window in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Barebones Fast Task Manager: one window, three treemaps at once (RAM,
//! GPU %, GPU memory), each including the unused space. Raw Win32 + GDI; it repaints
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

use sys::{Gpu, GpuSample, Proc, Procs};
use treemap::{squarify, Rect as TRect};

const TICK_MS: u32 = 2000;
const TIMER_TICK: usize = 1;
const TIMER_FIRST: usize = 2;
const HEADER: f64 = 24.0;
const GAP: f64 = 4.0;
/// Tiles that would be smaller than this many pixels are folded together.
const MIN_TILE_PX: f64 = 900.0;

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

struct Pane {
    title: &'static str,
    area: TRect,
    tiles: Vec<Tile>,
    summary: String,
    note: String,
    fmt: fn(f64) -> String,
}

impl Pane {
    fn new(title: &'static str, fmt: fn(f64) -> String) -> Self {
        Pane { title, area: TRect::default(), tiles: Vec::new(), summary: String::new(), note: String::new(), fmt }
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
        let a = TRect { y0: self.area.y0 + HEADER, ..self.area };
        if a.w() <= 0.0 || a.h() <= 0.0 || self.tiles.is_empty() {
            return;
        }
        self.tiles.retain(|t| t.kind != Kind::Small);
        self.tiles.sort_by(|x, y| y.value.total_cmp(&x.value).then_with(|| x.label.cmp(&y.label)));
        let total: f64 = self.tiles.iter().map(|t| t.value).sum();
        let min_value = total * MIN_TILE_PX / (a.w() * a.h());
        if let Some(i) = self.tiles.iter().position(|t| t.value < min_value) {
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
        for (t, r) in self.tiles.iter_mut().zip(squarify(&values, a)) {
            t.rect = r;
        }
    }
}

struct App {
    panes: [Pane; 3],
    procs: Procs,
    list: Vec<Proc>,
    gpu: Option<Gpu>,
    sample: Option<GpuSample>,
    /// A previous run died while starting the GPU sampler: leave it off.
    gpu_disabled: bool,
    guard_armed: bool,
    hover: Option<(usize, usize)>,
    size: (i32, i32),
    font: HFONT,
    minimized: bool,
}

thread_local! { static APP: RefCell<Option<App>> = const { RefCell::new(None) }; }

fn guard_path() -> std::path::PathBuf {
    std::env::temp_dir().join("ftm-gpu-guard")
}

fn main() {
    crash::install();
    crash::trace_next(80); // breadcrumbs for the first GPU start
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
                panes: [
                    Pane::new("RAM", bytes),
                    Pane::new("GPU %", pct),
                    Pane::new("GPU memory", bytes),
                ],
                procs: Procs::default(),
                list: Vec::new(),
                gpu: None,
                sample: None,
                gpu_disabled: guard_path().exists(),
                guard_armed: false,
                hover: None,
                size: (0, 0),
                font,
                minimized: false,
            })
        });
        let title = wide("Fast Task Manager");
        let hwnd = CreateWindowExW(
            0, class.as_ptr(), title.as_ptr(), WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            CW_USEDEFAULT, CW_USEDEFAULT, 1100, 700, null_mut(), null_mut(), hinst, null(),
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
                app.refresh(hwnd);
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
                    app.sample = None;
                    SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
                } else {
                    if app.minimized {
                        app.minimized = false;
                        SetTimer(hwnd, TIMER_TICK, TICK_MS, None);
                        app.refresh(hwnd);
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
                app.refresh(hwnd);
                Some(0)
            }
            WM_MOUSEMOVE => {
                let (x, y) = ((lp & 0xFFFF) as i16 as f64, ((lp >> 16) & 0xFFFF) as i16 as f64);
                let hover = app.panes.iter().enumerate().find_map(|(p, pane)| {
                    pane.tiles.iter().position(|t| t.rect.contains(x, y)).map(|t| (p, t))
                });
                if hover != app.hover {
                    for (p, _) in app.hover.into_iter().chain(hover) {
                        let a = app.panes[p].area;
                        let r = RECT { left: a.x0 as i32, top: a.y0 as i32, right: a.x1 as i32, bottom: a.y1 as i32 };
                        InvalidateRect(hwnd, &r, 0);
                    }
                    app.hover = hover;
                }
                Some(0)
            }
            WM_KEYDOWN => {
                if wp == 0x74 {
                    app.refresh(hwnd); // F5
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
    /// Reads fresh data and redraws.
    fn refresh(&mut self, hwnd: HWND) {
        crash::trace("refresh: read processes");
        self.procs.read(&mut self.list);
        if !self.gpu_disabled {
            if let Some(g) = &mut self.gpu {
                crash::trace("refresh: gpu sample");
                self.sample = Some(g.sample());
            } else {
                // Leave a marker until the first GPU frame has been drawn: if
                // the GPU code kills the process, the next run skips it.
                crash::trace("refresh: Gpu::new");
                let _ = std::fs::write(guard_path(), b"");
                self.guard_armed = true;
                self.gpu = Some(Gpu::new());
                // The first reading is only a baseline; the real one follows.
                unsafe { SetTimer(hwnd, TIMER_FIRST, 700, None) };
            }
        }
        crash::trace("refresh: build");
        self.build();
        self.layout();
        unsafe { InvalidateRect(hwnd, null(), 0) };
    }

    fn build(&mut self) {
        let names = |f: &dyn Fn(&Proc) -> f64| -> HashMap<String, f64> {
            let mut m: HashMap<String, f64> = HashMap::new();
            for p in &self.list {
                let v = f(p);
                if v > 0.0 {
                    *m.entry(p.name.to_ascii_lowercase()).or_insert(0.0) += v;
                }
            }
            m
        };
        let ram = names(&|p| p.private as f64);
        let (util, mem) = match &self.sample {
            Some(s) => (
                names(&|p| s.util.get(&p.pid).copied().unwrap_or(0.0)),
                names(&|p| s.mem.get(&p.pid).copied().unwrap_or(0.0)),
            ),
            None => Default::default(),
        };
        for p in &mut self.panes {
            p.tiles.clear();
            p.summary.clear();
            p.note.clear();
        }

        // RAM
        let (total, avail) = sys::memory();
        let procs: f64 = ram.values().sum();
        let in_use = (total - avail.min(total)) as f64;
        let pane = &mut self.panes[0];
        pane.push_groups(ram);
        pane.push_special(Kind::System, "System, shared and cache", in_use - procs);
        pane.push_special(Kind::Free, "Available", avail as f64);
        pane.summary = format!("{} used of {}", bytes(in_use), bytes(total as f64));

        // GPU
        let note = if self.gpu_disabled {
            Some("GPU disabled: it crashed last time. Delete ftm-gpu-guard in %TEMP% to retry.")
        } else if self.sample.is_none() {
            Some("Sampling…")
        } else if !self.gpu.as_ref().is_some_and(|g| g.has_util() || g.has_mem()) {
            Some("No GPU counters available")
        } else {
            None
        };
        if let Some(n) = note {
            self.panes[1].note = n.into();
            self.panes[2].note = n.into();
            return;
        }
        let s = self.sample.as_ref().expect("checked above");
        // Busiest-engine figures can add up past 100.
        let busy: f64 = util.values().sum();
        let pane = &mut self.panes[1];
        let total = busy.max(100.0);
        pane.push_groups(util);
        pane.push_special(Kind::Free, "Idle", total - busy);
        pane.summary = format!("{} of {} busy", pct(busy), pct(total));

        let procs: f64 = mem.values().sum();
        let total = (s.total as f64).max(s.used).max(procs);
        let in_use = s.used.max(procs);
        let pane = &mut self.panes[2];
        pane.push_groups(mem);
        pane.push_special(Kind::System, "Other / system", s.used - procs);
        pane.push_special(Kind::Free, "Free", total - in_use);
        pane.summary = format!("{} of {} in use", bytes(in_use), bytes(total));
        if total <= 0.0 {
            pane.note = "No GPU memory counters available".into();
        }
    }

    /// RAM on the left, GPU % over GPU memory on the right.
    fn layout(&mut self) {
        let (w, h) = (self.size.0 as f64, self.size.1 as f64);
        let (mx, my) = (w / 2.0, h / 2.0);
        self.panes[0].area = TRect { x0: 0.0, y0: 0.0, x1: mx - GAP / 2.0, y1: h };
        self.panes[1].area = TRect { x0: mx + GAP / 2.0, y0: 0.0, x1: w, y1: my - GAP / 2.0 };
        self.panes[2].area = TRect { x0: mx + GAP / 2.0, y0: my + GAP / 2.0, x1: w, y1: h };
        for p in &mut self.panes {
            p.layout();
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
        // The GPU data has been sampled, built and drawn without incident.
        if self.guard_armed && self.sample.is_some() {
            self.guard_armed = false;
            let _ = std::fs::remove_file(guard_path());
        }
    }

    unsafe fn draw(&self, dc: HDC, w: i32, h: i32) {
        fill(dc, RECT { left: 0, top: 0, right: w, bottom: h }, rgb(24, 24, 27));
        for (pi, pane) in self.panes.iter().enumerate() {
            let a = pane.area;
            let head = RECT { left: a.x0 as i32, top: a.y0 as i32, right: a.x1 as i32, bottom: (a.y0 + HEADER) as i32 };
            fill(dc, head, rgb(38, 38, 43));
            SetTextColor(dc, rgb(240, 240, 240));
            text(dc, pane.title, RECT { left: head.left + 8, ..head }, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
            let hovered = self.hover.filter(|&(p, _)| p == pi).and_then(|(_, t)| pane.tiles.get(t));
            let info = match hovered {
                Some(t) => format!("{}: {}", t.label, (pane.fmt)(t.value)),
                None => pane.summary.clone(),
            };
            SetTextColor(dc, rgb(200, 200, 205));
            let info_rect = RECT { left: head.left + 90, right: head.right - 8, ..head };
            text(dc, &info, info_rect, DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX);

            if pane.tiles.is_empty() {
                SetTextColor(dc, rgb(160, 160, 165));
                let note = if pane.note.is_empty() { "Nothing to show" } else { &pane.note };
                let body = RECT { top: head.bottom, ..head };
                let body = RECT { bottom: a.y1 as i32, left: body.left + 8, right: body.right - 8, ..body };
                text(dc, note, body, DT_CENTER | DT_VCENTER | DT_WORDBREAK | DT_NOPREFIX);
                continue;
            }
            for (i, t) in pane.tiles.iter().enumerate() {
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
                fill(dc, r, if self.hover == Some((pi, i)) { lighten(color) } else { color });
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
                        text(dc, &(pane.fmt)(t.value), line2, DT_LEFT | DT_TOP | DT_SINGLELINE | DT_END_ELLIPSIS);
                    }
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
