"""Compares the captured device buffers with the independent marker oracle, frame by frame."""
import json
import sys
from pathlib import Path

from output_check import FRAME, Check, Counts

CYCLES = 50


def replay(run, pcm):
    check = Check(run["epoch"], run["total"], run["maximum"], run["rate"], run["rate"])
    # A new audio thread's first call primes it: silence that costs the song nothing.
    first = run["sizes"][0]
    at = first * FRAME.size
    if any(pcm[:at]):
        raise ValueError("the priming call is not silence")
    for frames in run["sizes"][1:]:
        size = frames * FRAME.size
        check.observe(run["epoch"], frames, True, pcm[at:at + size])
        at += size
    if at != len(pcm):
        raise ValueError("capture length")
    check.stop()
    for _ in range(run["refused"]):
        check.observe(run["epoch"], 0, False, b"")
    return check.finish(Counts(run["calls"] - 1, run["refused"], run["frames"] - first))


def rejected(run, pcm):
    try:
        replay(run, pcm)
    except ValueError:
        return True
    return False


def main(folder):
    folder = Path(folder)
    lines = [json.loads(l) for l in (folder / "report.jsonl").read_text().splitlines()]
    runs = [l for l in lines if "run" in l]
    bad = [l for l in lines if "error" in l]
    names = [r["run"] for r in runs]
    if names.count("markers") != 3 or names.count("cycle") != CYCLES or "after" not in names:
        bad.append("runs missing")
    for r in runs:
        try:
            replay(r, (folder / f"{r['epoch']}.raw").read_bytes())
        except ValueError as e:
            bad.append(f"{r['run']} {r['epoch']}: {e}")
        left = [k for k in ("overflow", "panics", "slots", "stale", "quarantined") if r[k]]
        # The system keeps one unit of its own alive from the first start on. One of ours left behind would add to it.
        if r["units"] != runs[0]["units"] or r["units"] > 1:
            left.append(f"units {r['units']}")
        if left:
            bad.append(f"{r['run']} {r['epoch']}: {left}")
        if r["run"] != "control" and (r["later_allocs"] or r["later_locks"] or r["first_locks"]):
            bad.append(f"{r['run']} {r['epoch']}: allocations or locks in a callback")
    if not (runs and runs[0]["run"] == "control" and runs[0]["later_allocs"] and runs[0]["later_locks"]):
        bad.append("the counters did not see the deliberate allocation and lock")
    # The comparison itself must be able to fail.
    first = next(r for r in runs if r["run"] == "markers")
    pcm = (folder / f"{first['epoch']}.raw").read_bytes()
    other = (folder / f"{first['epoch'] + 1}.raw").read_bytes()[:len(pcm)].ljust(len(pcm), b"\0")
    for name, wrong in [("lost frame", pcm[8:] + bytes(8)), ("shifted channel", pcm[4:] + bytes(4)),
                        ("other epoch", other), ("silence", bytes(len(pcm)))]:
        if not rejected(first, wrong):
            bad.append(f"checker missed: {name}")
    if {"contract": True} not in lines:
        bad.append("contract")
    for r in runs:
        if r["run"] != "cycle":
            print(r["run"], r["epoch"], f"{r['rate']} Hz period {r['period']} max {r['maximum']}",
                  f"calls {r['calls']} refused {r['refused']} frames {r['frames']} sizes {sorted(set(r['sizes']))}",
                  f"first alloc/lock {r['first_allocs']}/{r['first_locks']}",
                  f"later {r['later_allocs']}/{r['later_locks']} late {r['late']} latency {r['latency']} {r['ms']} ms")
    cycles = [r for r in runs if r["run"] == "cycle"]
    print("cycles", len(cycles), "frames", sum(r["frames"] for r in cycles), "refused", sum(r["refused"] for r in cycles),
          "first allocs", sorted({r["first_allocs"] for r in cycles}), "ms", sum(r["ms"] for r in cycles))
    for l in lines:
        if "run" not in l:
            print(l)
    print("FAIL " + "; ".join(map(str, bad)) if bad else "PASS")
    return bool(bad)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1]))
