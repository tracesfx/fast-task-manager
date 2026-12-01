//! Squarified treemap layout, shared by the process treemap and the disk
//! usage treemap.

use eframe::egui::{pos2, Rect, Vec2};

/// Squarified treemap layout (Bruls, Huizing & van Wijk, 2000). Returns one
/// rectangle per value, in input order, tiling `bounds` with areas
/// proportional to the values. Items are placed in the order given (the
/// caller decides it); non-positive values get an empty rectangle.
pub fn squarify(values: &[f32], bounds: Rect) -> Vec<Rect> {
    let empty = Rect::from_center_size(bounds.center(), Vec2::ZERO);
    let mut out = vec![empty; values.len()];
    let total: f64 = values.iter().filter(|&&v| v > 0.0).map(|&v| f64::from(v)).sum();
    if total <= 0.0 || bounds.width() <= 0.0 || bounds.height() <= 0.0 {
        return out;
    }
    let scale = f64::from(bounds.width()) * f64::from(bounds.height()) / total;
    let items: Vec<(usize, f64)> = values
        .iter()
        .enumerate()
        .filter(|(_, &v)| v > 0.0)
        .map(|(i, &v)| (i, f64::from(v) * scale))
        .collect();

    let (mut x0, mut y0) = (f64::from(bounds.min.x), f64::from(bounds.min.y));
    let (x1, y1) = (f64::from(bounds.max.x), f64::from(bounds.max.y));
    let mut start = 0;
    while start < items.len() {
        let (w, h) = (x1 - x0, y1 - y0);
        let side = w.min(h);
        if side <= 1e-9 {
            break;
        }
        // Grow the row while that improves its worst aspect ratio.
        let first = items[start].1;
        let (mut sum, mut lo, mut hi) = (first, first, first);
        let mut worst = worst_ratio(sum, lo, hi, side);
        let mut end = start + 1;
        while end < items.len() {
            let a = items[end].1;
            let next = worst_ratio(sum + a, lo.min(a), hi.max(a), side);
            if next > worst {
                break;
            }
            (sum, lo, hi, worst) = (sum + a, lo.min(a), hi.max(a), next);
            end += 1;
        }

        // The row is a strip along the shorter side; the last row takes
        // whatever is left so rounding never leaves a gap.
        let row = &items[start..end];
        let last = end == items.len();
        if w >= h {
            let thick = if last { w } else { (sum / h).min(w) };
            let mut y = y0;
            for (k, &(i, a)) in row.iter().enumerate() {
                let len = if k + 1 == row.len() { y1 - y } else { a / thick };
                out[i] = rect(x0, y, x0 + thick, y + len);
                y += len;
            }
            x0 += thick;
        } else {
            let thick = if last { h } else { (sum / w).min(h) };
            let mut x = x0;
            for (k, &(i, a)) in row.iter().enumerate() {
                let len = if k + 1 == row.len() { x1 - x } else { a / thick };
                out[i] = rect(x, y0, x + len, y0 + thick);
                x += len;
            }
            y0 += thick;
        }
        start = end;
    }
    out
}

/// Worst aspect ratio of a row with the given total, smallest and largest
/// area, laid along a side of length `side`.
fn worst_ratio(sum: f64, lo: f64, hi: f64, side: f64) -> f64 {
    let (s2, w2) = (sum * sum, side * side);
    (w2 * hi / s2).max(s2 / (w2 * lo))
}

fn rect(x0: f64, y0: f64, x1: f64, y1: f64) -> Rect {
    Rect::from_min_max(pos2(x0 as f32, y0 as f32), pos2(x1 as f32, y1 as f32))
}
