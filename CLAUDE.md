# Fast Task Manager (barebones)

Windows-only. One window with three treemaps: RAM, GPU %, GPU memory, each
including the unused space (Available / Idle / Free). Raw Win32 + GDI, only
dependency `windows-sys`; no GUI framework, no threads.

- `src/main.rs` window, tabs (click, keys 1/2/3, Tab, F5), tile building, GDI drawing.
- `src/sys.rs` `NtQuerySystemInformation` process list (private working set),
  `GlobalMemoryStatusEx`, PDH `GPU Engine` / `GPU Process Memory` /
  `GPU Adapter Memory` counters, D3DKMT adapter memory sizes.
- `src/treemap.rs` squarified layout (pure, testable on Linux).

Resource rules: sample every 2 s from a window timer; repaint only after a
sample, a resize, or a hover change; the PDH query exists only while a GPU tab
is showing; minimized = timers killed, PDH closed, working set trimmed.

Checks: `cargo clippy --all-targets`, `cargo test` (CI, windows-latest). From
Linux: `cargo clippy --target x86_64-pc-windows-gnu --all-targets`.
The previous full-featured app is on `main`.
