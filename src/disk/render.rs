//! Cushion treemap of a `DiskTree`, rasterized off the UI thread.
//!
//! Layout is nested squarified rectangles; every rectangle adds a parabolic
//! "ridge" to a height field, and each file is shaded per pixel from that
//! surface (van Wijk & van de Wetering's cushion treemaps, as WinDirStat and
//! WizTree draw them). The result is one image uploaded as a texture, so a
//! frame at rest costs a single textured quad; the raster is redone only
//! when the size, zoom, highlight or tree changes.

use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::{self, JoinHandle};

use eframe::egui::{self, pos2, Color32, ColorImage, Pos2, Rect};

use super::tree::{DiskTree, EXT_DIR};
use crate::squarify::squarify;

/// Children smaller than this many pixels are not drawn individually; their
/// area shows as part of the folder.
const MIN_TILE_PX: f32 = 6.0;
/// Deeper than this, folders are drawn as one block.
const MAX_DEPTH: usize = 512;

// Shading parameters (WinDirStat's defaults).
const HEIGHT: f64 = 0.38;
const SCALE: f64 = 0.91;
const AMBIENT: f64 = 0.13;
const BRIGHTNESS: f64 = 0.88;
/// Palette colors are normalized to this average brightness.
const PALETTE_BRIGHTNESS: f64 = 0.6;
const LIGHT: [f64; 3] = [-1.0, -1.0, 10.0];

/// Folder area too small to subdivide, and space not taken by children.
const DIR_COLOR: Color32 = Color32::from_rgb(120, 120, 120);

/// Distinct colors for the extensions taking the most space, in order.
const PALETTE: [[u8; 3]; 18] = [
    [0, 0, 255],
    [255, 0, 0],
    [0, 255, 0],
    [0, 255, 255],
    [255, 0, 255],
    [255, 255, 0],
    [150, 150, 255],
    [255, 150, 150],
    [150, 255, 150],
    [150, 255, 255],
    [255, 150, 255],
    [255, 255, 150],
    [0, 0, 150],
    [150, 0, 0],
    [0, 150, 0],
    [0, 150, 150],
    [150, 0, 150],
    [150, 150, 0],
];

/// What a raster depends on. A new one is requested whenever this changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderKey {
    /// Node shown full-size (the zoom level).
    pub focus: u32,
    /// Image size in physical pixels.
    pub size: [usize; 2],
    /// Bumped whenever the tree changes (deletes).
    pub generation: u64,
    /// Show only this extension in color.
    pub highlight: Option<u16>,
}

/// A laid-out rectangle, in image pixels. Hits are stored in pre-order and
/// `end` is the index just past this node's subtree, so a lookup can skip
/// whole subtrees.
#[derive(Clone, Copy, Debug)]
pub struct Hit {
    pub rect: Rect,
    pub node: u32,
    pub end: u32,
}

pub struct Frame {
    pub key: RenderKey,
    pub image: ColorImage,
    pub hits: Vec<Hit>,
}

/// The deepest node under `p` (image pixels).
pub fn hit_test(hits: &[Hit], p: Pos2) -> Option<u32> {
    if !hits.first()?.rect.contains(p) {
        return None;
    }
    let mut i = 0usize;
    'descend: loop {
        let end = hits[i].end as usize;
        let mut j = i + 1;
        while j < end {
            if hits[j].rect.contains(p) {
                i = j;
                continue 'descend;
            }
            j = hits[j].end as usize;
        }
        return Some(hits[i].node);
    }
}

/// The rectangle of `node`, or of its nearest drawn ancestor; `None` if it
/// is outside the zoomed folder. Follows the node's path down the layout, so
/// it only looks at siblings along the way.
pub fn rect_of(hits: &[Hit], tree: &DiskTree, node: u32) -> Option<Rect> {
    let root = hits.first()?.node;
    let path: Vec<u32> = tree.ancestors(node).collect();
    let below = path.iter().position(|&a| a == root)?;
    let mut i = 0usize;
    for &want in path[..below].iter().rev() {
        let end = hits[i].end as usize;
        let mut j = i + 1;
        while j < end && hits[j].node != want {
            j = hits[j].end as usize;
        }
        if j >= end {
            break;
        }
        i = j;
    }
    Some(hits[i].rect)
}

