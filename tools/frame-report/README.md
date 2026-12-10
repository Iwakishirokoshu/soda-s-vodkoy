# Compare frame timing windows

Run with Python 3.9 or newer. Give the log, a start (inclusive), an end
(exclusive) and a new output stem. Use the same scene and settings for each run.

    python frame_report.py run.log 2026-01-01T09:00:00-03:00 2026-01-01T12:02:00Z sample
    python -m unittest

This example selects two minutes starting at noon UTC. Both boundaries and
the presentation summary timestamps must include `Z` or a numeric offset
such as `+05:30`. Log timestamps may have up to six fractional digits. The
start and end also accept the seven fractional digits that PowerShell writes
with `[DateTime]::UtcNow.ToString('o')`, preserving the exact boundaries. The
tool compares instants in UTC and writes UTC timestamps ending in `Z`.
It rejects missing offsets, invalid timestamps and empty or reversed intervals.

The CSV keeps individual reports, selected by the timestamp of the presentation
summary. The JSON gives FPS from frame-weighted milliseconds, the median of
window P95 values and the largest reported interval. A full-run P95 cannot be
reconstructed from window percentiles. Boundaries select whole reports.

Optional GPU columns need `LARP_CARD_TIMES=1` and a matching frame count.
The logger lists only the heaviest zones. A missing zone stays unknown and
coverage counts reports containing each metric. Queue waits may overlap.

Use a separate run with `LARP_CARD_TIMES` unset to measure normal FPS. In
one RTX 2060 SUPER test, enabling GPU timestamps in the same scene raised
frame time from about 41 ms to 61–64 ms. The cost can vary with the work
being measured. Keep the switch the same across runs when comparing FPS or
frame time. [Measurements and settings from #4172](https://github.com/larpcity/larp/issues/4172).

When the log includes the card-memory summary, the CSV also records per-window
VRAM and shared GPU-memory use and budgets. The JSON reports peak VRAM and
shared-memory use, their peak budget percentages, and per-field coverage.

### Horizon draw probes

With the diagnostic launcher and RR active, Ctrl+[ records the normal two-second clip.
For graphics draws targeting the recently observed native RR color in phases 11, 13 and 14,
one probe-pair file holds samples before and after the same draw on the same command list.
An indirect batch is a single operation. UAV writes, copies and clears are outside the draw hooks.
The image is little-endian RGBA16F at native width. The first half contains rows before the
operation, the second half contains matching rows after it. Use the actual ROI start and step
from frames.tsv or probe-begin. Every 16th row of the horizon band is retained.
For a rectangle selected in a native RR frame, run
`python tools/frame-report/horizon_pairs.py CLIP RECORD_WINDOW X Y WIDTH HEIGHT`.
Coordinates refer to the full native image, including the vertical offset of the saved horizon band.
Cross-check the RR dispatch, actual host resource and submissions before assigning a cause.
A missing pair, a feature between sampled rows or a draw which just composites a bad input
does not identify the shader that originally produced the defect.
