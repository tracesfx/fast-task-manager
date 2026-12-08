# treemap-lite

A rudimentary version of Fast Task Manager with just three live treemaps:

| panel | tile size | per-tile value |
| --- | --- | --- |
| **GPU USAGE** | GPU utilization | busiest GPU engine, % |
| **GPU MEMORY** | GPU memory | dedicated + shared bytes |
| **RAM** | memory | private working set |

Rows are grouped by image name, so all `chrome.exe` processes share one tile.
The 36 largest app tiles are shown; everything smaller is folded into "Other".

Each panel also accounts for the whole resource, not just processes:

- **Empty** — the free/unused part of the resource (idle GPU %, unused GPU
  memory, available RAM).
- **System / shared** — memory that is in use but cannot be attributed to a
  process's private counters (kernel, cache, shared GPU allocations). It only
  appears when the remainder is non-zero.

## Controls

- **Refresh slider** (header) sets the sampling interval, 1-30 s (default 5 s).
  The timer is reset immediately; no extra repaints happen between samples.
- **Click a tile** to select its app group (click again to deselect). All three
  panels highlight the same app, and the window title shows the selection.
- **End task (Del)** terminates every process in the selected group after a
  confirmation dialog. Critical Windows processes (`System`, `lsass`, `csrss`,
  ...) are refused, and the app never ends itself.
- `F5` samples immediately; `Esc` quits.

## Why it is small

- **No GUI framework.** Plain Win32 + GDI. The release binary is ~160 KB.
- **One process-list syscall.** `NtQuerySystemInformation(SystemProcessInformation)`
  returns every process name and working set at once; no `OpenProcess` per
  process.
- **Five PDH wildcard counters.** GPU engine utilization, GPU process
  memory, and adapter-level GPU memory. Sampling happens every 5 s, not on
  every paint.
- **Paint only on a new sample.** No continuous repaint loop, no animations.
  The UI thread sleeps in `GetMessageW` the rest of the time.
- **Below-normal process priority**, and sampling is skipped while minimized.
- Measured on this machine (release, 30 s): **~15.7 MB working set / ~6.2 MB
  private, ~0.42% of one core** on average; 0% while minimized (sampling is
  skipped). The full egui app starts at ~155 MB WS because of the GL driver.

## Build and run

```powershell
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"
cargo build --release --manifest-path mini/Cargo.toml
.\mini\target\release\treemap-lite.exe
```

Press `Esc` to close, `F5` to refresh immediately.

## Notes

- Per-process GPU usage is the busiest engine, as in Task Manager; when several
  processes of one app are grouped, their values are summed and capped at 100.
- GPU memory is dedicated + shared, summed per process. Shared memory can be
  counted for more than one process, as in Task Manager's per-process column.
  Capacity comes from D3DKMT; adapter-level used memory comes from PDH.
- No elevation is required. Protected processes still appear for RAM because
  the kernel process list needs no per-process handle.
- The three panels are the whole app: no tables, actions, disk scan, network
  trace, settings, or history.
