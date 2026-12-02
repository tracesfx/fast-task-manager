# Plan: Task Manager parity + WizTree-style disk treemap

Decisions from Q&A:

| Topic | Decision |
|---|---|
| Pages | All: Processes (existing), Performance, App history, Startup apps, Users, Details, Services, plus a new **Disk** page |
| Disk scan | Hybrid: raw NTFS MFT read when elevated, multi-threaded directory walk otherwise |
| Elevation | Run as invoker; "Restart as administrator" where a feature needs it |
| Scan memory | Held only while the Disk page is open; freed on leaving it |
| Per-process Network/GPU | Collected only while a column or graph that shows them is visible |
| Disk extras | Folder tree + largest files, file-type view, file actions, scan any folder |
| Order | Phased, disk treemap first |
| Extras | Always on top, Run new task, default tab, persisted settings. No tray icon |

## Performance rules (apply to every phase)

These extend the invariants in `CLAUDE.md`.

1. **Demand-driven collection.** The UI sends the sampler a `Demand` bitset (visible page and visible columns). A collector that isn't demanded does no syscalls. Hidden pages drop their data.
2. **One syscall for the hot path.** Move per-process basics to `NtQuerySystemInformation(SystemProcessInformation)` (Phase 2). That is one call for every process instead of sysinfo's per-process handle opens.
3. **Expensive attributes are lazy and cached by `ProcKey`.** This covers command line, user, description, and so on. They're fetched only when their column is visible, and evicted when the process exits.
4. **No new always-on threads.** The disk scan uses N temporary threads only while it runs. Services, Startup, and Users poll on one aux worker only while their page is visible. Keep `std::thread` and avoid rayon.
5. **No per-sample allocation churn.** Intern process names and paths. Reuse buffers, as `RawSample` already does.
6. **Repaints stay on demand.** The one new exception is a bounded progress repaint (`request_repaint_after(100ms)`) while a disk scan runs, recorded in `CLAUDE.md`.
7. **No new crates where practical.** Use only more `windows-sys` features. The folder picker uses `SHBrowseForFolderW` and delete uses `SHFileOperationW`, both plain functions with no COM wrappers needed.

---

## Phase 0: Foundation (small, lands with Phase 1) — done

- **Page framework.** Add a tab bar: Processes · Performance · App history · Startup apps · Users · Details · Services · Disk. Each page is a module under `src/pages/` with `fn ui(&mut self, ctx, snapshot)` and `fn demand(&self) -> Demand`. Move the current processes UI out of `app.rs` into `pages/processes.rs`.
- **Sampler `Demand`.** Add `Control::SetDemand(Demand)`, sent only when demand changes.
- **Elevation helpers** (`src/elevation.rs`): `is_elevated()` via `TokenElevation`, and `relaunch_elevated(args)` via `ShellExecuteExW("runas")`, passing the current page so the app reopens where it was. Show "(Administrator)" in the title.
- **Settings** (`src/settings.rs`): a small hand-parsed `key=value` file in `%APPDATA%\FastTaskManager\settings.ini`, with no serde. It stores the default page, always on top, update speed, visible columns, and window size.
- **Extras:** always on top (`ViewportCommand::WindowLevel`), and a Run new task dialog (command field, Browse, "Create with administrative privileges" → `ShellExecuteExW` open/runas).

## Phase 1: Disk treemap (WizTree-style) — done

New module `src/disk/`:

- **`tree.rs`: compact arena.** One `Vec<Node>` (~32 bytes per node: parent, first child, next sibling, name offset and length into one name pool, extension id, size, allocated size, file and folder counts, flags). Names live in one `String` pool. Large `Vec`s go straight to `VirtualAlloc` on Windows, so dropping the scan really returns memory to the OS. Folder totals are computed in a single post-order pass after the scan.
- **`mft.rs`: fast path (admin + NTFS).**
  - Open `\\.\C:` and get the volume layout with `FSCTL_GET_NTFS_VOLUME_DATA`. Get the `$MFT` extents from record 0's `$DATA` runs.
  - Read the MFT sequentially in ~4 MB chunks. One reader thread feeds parse threads (`std::thread::scope`).
  - Per record: apply update-sequence fixups, then parse `$FILE_NAME` (parent ref, name; prefer the Win32 name over the DOS 8.3 name) and `$DATA` (real and allocated size, resident or not). Merge `$ATTRIBUTE_LIST` extension records into their base record. Count hard links once, as WizTree does. Handle sparse and compressed files through the allocated size.
  - Target: a full C: drive in seconds.
