# Fast Task Manager

Windows-only task manager in Rust (eframe/egui 0.31, sysinfo 0.34, windows-sys 0.59).
Goals: idle under ~1% CPU and ~50 MB RAM; the UI never blocks on polling.

## Build & environment gotchas

- `cargo` is in `%USERPROFILE%\.cargo\bin` but **not on the shell PATH**. Prefix commands:
  `$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"; cargo build`
- **Smart App Control is on** (`HKLM:\SYSTEM\CurrentControlSet\Control\CI\Policy` →
  `VerifiedAndReputablePolicyState = 1`). It intermittently blocks freshly compiled
  unsigned executables with `os error 4551` (build scripts in `--release`, test
  binaries, sometimes the app). Do **not** disable it (Windows can't turn it back on
  without a reset); report the block instead. The debug build has generally been allowed to run.
- Release profile: `lto = "fat"`, `opt-level = 3`, `codegen-units = 1`, `panic = "abort"`, `strip = true`.
  Release builds hide the console (`windows_subsystem = "windows"`).
- sysinfo is built with `default-features = false, features = ["system"]` (no rayon pool).
  0.34 is the minimum: `Process::accumulated_cpu_time` doesn't exist in 0.33. It is only
  the `--sysinfo` A/B fallback now; drop it once the native backend has proven itself.
- Checks: `cargo clippy --all-targets` (currently clean), `cargo test` (unit tests next to
  the code; `disk::tests` scans real folders, and `mft_scan_finds_fresh_files` reads the
  whole C: MFT when elevated, else skips). `.github/workflows/ci.yml` runs both on
  `windows-latest` (clippy with `-D warnings`; the runner is elevated, so the MFT test
  runs and prints its timing), since Smart App Control often blocks the test binary locally.
- From Linux, `cargo clippy --target x86_64-pc-windows-gnu --all-targets` type-checks the
  Windows code. `src/disk/{tree,ntfs,render}.rs`, `src/squarify.rs` and `src/format.rs`
  have no Win32 calls, so their tests can run on Linux via a scratch crate that
  `#[path]`-includes them.
- Measuring: `fast-task-manager.exe --bench 60 [--bench-scan C:\] [--bench-out f.md]`
  runs the sampler + view builds headless and reports own CPU (% of one core) and
  memory as a Markdown table (no history is recorded: `FTM_NO_HISTORY`). The CI `bench`
  job runs it on a release build and puts the table in the job summary.
  `FTM_FRAMES=<file>` makes the GUI append frames/s and egui's repaint causes every
  10 s (`src/frames.rs`) — use it to check the repaint invariant. `FTM_NO_HISTORY=1`
  also keeps GUI measurement runs out of App history.
- Formatting: the code is not rustfmt-clean and CI doesn't check it; don't reformat
  whole files.

## Architecture (data flows top to bottom)

Pages: `src/app.rs` is the shell (menu bar, page tabs, Run new task dialog, toasts,
settings). Each page in `src/pages/` draws its own panels below the nav bar. Only the
visible page does work: switching pages sends the sampler a new `Demand`, and pages
free their data on hide. See `PLAN.md` for the phased roadmap.

- `src/source/` — `ProcessSource` trait. Backends report **raw cumulative counters**
  (CPU time, total bytes read/written), not rates, into a reused `RawSample` buffer,
  plus `ProcCounters` used as-is (threads, handles, session, pools, private working
  set, page faults, I/O op counts, suspended). Exception: system CPU % / per-core %
  come pre-computed. `NtSource` (default): one `NtQuerySystemInformation
  (SystemProcessInformation)` call per sample with its own full x64 struct layout
  (const-asserted offsets); name + exe path cached per (PID, start time), so the only
  per-process query is `QueryFullProcessImageNameW` once per process lifetime. CPU from
  `SystemProcessorPerformanceInformation` deltas (current processor group only, so ≤64
  cores), memory from `GlobalMemoryStatusEx` + `GetPerformanceInfo`. `SysinfoSource`:
  `--sysinfo` flag, leaves `ProcCounters` zeroed. `extras.rs`: `ExtrasCache` of
  `ProcExtras` (command line, user, description/company, platform, elevated, UAC
  virtualization, DEP), fetched once per process, ≤30 ms per sample, only while
  `Demand::extras` (the Details page sets it while a `Source::Extras` column is
  visible), cleared when off. `net_trace.rs`: per-process network bytes from a
  private real-time ETW session ("Microsoft-Windows-Kernel-Network", TCP/UDP send and
  receive event ids, PID + size from the payload) on a temporary consumer thread;
  exists only while `Demand::net` (a network column visible **and** elevated). Session
  name `FastTaskManager-Network-<pid>`; at startup (elevated) `stop_stale` stops our
  sessions whose process is gone (`QueryAllTracesW`).
