"""Inspect a user-selected region in native RR-input coordinates, not FG or 4K output."""
import argparse
import csv
import re
from pathlib import Path

import numpy as np


def pair_delta(raw, width, nrows, y0, step, box):
    x, y, w, h = box
    if not (0 <= x < x + w <= width and h > 0):
        raise ValueError("ROI is outside the native color width or is empty")
    lines = np.arange(nrows)*step+y0
    use = (lines >= y) & (lines < y+h)
    if not use.any():
        return None
    data = np.memmap(raw, mode="r", dtype="<f2", shape=(2, nrows, width, 4))
    a, b = data[:, use, x:x+w, :3].astype(np.float32)
    changed = np.any(a.view(np.uint32) != b.view(np.uint32), axis=-1)
    weights = np.array([.2126, .7152, .0722])
    dy = (b-a) @ weights
    return int(changed.sum()), changed.size, float(np.median(dy)), float(np.max(np.abs(dy)))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("clip", type=Path)
    parser.add_argument("window", type=int)
    parser.add_argument("roi", nargs=4, type=int, metavar="N", help="native x y width height")
    args = parser.parse_args()
    with (args.clip/"frames.tsv").open(encoding="utf-8") as f:
        photos = {r["stem"]: r for r in csv.DictReader(f, delimiter="\t")
                  if int(r["record_window"]) == args.window and r["role"] == "probe-pair" and r["status"] == "saved"}
    begins, submits = {}, {}
    for line in (args.clip/"timeline.tsv").open(encoding="utf-8"):
        c = line.rstrip().split("\t", 4)
        if len(c) != 5 or c[3] not in ("submit-copy", "probe-begin"):
            continue
        stem = c[4].split(" ", 1)[0]
        if stem not in photos:
            continue
        if c[3] == "probe-begin":
            begins[stem] = c[4]
        else:
            submits[stem] = c[4].rsplit("=", 1)[-1]
    print("Inspect native command-list order; a host submission counter alone does not establish order across queues.")
    print("list / event / submission / phase / changed RGB samples / median luminance delta / max abs delta / shader and operation")
    for stem, r in sorted(photos.items(), key=lambda e: (int(e[1]["list"]), int(e[1]["copy_id"]))):
        m = re.fullmatch(r"(\d+)\.\.(\d+)/(\d+)x2", r["roi_y"])
        y0, y1, step = map(int, m.groups())
        width = int(r["size"].split("x")[0])
        stat = pair_delta(args.clip/(stem+".raw"), width, (y1-y0+step-1)//step, y0, step, args.roi)
        print(r["list"], r["copy_id"], submits.get(stem, "?"), r["phase"], stat, begins.get(stem, "missing probe-begin").split("stages=")[-1], sep="\t")
    print("Saved pairs in recording window:", len(photos))


if __name__ == "__main__":
    main()
