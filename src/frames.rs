//! Repaint audit: with `FTM_FRAMES=<file>`, counts frames and why egui
//! repainted (`Context::repaint_causes`), and appends one line per 10 s:
//!
//! `t=30s page=processes frames=21 (2.1/s) causes: src\sampler.rs:123 x10; ...`
//!
//! Costs nothing when the variable isn't set. Use it to check the
//! "repaint only on demand" invariant (idle should be ~2 frames per snapshot).

use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui;

const PERIOD: Duration = Duration::from_secs(10);

pub struct FrameLog {
    path: PathBuf,
    started: Instant,
    period_start: Instant,
    frames: u32,
    causes: HashMap<String, u32>,
}

impl FrameLog {
    pub fn from_env() -> Option<Self> {
        let path = PathBuf::from(std::env::var_os("FTM_FRAMES")?);
        let now = Instant::now();
        Some(Self { path, started: now, period_start: now, frames: 0, causes: HashMap::new() })
    }

    /// Call once per frame.
    pub fn frame(&mut self, ctx: &egui::Context, page: &str) {
        self.frames += 1;
        for cause in ctx.repaint_causes() {
            *self.causes.entry(cause.to_string()).or_insert(0) += 1;
        }
        let elapsed = self.period_start.elapsed();
        if elapsed < PERIOD {
            return;
        }
        let mut causes: Vec<_> = self.causes.drain().collect();
        causes.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        let causes: Vec<String> = causes.iter().map(|(c, n)| format!("{c} x{n}")).collect();
        let line = format!(
            "t={:.0}s page={page} frames={} ({:.1}/s) causes: {}\n",
            self.started.elapsed().as_secs_f64(),
            self.frames,
            f64::from(self.frames) / elapsed.as_secs_f64(),
            causes.join("; ")
        );
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&self.path) {
            let _ = f.write_all(line.as_bytes());
        }
        self.frames = 0;
        self.period_start = Instant::now();
    }
}
