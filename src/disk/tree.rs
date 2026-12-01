//! Compact in-memory file tree produced by a disk scan.
//!
//! One `Vec<Node>` (48 bytes per file or folder) plus a single string pool for
//! names. Children are stored contiguously (CSR layout) and sorted by size,
//! largest first. Large vectors are allocated straight from the OS on
//! Windows, so dropping a tree really returns its memory.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

pub const NONE: u32 = u32::MAX;
/// Extension id of directories.
pub const EXT_DIR: u16 = u16::MAX;
/// Extension id of files without one.
pub const EXT_NONE: u16 = 0;
/// Longest extension (in chars) treated as one; longer suffixes are not
/// extensions in any useful sense (`archive.2024-01-01T10-00-00`).
const MAX_EXT_CHARS: usize = 16;
/// How many of the largest files a finished tree keeps a list of.
pub const LARGEST_FILES: usize = 1000;

const FLAG_DIR: u8 = 1;
const FLAG_DELETED: u8 = 2;

#[derive(Clone, Copy, Debug)]
pub struct Node {
    /// Logical size in bytes; for a folder, the total of everything below.
    pub size: u64,
    /// Space allocated on disk (size on disk).
    pub alloc: u64,
    pub parent: u32,
    name_off: u32,
    first_child: u32,
    child_count: u32,
    /// Files in the subtree (1 for a file).
    pub files: u32,
    /// Folders in the subtree, not counting the node itself.
    pub dirs: u32,
    name_len: u16,
    pub ext: u16,
    flags: u8,
}

impl Node {
    pub fn is_dir(&self) -> bool {
        self.flags & FLAG_DIR != 0
    }

    pub fn is_deleted(&self) -> bool {
        self.flags & FLAG_DELETED != 0
    }
}

#[derive(Clone, Debug, Default)]
pub struct ExtStat {
    /// Lowercase, without the dot; empty for files without an extension.
    pub name: String,
    pub size: u64,
    pub alloc: u64,
    pub count: u64,
}

#[derive(Clone, Debug, Default)]
pub struct ScanInfo {
    pub method: &'static str,
    pub elapsed: Duration,
    /// Folders that couldn't be read (directory walk only).
    pub errors: u64,
}

/// Collects nodes during a scan. Nodes can be added before their parent is
/// known (`NONE`) and linked later, as the MFT reader does.
pub struct TreeBuilder {
    nodes: Vec<Node>,
    names: String,
    ext_ids: HashMap<String, u16>,
    ext_names: Vec<String>,
    ext_buf: String,
}

impl TreeBuilder {
    /// Starts a tree whose root (index 0) is displayed as `root_name`.
    pub fn new(root_name: &str) -> Self {
        let mut b = Self {
            nodes: Vec::new(),
            names: String::new(),
            ext_ids: HashMap::new(),
            ext_names: vec![String::new()],
            ext_buf: String::new(),
        };
        b.add(NONE, root_name, true, 0, 0);
        b
    }

    pub fn with_capacity(root_name: &str, nodes: usize, name_bytes: usize) -> Self {
        let mut b = Self::new(root_name);
        b.nodes.reserve(nodes);
        b.names.reserve(name_bytes);
        b
    }

    /// Adds a node and returns its index.
    pub fn add(&mut self, parent: u32, name: &str, is_dir: bool, size: u64, alloc: u64) -> u32 {
        // Names are at most 255 UTF-16 units, so at most 765 UTF-8 bytes.
        let name = truncate_utf8(name, u16::MAX as usize);
        let ext = if is_dir { EXT_DIR } else { self.ext_id(name) };
        let index = self.nodes.len() as u32;
        self.nodes.push(Node {
            size: if is_dir { 0 } else { size },
            alloc: if is_dir { 0 } else { alloc },
            parent,
            name_off: self.names.len() as u32,
            first_child: 0,
            child_count: 0,
            files: u32::from(!is_dir),
            dirs: 0,
            name_len: name.len() as u16,
            ext,
            flags: if is_dir { FLAG_DIR } else { 0 },
        });
        self.names.push_str(name);
        index
    }

    pub fn set_parent(&mut self, node: u32, parent: u32) {
        self.nodes[node as usize].parent = parent;
    }

