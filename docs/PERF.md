# Performance measurements

Filled in during M3 (first frame), M4/M6 (CPU, RSS, frame timing). Include hardware, driver,
command used, and raw numbers next to the targets in docs/ARCHITECTURE.md section 7.

## M3 - renderer start to first presented frame

Metric: process start (`Instant::now()` at the top of `main`) to the first EGL swap committed
to the compositor, logged as `first_frame_ms` by `qgreet-render`. Without `wp_presentation`
the exact scan-out time is not observable, so this is the commit of the first frame rather
than the moment the pixels are scanned out.

Hardware: 12th Gen Intel Core i5-1235U (integrated Iris Xe), software GL
(`LIBGL_ALWAYS_SOFTWARE=1` is set by `scripts/headless.sh` and `scripts/niri-nested.sh`),
release build (`cargo build --release -p qgreet-render`).

| command | compositor | output size | `first_frame_ms` |
|---|---|---|---|
| `scripts/headless.sh -- ./target/release/qgreet-render` | sway headless | 1280x720 | 127, 120, 107 |
| `scripts/niri-nested.sh -- timeout 4 ./target/release/qgreet-render` | nested niri | 930x971 | 665, 584, 564 |

The target is <= 150 ms (ARCHITECTURE section 7). The sway-headless number is inside it even
with llvmpipe (software rasteriser). The nested-niri number is dominated by the nested
compositor configuring a full-output overlay and the software rasteriser, and is not
representative of the login path; M6 re-measures on the owner's hardware with the real login
(hardware GL) and decides whether the target holds.
