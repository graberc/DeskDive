# Windows speed test

`scripts/bench-windows.ps1` builds DeskDive from your checkout and runs `deskdive bench` on a real Windows desktop, so changes can be measured on Windows instead of inferred from Linux numbers.

## Run it

1. Install Rust from <https://rustup.rs> if `cargo --version` fails in PowerShell.
2. Open PowerShell in the repository root, the folder that contains `Cargo.toml`.
3. Sign in to Windows and leave the desktop unlocked; capture fails on the lock screen.
4. Run:

   ```powershell
   powershell -ExecutionPolicy Bypass -File scripts\bench-windows.ps1
   ```

The first run compiles a release build, which can take several minutes. Later runs can add `-NoBuild` to reuse it. Add `-Gui` to include OS-GUI-20, which moves the pointer and draws on the desktop.

## What you get

Reports are written to `runs\windows-<date>-<time>\` inside the repository:

| File | Contents |
| --- | --- |
| `summary.json`, `summary.csv` | One row per metric and profile with p50 and p95 latency and, where measured, `p50_bytes` |
| `samples.jsonl` | Every individual sample |
| `machine.json` | Windows version and build, CPU, core count, memory, GPUs and screen sizes. No computer name, user name or paths |

The script also prints the key rows:

- `capture`: time to grab the full virtual desktop (20 samples).
- `mcp_screenshot`: time and base64 size of the `desktop_observe` image, from the native frame through resize, encode and base64, in four profiles:
  - `png_native`: what `desktop_observe` sent before this change.
  - `jpeg_default_size`: what `desktop_observe` sends now with no arguments (JPEG quality 80, long edge at most 1568 px).
  - `png_default_size` and `jpeg_native`: the two halves of that change on their own.

Model rows such as `brain_ttft` are skipped unless a model is configured.

## Not covered yet

The benchmark does not yet run end-to-end Windows tasks through a model (opening an app, filling a form) or count model round trips and missed clicks per task. That needs a model key and is the next step for proving task-level gains.