    fn ext_id(&mut self, name: &str) -> u16 {
        let Some(dot) = name.rfind('.') else { return EXT_NONE };
        let ext = &name[dot + 1..];
        if ext.is_empty() || ext.chars().count() > MAX_EXT_CHARS {
            return EXT_NONE;
        }
        self.ext_buf.clear();
        for c in ext.chars() {
            self.ext_buf.extend(c.to_lowercase());
        }
        if let Some(&id) = self.ext_ids.get(self.ext_buf.as_str()) {
            return id;
        }
        // Ids 0 and u16::MAX are reserved; past that, lump into "none".
        if self.ext_names.len() >= usize::from(EXT_DIR) {
            return EXT_NONE;
        }
        let id = self.ext_names.len() as u16;
        self.ext_names.push(self.ext_buf.clone());
        self.ext_ids.insert(self.ext_buf.clone(), id);
        id
    }

    /// Links children, totals folder sizes and computes the statistics.
    /// Nodes without a valid parent, or caught in a parent cycle, end up
    /// under the root so nothing is lost.
    pub fn finish(mut self, root_path: PathBuf, info: ScanInfo) -> DiskTree {
        let n = self.nodes.len();
        // Anything pointing outside the tree, at a file, or at itself goes
        // under the root.
        for i in 1..n {
            let p = self.nodes[i].parent;
            let valid = (p as usize) < n && p as usize != i && self.nodes[p as usize].is_dir();
            if !valid {
                self.nodes[i].parent = 0;
            }
        }
        self.nodes[0].parent = NONE;

        let mut children = link_children(&mut self.nodes);
        let mut visited = aggregate(&mut self.nodes, &children);
        if visited < n {
            // Parent cycles: nodes not reachable from the root. Hang them
            // directly off the root and do it again.
            let mut reach = vec![false; n];
            mark_reachable(&self.nodes, &children, &mut reach);
            for (i, node) in self.nodes.iter_mut().enumerate() {
                if !reach[i] {
                    node.parent = 0;
                }
            }
            for node in &mut self.nodes {
                if node.is_dir() {
                    node.size = 0;
                    node.alloc = 0;
                    node.files = 0;
                    node.dirs = 0;
                }
            }
            children = link_children(&mut self.nodes);
            visited = aggregate(&mut self.nodes, &children);
            debug_assert_eq!(visited, n);
        }

        let mut tree = DiskTree {
            nodes: self.nodes,
            children,
            names: self.names,
            root_path,
            exts: Vec::new(),
            largest: Vec::new(),
            info,
        };
        for i in 0..n as u32 {
            tree.sort_children(i);
        }
        tree.exts = self.ext_names.into_iter().map(|name| ExtStat { name, ..Default::default() }).collect();
        for node in &tree.nodes {
            if !node.is_dir() {
                let e = &mut tree.exts[usize::from(node.ext)];
                e.size += node.size;
                e.alloc += node.alloc;
                e.count += 1;
            }
        }
        tree.largest = largest_files(&tree.nodes, LARGEST_FILES);
        tree
    }
}

/// Fills `first_child`/`child_count` and returns the CSR child array.
fn link_children(nodes: &mut [Node]) -> Vec<u32> {
    let mut counts = vec![0u32; nodes.len()];
    for n in &nodes[1..] {
        counts[n.parent as usize] += 1;
    }
    for (node, count) in nodes.iter_mut().zip(counts) {
        node.child_count = count;
    }
    let mut offset = 0u32;
    for node in nodes.iter_mut() {
        node.first_child = offset;
        offset += node.child_count;
    }
    let mut fill: Vec<u32> = nodes.iter().map(|n| n.first_child).collect();
    let mut children = vec![0u32; offset as usize];
    for (i, node) in nodes.iter().enumerate().skip(1) {
        let p = node.parent as usize;
        children[fill[p] as usize] = i as u32;
        fill[p] += 1;
    }
    children
}

/// Post-order walk from the root adding each node into its parent. Returns
/// how many nodes were reached.
fn aggregate(nodes: &mut [Node], children: &[u32]) -> usize {
    let mut visited = 0;
    // (node, index of the next child to descend into)
    let mut stack: Vec<(u32, u32)> = vec![(0, 0)];
    while let Some(&mut (node, ref mut next)) = stack.last_mut() {
        let n = nodes[node as usize];
        if *next < n.child_count {
            let child = children[(n.first_child + *next) as usize];
            *next += 1;
            stack.push((child, 0));
            continue;
        }
        stack.pop();
        visited += 1;
        if n.parent != NONE {
            let p = &mut nodes[n.parent as usize];
            p.size += n.size;
            p.alloc += n.alloc;
            p.files += n.files;
            p.dirs += n.dirs + u32::from(n.is_dir());
        }
    }
    visited
}

fn mark_reachable(nodes: &[Node], children: &[u32], reach: &mut [bool]) {
    let mut stack = vec![0u32];
    while let Some(i) = stack.pop() {
        if std::mem::replace(&mut reach[i as usize], true) {
            continue;
        }
        let n = &nodes[i as usize];
        stack.extend_from_slice(&children[n.first_child as usize..(n.first_child + n.child_count) as usize]);
    }
}