/// One color per extension id: palette colors for the biggest extensions,
/// stable hashed colors for the rest.
pub fn ext_colors(tree: &DiskTree) -> Vec<Color32> {
    let mut order: Vec<usize> = (0..tree.exts.len()).collect();
    order.sort_by(|&a, &b| tree.exts[b].size.cmp(&tree.exts[a].size));
    let mut colors = vec![Color32::GRAY; tree.exts.len()];
    for (rank, &ext) in order.iter().enumerate() {
        colors[ext] = if rank < PALETTE.len() {
            normalize(PALETTE[rank])
        } else {
            hashed_color(&tree.exts[ext].name)
        };
    }
    colors
}

fn hashed_color(name: &str) -> Color32 {
    // FNV-1a, then a muted hue from the hash.
    let mut h: u32 = 0x811C_9DC5;
    for b in name.bytes() {
        h = (h ^ u32::from(b)).wrapping_mul(0x0100_0193);
    }
    let hue = (h % 360) as f32 / 360.0;
    let c = egui::ecolor::Hsva::new(hue, 0.45, 0.8, 1.0);
    let [r, g, b, _] = Color32::from(c).to_array();
    normalize([r, g, b])
}

/// Scales a color to the palette brightness, so shading looks even.
fn normalize([r, g, b]: [u8; 3]) -> Color32 {
    let sum = f64::from(r) + f64::from(g) + f64::from(b);
    if sum == 0.0 {
        return Color32::from_gray((PALETTE_BRIGHTNESS * 255.0) as u8);
    }
    let f = PALETTE_BRIGHTNESS * 3.0 * 255.0 / sum;
    let mut c = [f64::from(r) * f, f64::from(g) * f, f64::from(b) * f];
    // Spill what doesn't fit into the other channels.
    for _ in 0..2 {
        let over: f64 = c.iter().map(|&v| (v - 255.0).max(0.0)).sum();
        let room = c.iter().filter(|&&v| v < 255.0).count();
        if over <= 0.0 || room == 0 {
            break;
        }
        for v in &mut c {
            *v = if *v >= 255.0 { 255.0 } else { *v + over / room as f64 };
        }
    }
    Color32::from_rgb(c[0].min(255.0) as u8, c[1].min(255.0) as u8, c[2].min(255.0) as u8)
}

/// Lays out and shades the treemap for `key`.
pub fn render(tree: &DiskTree, key: &RenderKey, colors: &[Color32]) -> Frame {
    let [w, h] = key.size;
    let mut r = Raster {
        tree,
        colors,
        highlight: key.highlight,
        width: w,
        height: h,
        pixels: vec![DIR_COLOR; w * h],
        hits: Vec::new(),
        light: {
            let len = (LIGHT[0] * LIGHT[0] + LIGHT[1] * LIGHT[1] + LIGHT[2] * LIGHT[2]).sqrt();
            [LIGHT[0] / len, LIGHT[1] / len, LIGHT[2] / len]
        },
    };
    let bounds = Rect::from_min_max(pos2(0.0, 0.0), pos2(w as f32, h as f32));
    if w > 0 && h > 0 && (key.focus as usize) < tree.len() && !tree.node(key.focus).is_deleted() {
        r.visit(key.focus, bounds, [0.0; 4], HEIGHT, 0);
    }
    Frame {
        key: key.clone(),
        image: ColorImage {
            size: [w, h],
            pixels: r.pixels,
        },
        hits: r.hits,
    }
}

struct Raster<'a> {
    tree: &'a DiskTree,
    colors: &'a [Color32],
    highlight: Option<u16>,
    width: usize,
    height: usize,
    pixels: Vec<Color32>,
    hits: Vec<Hit>,
    light: [f64; 3],
}

