//! Squarified treemap layout (Bruls, Huizing & van Wijk, 2000).

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x0: f64,
    pub y0: f64,
    pub x1: f64,
    pub y1: f64,
}

impl Rect {
    pub fn w(&self) -> f64 {
        self.x1 - self.x0
    }
    pub fn h(&self) -> f64 {
        self.y1 - self.y0
    }
    pub fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.x0 && x < self.x1 && y >= self.y0 && y < self.y1
    }
}

/// One rectangle per value, in input order, tiling `bounds` with areas
/// proportional to the values. Callers pass values largest first; values
/// <= 0 get an empty rectangle.
pub fn squarify(values: &[f64], bounds: Rect) -> Vec<Rect> {
    let mut out = vec![Rect::default(); values.len()];
    let total: f64 = values.iter().filter(|&&v| v > 0.0).sum();
    if total <= 0.0 || bounds.w() <= 0.0 || bounds.h() <= 0.0 {
        return out;
    }
    let scale = bounds.w() * bounds.h() / total;
    let items: Vec<(usize, f64)> =
        values.iter().enumerate().filter(|(_, &v)| v > 0.0).map(|(i, &v)| (i, v * scale)).collect();

    let (mut x0, mut y0, x1, y1) = (bounds.x0, bounds.y0, bounds.x1, bounds.y1);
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
                out[i] = Rect { x0, y0: y, x1: x0 + thick, y1: y + len };
                y += len;
            }
            x0 += thick;
        } else {
            let thick = if last { h } else { (sum / w).min(h) };
            let mut x = x0;
            for (k, &(i, a)) in row.iter().enumerate() {
                let len = if k + 1 == row.len() { x1 - x } else { a / thick };
                out[i] = Rect { x0: x, y0, x1: x + len, y1: y0 + thick };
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiles_the_bounds_in_proportion() {
        let b = Rect { x0: 0.0, y0: 0.0, x1: 200.0, y1: 100.0 };
        let v = [50.0, 25.0, 15.0, 10.0, 0.0];
        let r = squarify(&v, b);
        let area: f64 = r.iter().map(|r| r.w() * r.h()).sum();
        assert!((area - 20000.0).abs() < 1e-6);
        assert!((r[0].w() * r[0].h() - 10000.0).abs() < 1e-6);
        assert_eq!(r[4].w() * r[4].h(), 0.0);
    }
}
