"""Audit two seconds of manual capture using recorded timestamps, never file mtimes."""
from collections import Counter
from pathlib import Path
import sys

def coverage(clip):
    bins = [Counter() for _ in range(8)]
    raw = {p.stem for p in clip.glob("*.raw")}
    indexed, submitted, copied = set(), set(), set()
    for line in (clip / "timeline.tsv").open(encoding="utf-8", errors="replace"):
        parts = line.rstrip("\n").split("\t", 4)
        if len(parts) < 5:
            continue
        _, us, window, kind, value = parts
        idx = int(us) // 250000
        # The GPU may submit earlier recordings after the two-second window.
        if kind == "submit-copy":
            submitted.add(value.split(" ", 1)[0])
        if kind == "copy":
            stem = value.split(" ", 1)[0]
            copied.add(stem)
        if idx >= len(bins):
            continue
        b = bins[idx]
        b["rows"] += 1
        if kind == "native-present":
            b["presents"] += 1
        if kind == "skip":
            b["skips"] += 1
        if kind == "copy" and stem in raw:
            role = stem.split("-", 3)[-1]
            b[role] += 1
            if role == "stage":
                b.setdefault("wins", set()).add(stem.split("-", 1)[0])
    index = clip / "frames.tsv"
    if index.exists():
        import csv
        with index.open(encoding="utf-8") as f:
            indexed = {r["stem"] for r in csv.DictReader(f, delimiter="\t") if r["status"] == "saved"}
    print("seconds     presents  stage windows   stage images  RR in  RR out  draw pairs  skips  event rows")
    for i, b in enumerate(bins):
        print(f"{i*.25:.2f}..{(i+1)*.25:.2f} {b['presents']:8} {len(b.get('wins', ())):14} {b['stage']:14} {b['rr-input']:6} {b['rr-output']:7} {b['probe-pair']:10} {b['skips']:6} {b['rows']:10}")
    print(f"Raw files without a copy event: {len(raw-copied)}")
    if index.exists():
        print(f"Raw files without submit-copy: {len(raw-submitted)}; raw/index disagreements: {len(raw^indexed)}")
    else:
        print("Legacy trace: no per-image fence/write index.")
if __name__ == "__main__":
    coverage(Path(sys.argv[1]))