impl Raster<'_> {
    fn visit(&mut self, node: u32, rect: Rect, surface: [f64; 4], height: f64, depth: usize) {
        let hit = self.hits.len();
        self.hits.push(Hit { rect, node, end: 0 });
        let n = self.tree.node(node);
        let surface = add_ridge(rect, surface, height);

        let area = f64::from(rect.width()) * f64::from(rect.height());
        if !n.is_dir() || n.size == 0 || depth >= MAX_DEPTH || rect.width() < 2.0 || rect.height() < 2.0 {
            let color = self.color_of(node);
            self.paint(rect, &surface, color);
        } else {
            // Children are sorted largest first: take them until they get
            // too small to see; the rest stays part of the folder's area.
            let scale = area / n.size as f64;
            let mut kids = Vec::new();
            let mut values = Vec::new();
            let mut shown = 0u64;
            for &c in self.tree.children(node) {
                let cn = self.tree.node(c);
                if cn.is_deleted() || cn.size == 0 {
                    continue;
                }
                if (cn.size as f64 * scale) < f64::from(MIN_TILE_PX) {
                    break;
                }
                kids.push(c);
                values.push(cn.size as f32);
                shown += cn.size;
            }
            let rest = n.size - shown;
            if rest > 0 {
                values.push(rest as f32);
            }
            let rects = squarify(&values, rect);
            if rest > 0 {
                self.paint(rects[kids.len()], &surface, DIR_COLOR);
            }
            for (&c, &r) in kids.iter().zip(&rects) {
                self.visit(c, r, surface, height * SCALE, depth + 1);
            }
        }
        self.hits[hit].end = self.hits.len() as u32;
    }

    fn color_of(&self, node: u32) -> Color32 {
        let n = self.tree.node(node);
        if n.ext == EXT_DIR {
            return DIR_COLOR;
        }
        let c = self.colors.get(usize::from(n.ext)).copied().unwrap_or(Color32::GRAY);
        match self.highlight {
            Some(e) if e != n.ext => {
                let [r, g, b, _] = c.to_array();
                let grey = ((u16::from(r) + u16::from(g) + u16::from(b)) / 3) as u8;
                Color32::from_gray(grey / 3 + 40)
            }
            _ => c,
        }
    }

    fn paint(&mut self, rect: Rect, s: &[f64; 4], color: Color32) {
        let clamp_x = |v: f32| (v.round().max(0.0) as usize).min(self.width);
        let clamp_y = |v: f32| (v.round().max(0.0) as usize).min(self.height);
        let (x0, x1) = (clamp_x(rect.min.x), clamp_x(rect.max.x));
        let (y0, y1) = (clamp_y(rect.min.y), clamp_y(rect.max.y));
        let [lx, ly, lz] = self.light;
        let gain = BRIGHTNESS / PALETTE_BRIGHTNESS;
        let [cr, cg, cb, _] = color.to_array().map(f64::from);
        for y in y0..y1 {
            let ny = -(2.0 * s[1] * (y as f64 + 0.5) + s[3]);
            let row = &mut self.pixels[y * self.width..(y + 1) * self.width];
            for (x, px) in row.iter_mut().enumerate().take(x1).skip(x0) {
                let nx = -(2.0 * s[0] * (x as f64 + 0.5) + s[2]);
                let cos = ((nx * lx + ny * ly + lz) / (nx * nx + ny * ny + 1.0).sqrt()).min(1.0);
                let light = ((1.0 - AMBIENT) * cos).max(0.0) + AMBIENT;
                let f = light * gain;
                *px = Color32::from_rgb(
                    (cr * f).min(255.0) as u8,
                    (cg * f).min(255.0) as u8,
                    (cb * f).min(255.0) as u8,
                );
            }
        }
    }
}

/// Adds the parabolic ridge of `rect` to the surface coefficients
/// `[x², y², x, y]`.
fn add_ridge(rect: Rect, mut s: [f64; 4], h: f64) -> [f64; 4] {
    let (w, hh) = (f64::from(rect.width()), f64::from(rect.height()));
    if w <= 0.0 || hh <= 0.0 {
        return s;
    }
    let h4 = 4.0 * h;
    let wf = h4 / w;
    s[2] += wf * f64::from(rect.max.x + rect.min.x);
    s[0] -= wf;
    let hf = h4 / hh;
    s[3] += hf * f64::from(rect.max.y + rect.min.y);
    s[1] -= hf;
    s
}

struct Job {
    tree: Arc<RwLock<DiskTree>>,
    key: RenderKey,
    colors: Arc<Vec<Color32>>,
}

#[derive(Default)]
struct Slot {
    job: Option<Job>,
    done: Option<Frame>,
    stop: bool,
}