- `src/perf/` — Performance page data. `PerfCollector` (owned by the sampler) turns each
  sample into `PerfData` (60-point `Series` per graph): CPU total/per-core, memory,
  `disks.rs` (`IOCTL_DISK_PERFORMANCE` on `\\.\PhysicalDriveN` opened with no access,
  so no admin; model/bus/SSD via `IOCTL_STORAGE_QUERY_PROPERTY`; letters via
  `IOCTL_STORAGE_GET_DEVICE_NUMBER`), `network.rs` (hardware adapters with a connector,
  not filters; `GetIfEntry2` per sample, `GetIfTable2` + `GetAdaptersAddresses` every
  30 samples), `gpu.rs` (PDH `GPU Engine` / `GPU Adapter Memory` wildcard counters,
  names and sizes via D3DKMT; only exists while the page or a GPU column is visible;
  with `Demand::gpu` it also gives each process its busiest engine's utilization and
  "GPU Process Memory" dedicated/shared bytes, whose counters are added to the PDH query
  only while wanted), `info.rs`
  (static CPU/memory facts: registry, `GetLogicalProcessorInformationEx`, SMBIOS type
  17; gathered once by the page on a thread). Pure parsers (`rates`,
  `parse_engine`, `parse_processor_info`, `parse_smbios_memory`) have unit tests.
- `src/sampler.rs` — background thread. Computes per-process CPU % (normalized to
  logical cores: `Δcpu / (Δwall × cores) × 100`) and disk B/s from deltas, keyed by
  (PID, start_time) so a reused PID never produces a bogus delta. Publishes
  `Arc<Snapshot>` behind a `Mutex` (lock held only for the swap). Control channel:
  `SetInterval`, `SetDemand`, `RefreshNow` (via cloneable `Refresher`), `Stop`.
  `ProcessInfo::gpu` / `net` are `Some` only while `Demand::gpu` / `Demand::net`; the
  network rate is the bytes the trace counted since the previous sample, and a failed
  trace start is reported as `Snapshot::net_trace = Failed(code)` and not retried until
  the demand goes away. It
  samples every interval regardless of page (system counters feed the Performance
  history); the process list is read only while `Demand` wants it (otherwise the last
  list is carried forward via `Arc`), and the UI is notified only when `Demand::any()`.
  When processes become wanted again it resets its deltas, takes an unpublished
  priming sample, and publishes 250 ms later. While processes are wanted it also
  classifies each one (`ProcKind`: App if `app_windows::app_pids()` finds a visible
  unowned titled uncloaked top-level window, Windows if under `%SystemRoot%` or a
  kernel pseudo-process, else Background) and attaches its services and a
  "Service Host: X" label for svchost. Services (`Demand::services`) are re-listed every
  5th sample, every sample on the Services page (`services_live`).
- `src/model.rs` — immutable `Snapshot`, `ProcessInfo` (+ `ProcCounters`,
  `Option<Arc<ProcExtras>>`), `SystemTotals` (+ commit, cache, pools, handles, threads).
- `src/view.rs` — snapshot → table rows. PID 0 (System Idle Process) is in the snapshot
  but never in this view or the treemap (its CPU is idle time). Modes: Apps (grouped by lowercase exe path,
  falling back to `name:<name>`; each service host is its own `svc:<pid>:<start>` group;
  groups sorted into `RowKind::Section` headings Apps / Background / Windows first),
  Tree (parent/child), Processes (flat). Names shown are `display_name()` (the service
  host label when there is one). Filtering,
  sorting, and `ViewState` (persists across snapshots).
