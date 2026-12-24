"""Checks each lifecycle case: what the case itself found, and that the device was given the song's frames once each,
in order, with nothing but silence between them."""
import array
import json
import sys
from pathlib import Path

LIMIT = 65536
SPAN = 4 * LIMIT
SCALE = float(1 << 25)
EXPECTED = {
    "synthetic": ["interruption", "interruption_without_resume", "pause_through_interruption", "route_lost_recreated",
                  "route_lost_stops", "route_notices_that_change_nothing", "media_services_reset",
                  "pause_through_recreate", "close_while_interrupted", "changes_in_a_burst", "rate_changes_to_one_the_device_does_not_run",
                  "rate_changes_and_is_set_back", "rate_changes_and_is_refused"],
    "background": ["background"],
    "suspended": ["suspended"],
}


def marker(g):
    base, p = g // LIMIT * LIMIT, g % LIMIT
    return (base + p + 1) / SCALE, -((base + LIMIT - p) / SCALE)


def sound(case, pcm):
    """The frames that are not silence must be the song's first frames, in order, each once."""
    samples = array.array("f")
    samples.frombytes(pcm)
    if len(samples) != 2 * case["captured_frames"]:
        return "capture length"
    at = case["index"] * SPAN
    played = 0
    for i in range(0, len(samples), 2):
        left, right = samples[i], samples[i + 1]
        if left == 0.0 and right == 0.0:
            continue
        if (left, right) != marker(at + played):
            return f"frame {i // 2} of the capture is not the song's frame {played}"
        played += 1
    if played != min(case["song_frames"], SPAN):
        return f"the song gave {case['song_frames']} frames, the device got {played}"
    return None


def faults(case, pcm, first):
    bad = [what for what, ok in case["checks"].items() if not ok]
    why = sound(case, pcm)
    if why:
        bad.append(why)
    for key in ("overflow", "panics", "locks", "slots", "quarantined", "splits"):
        if case[key]:
            bad.append(f"{key} {case[key]}")
    # The system keeps one unit of its own alive from an app's first start on. One of ours left behind adds to it.
    if case["units_left"] != (1 if first else 0):
        bad.append(f"units left {case['units_left']}")
    if not case["closed_counts"] or not case["written"]:
        bad.append("the close was not confirmed")
    # A new audio thread primes itself in its first call. No other call may allocate.
    if case["allocating_calls"] > case["starts"]:
        bad.append(f"{case['allocating_calls']} calls allocated, {case['starts']} starts")
    return bad


def main(folder, only=None):
    folder = Path(folder)
    bad = []
    for mode, names in EXPECTED.items():
        if only and mode != only:
            continue
        path = folder / f"report-{mode}.jsonl"
        lines = [json.loads(l) for l in path.read_text().splitlines()] if path.exists() else []
        cases = {l["case"]: l for l in lines if "case" in l}
        bad += [f"{mode}: {l['error']}" for l in lines if "error" in l]
        for name in names:
            case = cases.get(name)
            if case is None:
                bad.append(f"{name}: did not run")
                continue
            pcm = (folder / f"{name}.raw").read_bytes()
            found = faults(case, pcm, name == names[0])
            print(("FAIL " if found else "ok   ") + name,
                  f"song {case['song_frames']} calls {case['calls']} gen {case['generation']} rate {case['rate']}",
                  f"prepares {case['prepares']} primes {case['primes']} late {case['late']} flags {case['flags']}",
                  f"allocating {case['allocating_calls']}/{case['starts']} stale {case['stale']} {case['ms']} ms",
                  case["ended"])
            for note in case["notes"]:
                print("       note:", note)
            bad += [f"{name}: {f}" for f in found]
            # The comparison itself must be able to fail.
            if name == "interruption":
                for what, wrong in (("lost frame", pcm[:80000] + pcm[80008:] + bytes(8)),
                                    ("repeated frame", pcm[:80008] + pcm[80000:-8]),
                                    ("silence", bytes(len(pcm)))):
                    if sound(case, wrong) is None:
                        bad.append(f"checker missed: {what}")
    other = folder / "other.json"
    print("other app:", other.read_text().strip() if other.exists() else "no report")
    for b in bad:
        print("  fault:", b)
    print("FAIL" if bad else "PASS")
    return bool(bad)


if __name__ == "__main__":
    sys.exit(main(*sys.argv[1:3]))
