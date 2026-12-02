//! User settings, stored as `key=value` lines in
//! `%APPDATA%\FastTaskManager\settings.ini`.
//!
//! Hand-parsed to avoid pulling in serde. Unknown keys and bad values are
//! ignored, so an old or hand-edited file never stops the app from starting.

use std::fs;
use std::path::PathBuf;

use crate::pages::Page;

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub default_page: Page,
    pub always_on_top: bool,
    pub interval_ms: u64,
    pub show_treemap: bool,
    /// Optional GPU / Network columns on the Processes page.
    pub process_gpu: bool,
    pub process_network: bool,
    pub window_width: f32,
    pub window_height: f32,
    /// Comma-separated column ids of the Details page.
    pub details_columns: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            default_page: Page::Processes,
            always_on_top: false,
            interval_ms: 1000,
            show_treemap: true,
            process_gpu: false,
            process_network: false,
            window_width: 1200.0,
            window_height: 720.0,
            details_columns: crate::columns::to_ids(crate::columns::DEFAULT),
        }
    }
}

impl Settings {
    pub fn load() -> Self {
        path()
            .and_then(|p| fs::read_to_string(p).ok())
            .map(|text| Self::parse(&text))
            .unwrap_or_default()
    }

    /// Best effort: a settings file that can't be written is not worth an error.
    pub fn save(&self) {
        let Some(path) = path() else { return };
        if let Some(dir) = path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        let _ = fs::write(path, self.to_text());
    }

    fn parse(text: &str) -> Self {
        let mut s = Self::default();
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else { continue };
            let value = value.trim();
            match key.trim() {
                "default_page" => {
                    if let Some(page) = Page::from_id(value) {
                        s.default_page = page;
                    }
                }
                "always_on_top" => s.always_on_top = value == "1",
                "show_treemap" => s.show_treemap = value == "1",
                "process_gpu" => s.process_gpu = value == "1",
                "process_network" => s.process_network = value == "1",
                "interval_ms" => {
                    if let Ok(ms) = value.parse::<u64>() {
                        s.interval_ms = ms.clamp(100, 60_000);
                    }
                }
                "window_width" => {
                    if let Ok(w) = value.parse::<f32>() {
                        s.window_width = w.clamp(600.0, 10_000.0);
                    }
                }
                "details_columns" if !value.is_empty() => s.details_columns = value.to_owned(),
                "window_height" => {
                    if let Ok(h) = value.parse::<f32>() {
                        s.window_height = h.clamp(300.0, 10_000.0);
                    }
                }
                _ => {}
            }
        }
        s
    }

    fn to_text(&self) -> String {
        let flag = |b: bool| if b { "1" } else { "0" };
        format!(
            "default_page={}\nalways_on_top={}\ninterval_ms={}\nshow_treemap={}\nprocess_gpu={}\nprocess_network={}\nwindow_width={:.0}\nwindow_height={:.0}\ndetails_columns={}\n",
            self.default_page.id(),
            flag(self.always_on_top),
            self.interval_ms,
            flag(self.show_treemap),
            flag(self.process_gpu),
            flag(self.process_network),
            self.window_width,
            self.window_height,
            self.details_columns,
        )
    }
}

fn path() -> Option<PathBuf> {
    let appdata = std::env::var_os("APPDATA")?;
    Some(PathBuf::from(appdata).join("FastTaskManager").join("settings.ini"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        let s = Settings {
            default_page: Page::Disk,
            always_on_top: true,
            interval_ms: 2000,
            show_treemap: false,
            process_gpu: true,
            process_network: true,
            window_width: 1500.0,
            window_height: 900.0,
            details_columns: "name,pid,cpu".into(),
        };
        assert_eq!(Settings::parse(&s.to_text()), s);
    }

    #[test]
    fn ignores_garbage() {
        let s = Settings::parse("nonsense\ninterval_ms=abc\nfoo=bar\ndefault_page=nope\n");
        assert_eq!(s, Settings::default());
    }
}
