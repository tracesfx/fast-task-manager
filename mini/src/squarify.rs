//! Squarified treemap layout (Bruls, Huizing & van Wijk, 2000).
//!
//! A dependency-free copy of `src/squarify.rs` from the main app; the only
//! change is a local `Rect` instead of egui's.

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

impl Rect {
    pub fn new(x0: f32, y0: f32, x1: f32, y1: f32) -> Self {
        Self { x0, y0, x1, y1 }
    }

    pub fn width(&self) -> f32 {
        (self.x1 - self.x0).max(0.0)
    }

    pub fn height(&self) -> f32 {
        (self.y1 - self.y0).max(0.0)
    }
}

/// One rectangle per value, in input order, tiling `bounds` with areas
/// proportional to the values. Non-positive values get an empty rectangle.
pub fn squarify(values: &[f64], bounds: Rect) -> Vec<Rect> {
    let empty = Rect::new(bounds.x0, bounds.y0, bounds.x0, bounds.y0);
    let mut out = vec![empty; values.len()];
    let total: f64 = values.iter().filter(|&&v| v > 0.0).sum();
    let (bw, bh) = (f64::from(bounds.width()), f64::from(bounds.height()));
    if total <= 0.0 || bw <= 0.0 || bh <= 0.0 {
        return out;
    }

    let scale = bw * bh / total;
    let items: Vec<(usize, f64)> = values
        .iter()
        .enumerate()
        .filter(|(_, &v)| v > 0.0)
        .map(|(i, &v)| (i, v * scale))
        .collect();

    let (mut x0, mut y0) = (f64::from(bounds.x0), f64::from(bounds.y0));
    let (x1, y1) = (f64::from(bounds.x1), f64::from(bounds.y1));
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

fn worst_ratio(sum: f64, lo: f64, hi: f64, side: f64) -> f64 {
    let (s2, w2) = (sum * sum, side * side);
    (w2 * hi / s2).max(s2 / (w2 * lo))
}

fn rect(x0: f64, y0: f64, x1: f64, y1: f64) -> Rect {
    Rect::new(x0 as f32, y0 as f32, x1 as f32, y1 as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area(r: Rect) -> f32 {
        r.width() * r.height()
    }

    #[test]
    fn tiles_the_whole_bounds() {
        let rects = squarify(&[5.0, 3.0, 2.0, 0.0], Rect::new(0.0, 0.0, 100.0, 80.0));
        let sum: f32 = rects.iter().map(|r| area(*r)).sum();
        assert!((sum - 8000.0).abs() < 1.0, "covered {sum}");
        assert_eq!(area(rects[3]), 0.0);
    }

    #[test]
    fn empty_input_is_empty() {
        assert!(squarify(&[], Rect::new(0.0, 0.0, 10.0, 10.0)).is_empty());
        let zero = squarify(&[0.0], Rect::new(0.0, 0.0, 10.0, 10.0));
        assert_eq!(area(zero[0]), 0.0);
    }
}