fn largest_files(nodes: &[Node], keep: usize) -> Vec<u32> {
    let mut files: Vec<u32> = (0..nodes.len() as u32)
        .filter(|&i| !nodes[i as usize].is_dir())
        .collect();
    let by_size = |a: &u32, b: &u32| nodes[*b as usize].size.cmp(&nodes[*a as usize].size);
    if files.len() > keep {
        files.select_nth_unstable_by(keep, by_size);
        files.truncate(keep);
    }
    files.sort_by(by_size);
    files.shrink_to_fit();
    files
}

fn truncate_utf8(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// A finished scan. Index 0 is the root.
pub struct DiskTree {
    nodes: Vec<Node>,
    children: Vec<u32>,
    names: String,
    pub root_path: PathBuf,
    /// Indexed by extension id (`Node::ext`); entry 0 is "no extension".
    pub exts: Vec<ExtStat>,
    /// The largest files, biggest first (deleted ones are skipped by readers).
    pub largest: Vec<u32>,
    pub info: ScanInfo,
}

impl DiskTree {
    pub const ROOT: u32 = 0;

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn node(&self, i: u32) -> &Node {
        &self.nodes[i as usize]
    }

    pub fn name(&self, i: u32) -> &str {
        let n = &self.nodes[i as usize];
        &self.names[n.name_off as usize..n.name_off as usize + usize::from(n.name_len)]
    }

    /// Children, largest first. May include deleted nodes; check `is_deleted`.
    pub fn children(&self, i: u32) -> &[u32] {
        let n = &self.nodes[i as usize];
        &self.children[n.first_child as usize..(n.first_child + n.child_count) as usize]
    }

    /// `i` and its ancestors up to the root, starting with `i`.
    pub fn ancestors(&self, i: u32) -> impl Iterator<Item = u32> + '_ {
        std::iter::successors(Some(i), |&n| {
            let p = self.nodes[n as usize].parent;
            (p != NONE).then_some(p)
        })
    }

    pub fn is_ancestor(&self, ancestor: u32, i: u32) -> bool {
        self.ancestors(i).any(|a| a == ancestor)
    }

    pub fn path(&self, i: u32) -> PathBuf {
        let mut parts: Vec<&str> = self.ancestors(i).map(|a| self.name(a)).collect();
        parts.pop(); // the root's name is a display name; use root_path
        let mut path = self.root_path.clone();
        for part in parts.iter().rev() {
            path.push(part);
        }
        path
    }

    /// Finds the node at `path` (as produced by `path`), if it is in the tree.
    pub fn find(&self, path: &std::path::Path) -> Option<u32> {
        let rest = path.strip_prefix(&self.root_path).ok()?;
        let mut node = Self::ROOT;
        for part in rest.components() {
            let part = part.as_os_str().to_str()?;
            node = *self
                .children(node)
                .iter()
                .find(|&&c| !self.node(c).is_deleted() && self.name(c).eq_ignore_ascii_case(part))?;
        }
        Some(node)
    }

    /// Removes `i` (after it was deleted from disk): subtracts it from its
    /// ancestors and the statistics. The node stays in the arrays, flagged.
    pub fn remove(&mut self, i: u32) {
        if i == Self::ROOT || self.nodes[i as usize].is_deleted() {
            return;
        }
        // Statistics for every file below.
        let mut stack = vec![i];
        while let Some(j) = stack.pop() {
            let n = self.nodes[j as usize];
            if n.is_deleted() {
                continue;
            }
            self.nodes[j as usize].flags |= FLAG_DELETED;
            if n.is_dir() {
                stack.extend_from_slice(self.children(j));
            } else {
                let e = &mut self.exts[usize::from(n.ext)];
                e.size -= n.size;
                e.alloc -= n.alloc;
                e.count -= 1;
            }
        }
        let n = self.nodes[i as usize];
        let mut p = n.parent;
        while p != NONE {
            let a = &mut self.nodes[p as usize];
            a.size -= n.size;
            a.alloc -= n.alloc;
            a.files -= n.files;
            a.dirs -= n.dirs + u32::from(n.is_dir());
            p = a.parent;
        }
        // Sizes along the path changed: restore the largest-first order.
        let ancestors: Vec<u32> = self.ancestors(n.parent).collect();
        for a in ancestors {
            self.sort_children(a);
        }
    }

    fn sort_children(&mut self, i: u32) {
        let n = self.nodes[i as usize];
        let range = n.first_child as usize..(n.first_child + n.child_count) as usize;
        let nodes = &self.nodes;
        self.children[range].sort_by(|&a, &b| {
            let (a, b) = (&nodes[a as usize], &nodes[b as usize]);
            b.size.cmp(&a.size).then(b.is_dir().cmp(&a.is_dir()))
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> DiskTree {
        // root/
        //   a/ (x.txt 100, y.TXT 50, b/ (z.bin 400))
        //   c.log 10
        let mut b = TreeBuilder::new("C:\\");
        let a = b.add(0, "a", true, 0, 0);
        b.add(a, "x.txt", false, 100, 4096);
        b.add(a, "y.TXT", false, 50, 4096);
        let sub = b.add(a, "b", true, 0, 0);
        b.add(sub, "z.bin", false, 400, 4096);
        b.add(0, "c.log", false, 10, 0);
        b.finish(PathBuf::from("C:\\"), ScanInfo::default())
    }

    #[test]
    fn totals_and_counts() {
        let t = sample();
        let root = t.node(0);
        assert_eq!(root.size, 560);
        assert_eq!(root.alloc, 3 * 4096);
        assert_eq!(root.files, 4);
        assert_eq!(root.dirs, 2);
        let a = t.children(0)[0];
        assert_eq!(t.name(a), "a");
        assert_eq!(t.node(a).size, 550);
        assert_eq!(t.node(a).dirs, 1);
    }

    #[test]
    fn children_sorted_largest_first() {
        let t = sample();
        let a = t.children(0)[0];
        let names: Vec<&str> = t.children(a).iter().map(|&c| t.name(c)).collect();
        assert_eq!(names, ["b", "x.txt", "y.TXT"]);
    }

    #[test]
    fn extensions_are_case_insensitive() {
        let t = sample();
        let txt = t.exts.iter().find(|e| e.name == "txt").unwrap();
        assert_eq!((txt.size, txt.count), (150, 2));
        let largest: Vec<&str> = t.largest.iter().map(|&i| t.name(i)).collect();
        assert_eq!(largest, ["z.bin", "x.txt", "y.TXT", "c.log"]);
    }

    #[test]
    fn paths_round_trip() {
        let t = sample();
        let z = t.largest[0];
        let path = t.path(z);
        assert_eq!(path, PathBuf::from("C:\\").join("a").join("b").join("z.bin"));
        assert_eq!(t.find(&path), Some(z));
        assert_eq!(t.ancestors(z).count(), 4);
    }

    #[test]
    fn remove_updates_ancestors_and_stats() {
        let mut t = sample();
        let a = t.children(0)[0];
        let sub = t.children(a)[0];
        t.remove(sub);
        assert_eq!(t.node(0).size, 160);
        assert_eq!(t.node(a).size, 150);
        assert_eq!(t.node(a).dirs, 0);
        assert_eq!(t.node(0).files, 3);
        let bin = t.exts.iter().find(|e| e.name == "bin").unwrap();
        assert_eq!(bin.count, 0);
        assert!(t.node(t.largest[0]).is_deleted());
        // Removing twice is a no-op.
        t.remove(sub);
        assert_eq!(t.node(0).size, 160);
    }

    #[test]
    fn orphans_and_cycles_end_up_under_root() {
        let mut b = TreeBuilder::new("R");
        let d1 = b.add(NONE, "d1", true, 0, 0);
        let d2 = b.add(NONE, "d2", true, 0, 0);
        b.set_parent(d1, d2);
        b.set_parent(d2, d1); // cycle
        b.add(d1, "f", false, 7, 0);
        b.add(12345, "orphan", false, 3, 0);
        let t = b.finish(PathBuf::from("R"), ScanInfo::default());
        assert_eq!(t.node(0).size, 10);
        assert_eq!(t.node(0).files, 2);
        assert!(t.children(0).len() >= 2);
    }

    #[test]
    fn extension_rules() {
        let mut b = TreeBuilder::new("R");
        let none = b.add(0, "Makefile", false, 1, 0);
        let dotfile = b.add(0, ".gitignore", false, 1, 0);
        let long = b.add(0, "x.thisisaverylongsuffix", false, 1, 0);
        let trailing = b.add(0, "x.", false, 1, 0);
        let t = b.finish(PathBuf::from("R"), ScanInfo::default());
        assert_eq!(t.node(none).ext, EXT_NONE);
        assert_eq!(t.exts[usize::from(t.node(dotfile).ext)].name, "gitignore");
        assert_eq!(t.node(long).ext, EXT_NONE);
        assert_eq!(t.node(trailing).ext, EXT_NONE);
    }
}