- `src/actions.rs` — end process/group/tree, set priority, set affinity, suspend/resume
  (`NtSuspendProcess`/`NtResumeProcess` via `GetProcAddress`; refuses itself and critical
  processes), full-memory dump to `%TEMP%\<name>.DMP`, Properties (`SHObjectProperties`),
  search online (Bing), open file location (`explorer /select,"..."` via `raw_arg`). Each request runs on its own thread and
  returns an `Outcome` shown as a toast.
- `src/treemap.rs` — live treemap (resizable panel above the table, toggle in the
  controls row). Own squarified layout over app groups (`ViewState::app_groups`,
  filter-aware, any mode); size/color metric selectable (Memory/CPU/Disk I/O); color
  is a fixed log scale (not relative to the max). Tiles below `MIN_TILE_AREA` px² go
  into "Other" (with hysteresis). Layout order is stable: previous order, and a tile
  only overtakes its predecessor when `REORDER_RATIO`× bigger. Double-click a group
  drills into its processes (breadcrumb / Backspace / mouse-back to return). Clicking
  a tile selects the `RowId` and scrolls the table to it.
- `src/pages/performance.rs` — Performance page: device rail with sparklines (CPU,
  Memory, Disk N, adapters, GPU N), graphs drawn as egui meshes/lines (newest at the
  right, `HISTORY` slots), CPU overall / per-logical-processor toggle, details grids.
  Demands processes (compressed memory = "Memory Compression" working set) and
  `performance` (current clock via `CallNtPowerInformation`, GPU counters).
- `src/pages/processes.rs` — Processes page: totals panel (incl. committed memory,
  threads, handles), mode buttons + filter, treemap, table (row tooltip with the
  process's counters; "Suspended" marker), context menus. Optional GPU % and Network
  columns (header right-click; saved as `process_gpu` / `process_network`; group rows
  sum them). Network headers here and on Details show "Admin required" (click to
  relaunch elevated) when not elevated, or ⚠ with the error if the trace failed.
- `src/columns.rs` — Details page column registry: id (settings), label, width, numeric,
  `source` (`Basic` / `Extras` / `Gpu` / `Net`, which drives `Demand`); `text` and a
  quantized `key` per column (`Key::Num` / lowercase `Key::Text`). Network rates show as
  bits/s (`format::bits` / `bits_key`).
- `src/pages/details.rs` — Details page: flat table of the registry's columns (choice
  saved as `details_columns`), sort on any column with previous-rank tie-break, filter,
  context menu (end task/tree, suspend/resume, priority, affinity dialog, dump, open
  location, search, Properties, go to services). Selection by `ProcKey`.
- `src/services.rs` + `src/pages/services.rs` — service list (from the snapshot),
  descriptions and svchost groups loaded once on a thread, start/stop/restart on a
  thread (restart waits ≤30 s for the stop), Open Services, go to details. Pages ask for
  cross-page jumps with `pages::Nav`, followed by the shell.
- `src/disk/` — WizTree-style disk usage. `tree.rs`: `DiskTree` arena (48-byte `Node`,
  one name pool, CSR children sorted largest first, extension stats, top-1000 files;
  `remove` subtracts a deleted node up its ancestors). `mft.rs` + `ntfs.rs`: raw MFT
  read of a whole NTFS drive (admin only): reader thread streams 4 MB chunks, parser
  applies fixups and folds extension records into their base record, then links by
  parent record + sequence number. `walk.rs`: fallback/any-folder scan, ≤8 threads,
  `GetFileInformationByHandleEx(FileFullDirectoryInfo)`, never follows reparse points.
  `render.rs`: nested squarified layout + per-pixel cushion shading into one
  `ColorImage` on a worker thread (latest request wins); `Hit`s in pre-order with
  subtree `end` for hit-testing. `ScanJob` (mod.rs) runs a scan with atomic progress
  and cancel; MFT failure falls back to the walk.