/// Background rasterizer. Only the latest request matters: a request made
/// while one is running replaces any request still waiting.
pub struct Renderer {
    shared: Arc<(Mutex<Slot>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl Renderer {
    pub fn new(ctx: egui::Context) -> Self {
        let shared = Arc::new((Mutex::new(Slot::default()), Condvar::new()));
        let s = Arc::clone(&shared);
        let thread = thread::Builder::new()
            .name("treemap-render".into())
            .spawn(move || loop {
                let job = {
                    let (lock, cv) = &*s;
                    let mut slot = lock.lock().unwrap();
                    loop {
                        if slot.stop {
                            return;
                        }
                        if let Some(job) = slot.job.take() {
                            break job;
                        }
                        slot = cv.wait(slot).unwrap();
                    }
                };
                let frame = {
                    let tree = job.tree.read().unwrap_or_else(|e| e.into_inner());
                    render(&tree, &job.key, &job.colors)
                };
                s.0.lock().unwrap().done = Some(frame);
                ctx.request_repaint();
            })
            .expect("failed to spawn render thread");
        Self {
            shared,
            thread: Some(thread),
        }
    }

    pub fn request(&self, tree: Arc<RwLock<DiskTree>>, key: RenderKey, colors: Arc<Vec<Color32>>) {
        let (lock, cv) = &*self.shared;
        lock.lock().unwrap().job = Some(Job { tree, key, colors });
        cv.notify_one();
    }

    /// A finished frame, if one arrived since the last call.
    pub fn take(&self) -> Option<Frame> {
        self.shared.0.lock().unwrap().done.take()
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        let (lock, cv) = &*self.shared;
        lock.lock().unwrap().stop = true;
        cv.notify_one();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::tree::{ScanInfo, TreeBuilder};
    use std::path::PathBuf;

    fn tree() -> DiskTree {
        let mut b = TreeBuilder::new("R");
        let a = b.add(0, "a", true, 0, 0);
        b.add(a, "big.bin", false, 6000, 0);
        b.add(a, "mid.txt", false, 3000, 0);
        b.add(0, "c.log", false, 1000, 0);
        // Too small to get its own tile at 100x100.
        b.add(0, "tiny.txt", false, 1, 0);
        b.finish(PathBuf::from("R"), ScanInfo::default())
    }

    fn key(focus: u32) -> RenderKey {
        RenderKey { focus, size: [100, 100], generation: 0, highlight: None }
    }

    #[test]
    fn layout_covers_the_image_and_hits_find_files() {
        let t = tree();
        let colors = ext_colors(&t);
        let f = render(&t, &key(0), &colors);
        assert_eq!(f.image.pixels.len(), 100 * 100);
        assert_eq!(f.hits[0].node, 0);
        assert_eq!(f.hits[0].end as usize, f.hits.len());
        // Root, a, big, mid, c.log; tiny.txt is lumped into the folder area.
        assert_eq!(f.hits.len(), 5);
        let big = f.hits.iter().find(|h| t.name(h.node) == "big.bin").unwrap();
        assert!((big.rect.area() - 6000.0).abs() < 60.0);
        assert_eq!(hit_test(&f.hits, big.rect.center()), Some(big.node));
        assert_eq!(hit_test(&f.hits, pos2(500.0, 500.0)), None);
        assert_eq!(rect_of(&f.hits, &t, big.node), Some(big.rect));
        let tiny = *t.children(0).last().unwrap();
        assert_eq!(rect_of(&f.hits, &t, tiny), Some(f.hits[0].rect));
    }

    #[test]
    fn zoom_shows_only_the_focus() {
        let t = tree();
        let a = t.children(0)[0];
        let f = render(&t, &key(a), &ext_colors(&t));
        assert_eq!(f.hits[0].node, a);
        assert_eq!(f.hits.len(), 3);
        // Outside the zoomed folder: nothing to outline.
        let c_log = t.children(0)[1];
        assert_eq!(rect_of(&f.hits, &t, c_log), None);
    }

    #[test]
    fn cushions_are_lit_from_the_top_left() {
        let t = tree();
        let f = render(&t, &key(0), &ext_colors(&t));
        let big = f.hits.iter().find(|h| t.name(h.node) == "big.bin").unwrap().rect;
        let at = |x: f32, y: f32| f.image.pixels[y as usize * 100 + x as usize];
        let lum = |c: Color32| u32::from(c.r()) + u32::from(c.g()) + u32::from(c.b());
        let tl = at(big.min.x + 2.0, big.min.y + 2.0);
        let br = at(big.max.x - 2.0, big.max.y - 2.0);
        assert!(lum(tl) > lum(br));
    }

    #[test]
    fn normalized_colors_keep_hue_and_brightness() {
        let c = normalize([0, 0, 255]);
        assert!(c.b() >= c.r() && c.b() >= c.g());
        let avg = (u32::from(c.r()) + u32::from(c.g()) + u32::from(c.b())) as f64 / 3.0 / 255.0;
        assert!((avg - PALETTE_BRIGHTNESS).abs() < 0.02);
    }
}