- **`walk.rs`: fallback.** `FindFirstFileExW(FindExInfoBasic, FIND_FIRST_EX_LARGE_FETCH)` over a shared work queue with one thread per core (capped at about 8). Don't follow reparse points, which avoids cycles and double counting. Also used for "scan any folder" and network shares.
- **Scan control.** Scans run on a background thread, publishing progress through atomics (files, bytes, current path) and supporting cancel. The finished tree is handed to the UI as `Arc`.
- **Rendering** (`disk/render.rs`).
  - Rasterize the nested squarified treemap with per-pixel **cushion shading** (WizTree's look) into a `ColorImage` on a worker thread, then upload it as one texture. Each frame then just draws one textured quad.
  - The raster is rebuilt only on resize, zoom, recolor, or delete.
  - Reuse `treemap::squarify`, moved into a shared module.
  - Hit testing descends the layout from the root to the mouse point, without a per-pixel map.
- **UI** (`pages/disk.rs`), laid out like WizTree:
  - Drive list with used/free bars and NTFS + admin badges. A path box with Browse to scan any folder.
  - **Folder tree**: lazy and sorted by size, with columns for size, allocated, % of parent, files, and folders.
  - **Largest files** list (top 1,000 tracked during the scan in a bounded heap).
  - **File types** tab: extension, total size, count, and a color swatch. Tiles are colored by extension using a fixed palette assigned to the top extensions by size.
  - The treemap, tree, and lists stay in sync: select, double-click to zoom, breadcrumb or Backspace to go back.
  - Actions: open in Explorer (reuse `actions`), copy path, delete to Recycle Bin (`SHFileOperationW` with `FOF_ALLOWUNDO`), and permanent delete. Both deletes need confirmation and refuse system paths such as `C:\Windows` and pagefile/hiberfil. After a delete, sizes are subtracted up the ancestors without rescanning.
- **Memory:** the scan is dropped when you leave the Disk page. A "Rescan" button is shown when you come back.
- **Tests:**
  - MFT parsing against byte fixtures: fixups, attribute iteration, data-run decoding, attribute lists.
  - Arena aggregation, extension stats, delete propagation, nested layout.
  - The CI runner is elevated, so add an integration test that scans the runner's C: through both paths and checks that the totals roughly agree.

## Phase 2: Native backend (`NtQuerySystemInformation`) — done

- `src/source/nt_source.rs` implements `ProcessSource`. From one call it reads name, PID, parent, create time, kernel and user time, handle and thread counts, session ID, working set (current and peak), private bytes, paged and non-paged pool, page faults, I/O counts and bytes, base priority, and thread states (used to detect "Suspended").
- Separate cached lookups for the exe path (`QueryFullProcessImageNameW`).
- **System counters:**
  - CPU: `SystemProcessorPerformanceInformation` (per-core idle, kernel, and user time).
  - Memory: `GetPerformanceInfo` (commit, cache, pools, handles, threads) and `GlobalMemoryStatusEx`.
- **Lazy columns.** `ProcExtras` is a cache keyed by `ProcKey` holding command line, user (token SID → name, cached per SID), description and company (version resource, cached per exe path), platform (`IsWow64Process2`), elevated, UAC virtualization, DEP, GDI/USER objects, and efficiency mode (`ProcessPowerThrottling`).
- `model::ProcessInfo` keeps the hot fields. The rest goes in an optional `Arc<ProcExtras>` so the snapshot stays small.
- Keep `SysinfoSource` for one release behind a `--sysinfo` flag for A/B comparison, then drop the sysinfo dependency to shrink the binary.

## Phase 3: Performance page — done

- **Left rail:** CPU, Memory, each disk, each network adapter, and each GPU, each with a sparkline. **Right:** a large graph plus a details grid.
- **History:** ring buffers of 60 points, matching Task Manager.
  - CPU, memory, disk, and network history is kept all the time. These are cheap syscalls, about 60 floats per device.
  - GPU is collected only while it's visible.
- **CPU details:** utilization, speed (`CallNtPowerInformation(ProcessorInformation)`), base speed, sockets, cores, and logical processors (`GetLogicalProcessorInformationEx`), L1/L2/L3 cache, virtualization, processes, threads, handles, and uptime. Toggle between one graph and a per-logical-processor grid.
- **Memory details:** in use, available, committed, cached, paged and non-paged pool, compressed (from the Memory Compression process), speed, slots, and form factor (SMBIOS type 17 via `GetSystemFirmwareTable('RSMB')`).
- **Disk details:** active time, response time, and read/write speed (`IOCTL_DISK_PERFORMANCE`, no admin needed), capacity, formatted size, system disk, page file, and SSD or HDD (`StorageDeviceSeekPenaltyProperty`).
- **Network details:** send and receive rates (`GetIfTable2`), adapter name, and IPv4/IPv6 addresses (`GetAdaptersAddresses`).
- **GPU details:** per-engine utilization plus dedicated and shared memory, from PDH `GPU Engine` / `GPU Adapter Memory` while visible. Re-expand PDH wildcards about every 10 s, not every tick.
- **Drawing:** a filled polyline per graph, redrawn only when a new snapshot arrives. No scrolling animation.

## Phase 4: Details + Services, Processes upgrades — done

- **Column registry** (`src/columns.rs`) shared by Processes and Details. Each entry has an id, label, default width, format fn, matching quantized `_key` fn (keeps the stable-ordering invariant), and an `expensive` flag that feeds `Demand`. Right-click a header to choose columns; the choice is persisted.
- **Details page:**
  - Flat list with every column from Phase 2.
  - Actions: end task, end process tree, set priority, **set affinity** (per-core checkbox dialog, `SetProcessAffinityMask`), **suspend/resume** (`NtSuspendProcess`/`NtResumeProcess`), **create dump file** (`MiniDumpWriteDump` to `%TEMP%`), efficiency mode, open file location, properties (`SHObjectProperties`), search online, and go to service(s).
  - Every action goes through the existing `actions::open` start-time check and critical-process refusal.
- **Services page:**
  - `EnumServicesStatusExW` lists name, PID, description (cached), status, and group, polled every ~3 s while visible.
  - Start, stop, and restart; these need admin, so use the elevation prompt.
  - Open Services (`services.msc`) and go to details.
- **Processes page:**
  - Task Manager's three sections: Apps (has a visible top-level window, from one `EnumWindows` per snapshot), Background processes, and Windows processes.
  - Services are grouped under `svchost` rows ("Service Host: …").
  - A status column showing Suspended and Efficiency mode.

## Phase 5: Per-process Network and GPU (demand-driven) — done

Done as: Details columns GPU, GPU engine, Dedicated/Shared GPU memory, Network,
Network sent/received; optional GPU % and Network columns on the Processes page
(right-click a column header). The ETW session is named per PID, so two elevated
instances don't stop each other's trace; startup stops only sessions whose owner is
gone.

- **Network:**
  - An ETW real-time session (kernel TCP/IP and UDP events) with a consumer thread aggregating bytes per PID. Network I/O isn't in the process counters, so tracing is the only source.
  - It runs only while elevated **and** a network column or the network graph is visible, and stops when hidden.
  - Stale sessions left by a crash (`panic = "abort"`) are stopped by name at startup.
  - When not elevated, the column header shows "Admin required" with a relaunch button.
- **GPU per process:** PDH `GPU Engine(pid_*)` and `GPU Process Memory`, only while that column is visible.

## Phase 6: Startup apps, Users, App history, Efficiency mode — done

Done as planned; App history uses own tracking (open question 1's recommendation).
Efficiency mode status is read only for processes at Idle base priority (the mode
always sets it), so EcoQoS set by an app on a normal-priority process isn't shown.
Startup folder shortcuts are resolved by parsing the .lnk's LinkInfo (no COM).

- **Startup apps:**
  - Entries come from the HKCU and HKLM `Run` keys (including WOW6432Node) and the user and common Startup folders.
  - Enabled state comes from `Explorer\StartupApproved\*` binary values. Toggling writes those values; HKLM entries need admin.
  - Publisher comes from the version resource.
  - Shows "Last BIOS time" (`FwPOSTTime`).
  - **Startup impact:** Task Manager gets this from boot diagnostics that aren't readable through a public API. Show "Not measured" unless a reliable source turns up.
- **Users:**
  - `WTSEnumerateSessionsW` with per-session CPU, memory, and disk summed from the snapshot (session ID from Phase 2). Expand a session to see its processes.
  - Disconnect, sign off, and send message (`WTSDisconnectSession`, `WTSLogoffSession`, `WTSSendMessageW`).
- **App history:** see open question 1 below.
- **Efficiency mode:** toggle `ProcessPowerThrottling` (EcoQoS) plus Idle priority, and restore Normal when turned off. Available from Processes and Details with a leaf icon. On Windows 10 only the priority part takes effect, and the label says so.

## Phase 7: Measurement and tuning — done

Results (this machine, 295 processes, 1 s interval, release):
- Headless `--bench 60`: 0.73% of one core, 17 MB working set / 3 MB private; sample
  5.2 ms, view + treemap groups 0.7 ms. Walk scan of C: (not elevated): 25 s, 584k entries.
- GUI, Processes page idle: the frame audit showed 21 frames/s, 90% from treemap
  transitions animating sub-pixel drift (36% of a core). With `MIN_MOVE` (animate only if
  a tile enters/leaves or a corner moves ≥ 3 px): 2 frames/s at rest, 3–8% of a core.
  Memory 155 MB working set / 88 MB private; nearly all of it is the GL driver.
- wgpu/DX12 (eframe `wgpu` feature, `Backends::DX12`): exits at startup with an eframe
  error on this machine, and merely compiling the feature in doubled glow's memory and
  grew the exe 4.8 → 7.7 MB. Reverted; the 50 MB goal remains open.

- **`--bench <seconds>` flag:** runs the sampler and view builds without a window. It reports its own CPU % (`GetProcessTimes`) and peak/private memory (`GetProcessMemoryInfo`).
- **CI job:** release build, run `--bench 60` and a timed disk scan of C:, then print the numbers in the job summary. This gets real release numbers despite Smart App Control locally.
- If idle RAM is over 50 MB, try the wgpu/DX12 renderer and trim eframe features.
- Audit repaints with a debug frame counter (`ctx.repaint_causes()`), including the treemap transitions, which haven't been re-measured.
- Update `CLAUDE.md` (architecture, invariants, status) at the end of each phase.

---

## Delivery

- Each phase is one or more commits pushed to `claude/bold-lamport-cibnxo`. CI on `windows-latest` runs clippy (`-D warnings`) and the tests.
- I'll also add the `x86_64-pc-windows-gnu` target in this container so I can run `cargo check` and clippy before pushing.
- **I can't run the GUI here.** This container is Linux, so you'll need to try each phase on your machine. Each push will include a short "what to check" list.

## Open questions (can be decided when we reach them)

1. **App history data source.** Task Manager reads the SRUM database (`SRUDB.dat`). It's locked by a system service, so reading it needs admin plus a raw copy, and its ESE format is complex. The other option is for this app to track its own per-app totals, which only covers time while it is running. **Recommendation: own tracking**, persisted in `%APPDATA%` and shown as "since <date>", with a Delete usage history button.
2. **Disk page memory.** You chose to free the scan on leaving the page. If switching tabs and rescanning gets annoying, a short grace period (for example, keep it for 2 minutes) is an easy change.