- `src/pages/disk.rs` — Disk usage page: drive bar, folder path/browse, folder tree,
  largest files, file types (click to highlight), treemap with breadcrumb/zoom, context
  menu (open, Explorer, copy path, delete to Recycle Bin / permanently with a confirm
  dialog). The tree is `Arc<RwLock<DiskTree>>` (render worker reads, delete writes).
- `src/shell.rs` — elevation check/relaunch (`runas`), Run new task, `SHFileOperationW`
  delete, folder picker. Call from worker threads (they can block on UAC/dialogs).
- `src/settings.rs` — `%APPDATA%\FastTaskManager\settings.ini`, hand-parsed `key=value`.
- `src/registry.rs` — 64-bit-view registry helpers (list values, DWORD/string, write binary,
  Windows build number).
- `src/startup.rs` + `src/pages/startup.rs` — Startup apps: HKCU/HKLM `Run` (+ HKLM
  WOW6432Node → `Run32`) and both Startup folders; enabled state from
  `Explorer\StartupApproved\{Run,Run32,StartupFolder}` (odd first byte = disabled;
  writes 02… or 03 + FILETIME like Task Manager); .lnk targets from LinkInfo; publisher
  and friendlier name from the version resource; Last BIOS time = `FwPOSTTime`. Listed on
  a thread on show and after a toggle, freed on hide. HKLM entries need admin. Startup
  impact shows "Not measured".
