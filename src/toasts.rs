//! Toast notifications in the bottom-right corner. Any page or worker thread
//! can post one through a cloneable `Notifier`.

use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use eframe::egui;

use crate::actions::Outcome;

const TOAST_INFO: Duration = Duration::from_secs(4);
const TOAST_ERROR: Duration = Duration::from_secs(8);

struct Toast {
    message: String,
    is_error: bool,
    expires: Instant,
}

/// Posts toasts from anywhere; wakes the UI so they show immediately.
#[derive(Clone)]
pub struct Notifier {
    tx: Sender<Outcome>,
    ctx: egui::Context,
}

impl Notifier {
    pub fn notify(&self, outcome: Outcome) {
        let _ = self.tx.send(outcome);
        self.ctx.request_repaint();
    }

    pub fn info(&self, message: impl Into<String>) {
        self.notify(Outcome {
            message: message.into(),
            is_error: false,
        });
    }

    pub fn error(&self, message: impl Into<String>) {
        self.notify(Outcome {
            message: message.into(),
            is_error: true,
        });
    }

    pub fn ctx(&self) -> &egui::Context {
        &self.ctx
    }
}

pub struct Toasts {
    list: Vec<Toast>,
    rx: Receiver<Outcome>,
    notifier: Notifier,
}

impl Toasts {
    pub fn new(ctx: &egui::Context) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            list: Vec::new(),
            rx,
            notifier: Notifier { tx, ctx: ctx.clone() },
        }
    }

    pub fn notifier(&self) -> Notifier {
        self.notifier.clone()
    }

    pub fn show(&mut self, ctx: &egui::Context) {
        while let Ok(outcome) = self.rx.try_recv() {
            let lifetime = if outcome.is_error { TOAST_ERROR } else { TOAST_INFO };
            self.list.push(Toast {
                message: outcome.message,
                is_error: outcome.is_error,
                expires: Instant::now() + lifetime,
            });
        }

        let now = Instant::now();
        self.list.retain(|t| t.expires > now);
        let Some(next_expiry) = self.list.iter().map(|t| t.expires).min() else {
            return;
        };

        let mut dismissed = None;
        egui::Area::new(egui::Id::new("toasts"))
            .anchor(egui::Align2::RIGHT_BOTTOM, [-12.0, -12.0])
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                for (i, toast) in self.list.iter().enumerate() {
                    let frame = egui::Frame::popup(ui.style()).show(ui, |ui| {
                        ui.set_max_width(420.0);
                        let color = if toast.is_error {
                            ui.visuals().error_fg_color
                        } else {
                            ui.visuals().text_color()
                        };
                        ui.label(egui::RichText::new(&toast.message).color(color));
                    });
                    let click = frame.response.interact(egui::Sense::click());
                    if click.on_hover_text("Click to dismiss").clicked() {
                        dismissed = Some(i);
                    }
                }
            });
        if let Some(i) = dismissed {
            self.list.remove(i);
        }

        // Wake up once to remove the next toast; no continuous repainting.
        ctx.request_repaint_after(next_expiry.saturating_duration_since(now));
    }
}