- `src/users.rs` + `src/pages/users.rs` — Users: `WTSEnumerateSessionsW` sessions with a
  user name, listed by the sampler every 5th sample while `Demand::users`; the page sums
  each session's CPU / private working set / disk / network from the snapshot by
  `session_id`, expands to its processes; disconnect, sign off (confirmed), send message
  (`WTSSendMessageW`, doesn't wait), all on threads.
- `src/app_history.rs` + `src/pages/app_history.rs` — App history (own tracking): the
  sampler feeds every process sample in (per-PID baseline independent of the rate
  deltas; a first-seen process counts in full only if it started after the previous
  observation), plus traced network bytes. Keyed like the Apps view (lowercase exe path
  or `name:`). Saved to `%APPDATA%\FastTaskManager\app_history.tsv` at most every 5 min and
  when the sampler stops; published as `Snapshot::app_history` only while
  `Demand::app_history`. Delete usage history → `SamplerHandle::clear_app_history`.
  Processes that live entirely while no page samples processes are missed.
- Efficiency mode: `Request::Efficiency` sets EcoQoS (`ProcessPowerThrottling`
  execution speed) + Idle priority, or system-managed QoS + Normal. The sampler reads
  `ProcessInfo::efficiency` (`source::eco_qos`) only for processes at Idle base priority.
  Shown in Status (Details), a 🍃 after the name (Processes), context menu toggles on both;
  the label notes that Windows 10 only gets the priority part.
- `src/bench.rs` — `--bench` (see Build & environment). `src/frames.rs` — `FTM_FRAMES` audit.
- `src/toasts.rs` — toast list + cloneable `Notifier` any thread can post through.
- `src/squarify.rs` — the squarified layout both treemaps share.
- `src/format.rs` — display formatting **and** the matching quantized sort keys.

## Invariants — keep these when changing code

- **Repaint only on demand.** The UI repaints on input, on `request_repaint()` from
  the sampler after a publish, after an action completes, via `request_repaint_after`
  while a toast is visible, or while a treemap transition runs (≤300 ms after a layout
  change, and only if a tile enters/leaves or a corner moves ≥ `MIN_MOVE` (3 px);
  smaller moves and color changes snap). The Disk page adds: a 100 ms
  `request_repaint_after` only while a scan is running (progress line), and one repaint
  when the treemap worker finishes a raster. Never add continuous repaints/animations.
  Measured (release, Processes page, 1 s): 2 frames/s at rest (snapshot + egui's
  follow-up frame); before `MIN_MOVE` it was 21/s (36% of a core). To debug, log
  `ctx.repaint_causes()` per frame.
- **The view (and the treemap's groups) is rebuilt only** when `snapshot.seq` changes or `view_dirty` is set
  (sort/mode/filter/expand changes). Row indices in `View` are valid only for the
  snapshot they were built from — always rebuild before drawing after swapping snapshots.
- **UI state is keyed by identity, never by row index:** `RowId::Group(key)` or
  `RowId::Proc(ProcKey { pid, start_time })`. Apps groups are collapsed unless in
  `expanded_groups`; tree nodes are expanded unless in `collapsed_procs` (pruned
  when processes die). While filtering, tree paths to matches are forced open and
  non-matching ancestors are shown dimmed (`context_only`).
- **Stable ordering:** sort keys are quantized to the displayed precision
  (`format::*_key`), ties fall back to the previous build's rank (`Ranks`), then PID.
  If you change a display format, change its `_key` function to match.
- **Tree parent validity:** a parent must have `start_time <= child.start_time`
  (otherwise the parent PID was reused). Nodes unreachable from roots (parent cycles)
  are promoted to roots so nothing disappears.
- **Disk scans live only while the Disk page is shown.** `DiskPage::on_hide` drops the
  finished tree (a running scan keeps going and its result is kept until seen). The
  treemap raster is redone only when its `RenderKey` (focus, pixel size, generation,
  highlight) changes; a delete bumps `generation`.
- **Delete safety (disk page):** always confirm; refuse the scan root, drive roots,
  `%SystemRoot%`, and Windows files at a drive's top level (`$*`, pagefile, hiberfil,
  System Volume Information, ...). After a delete, find the node again by path before
  updating the tree, and leave the tree alone if anything is still on disk.
- **Action safety:** before acting, `actions::open` checks the live process's creation
  time against the snapshot `start_time` (±1 s) to avoid hitting a reused PID.
  Critical processes (PID 0/4, csrss, lsass, wininit, etc.) are refused outright.
  Realtime priority is intentionally not offered. Access denied → toast suggesting admin.

## Status / known gaps

- Measured release (phase 7, 295 processes, 1 s): headless sampler + views 0.73% of one
  core, 17 MB WS / 3 MB private. GUI idle on Processes 3–8% of one core, 155 MB WS /
  88 MB private — the GL driver, not our heap. The 50 MB goal needs another renderer:
  eframe `wgpu` with DX12 exited at startup here (and compiling the feature in doubled
  glow's memory), so it was reverted; finding that error is the next step. Release
  builds have been allowed by Smart App Control lately.
- Disk columns come from Windows I/O counters, which include non-disk I/O.
- Tree rows show each process's own values, not subtree totals.
- No confirmation before ending processes (matches Task Manager).
- Disk page: MFT scan speed and memory on real drives not yet measured on a user
  machine (CI prints the runner's timing). The folder tree sorts by size only. Hard
  links are counted once (first name); sparse alternate streams count their real
  allocation. The walk can't see files the user has no access to (reported as a count).
- Performance page: CPU "Speed" is the power manager's current MHz (can read flat on some
  CPUs, unlike Task Manager's counter-based value). No memory composition breakdown
  (modified/standby need admin-only queries); the bar shows in use vs available. GPU
  engines are grouped by type (busiest engine of each type). Graph look not yet checked
  on a real machine.
- Per-process network: only with admin; rates arrive in ETW buffer flushes (FlushTimer
  1 s), so they can look bursty at short intervals. The ETW path is only exercised
  by CI (elevated runner, prints own loopback traffic); not yet checked on a real
  machine. Per-process GPU % is the busiest engine, as in Task Manager; group rows sum
  members and cap at 100.
- Details page: no GDI/USER object columns yet (they need a handle per process per
  sample); the Processes page keeps its own fixed columns rather than the registry.
  Efficiency mode is Phase 6. Service details are loaded once per run (a new service
  shows without a description until restart).
- Phase 6 pages (Startup apps, Users, App history) and Efficiency mode are covered by
  unit tests and real-data probes, but their UI hasn't been checked by eye yet. App
  history counts only while the app runs; running the app for measurements also
  rewrites `app_history.tsv`.
- All planned phases (0–7) are done; open items are the renderer/memory goal and the
  unverified-on-a-real-machine notes above.
