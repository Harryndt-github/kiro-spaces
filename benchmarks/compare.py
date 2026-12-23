"""Compare direct and dependent work through the real Rust CLI. No network."""
import argparse
import csv
import json
import math
import platform
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
# Independent expected values catch regressions in workers and orchestration.
CASES = [
    ("sale", "1200,350,450", 2000, "MATCH total=2000 delta=0"),
    ("refund", "4000,-1200,300", 3200, "CHECK total=3100 delta=-100"),
    ("zero", "0,0,0", 0, "MATCH total=0 delta=0"),
    ("credit", "-20,-80", -110, "CHECK total=-100 delta=10"),
    ("large", "99999999,1,-1", 99999999, "MATCH total=99999999 delta=0"),
    ("cent", "109,790,1", 899, "CHECK total=900 delta=1"),
]


def run(binary, work, case, mode, trial):
    name, values, target, expected = case
    paired = mode == "pair"
    ids = ["ledger", "audit"] if paired else ["direct"]
    prompt = f"data entries={values}" + (" then review" if paired else "") + f" target={target}"
    ledger = work / ".kspaces" / "usage.jsonl"
    offset = ledger.stat().st_size if ledger.exists() else 0
    start = time.perf_counter_ns()
    raw = subprocess.check_output(
        [binary, "-c", "local.toml", "run", "--json", "--agents", ",".join(ids), prompt],
        cwd=work, timeout=30, text=True,
    )
    elapsed = (time.perf_counter_ns() - start) / 1e6
    result = json.loads(raw)
    with ledger.open("rb") as f:
        f.seek(offset)
        events = [json.loads(line) for line in f]
    plan = result["plan"]["subtasks"]
    final = result["steps"][plan[-1]["id"]]["output"] if plan else ""
    passed = (result["status"] == "done" and final == expected
              and [s["agent"] for s in plan] == ids
              and [s["depends_on"] for s in plan] == ([[], ["s1"]] if paired else [[]])
              and [e["agent"] for e in events if e["ok"]] == ids
              and all(e["input_tokens"] > 0 and e["output_tokens"] > 0 for e in events)
              and len(events) == len(ids))
    return dict(trial=trial, case=name, mode=mode, passed=passed, latency_ms=round(elapsed, 3),
                calls=len(events), input_units=sum(e["input_tokens"] for e in events),
                output_units=sum(e["output_tokens"] for e in events), api_cost_usd=0)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=ROOT / "target/debug/kspaces")
    parser.add_argument("--trials", type=int, default=5)
    args = parser.parse_args()
    if args.trials < 1:
        parser.error("trials must be positive")
    rows = []
    with tempfile.TemporaryDirectory() as tmp:
        work = Path(tmp)
        for filename in ("local.toml", "worker.py"):
            shutil.copyfile(ROOT / "demo" / filename, work / filename)
        for i in range(args.trials):
            for j, case in enumerate(CASES):
                modes = ("direct", "pair") if (i + j) % 2 == 0 else ("pair", "direct")
                rows.extend(run(args.binary.resolve(), work, case, mode, i + 1) for mode in modes)
    writer = csv.DictWriter(sys.stdout, fieldnames=rows[0], lineterminator="\n")
    writer.writeheader()
    writer.writerows(rows)
    print(platform.system(), platform.machine(), platform.python_version(), file=sys.stderr)
    print("Offline fixtures, whitespace units only, API spend $0", file=sys.stderr)
    for mode in ("direct", "pair"):
        sample = [r for r in rows if r["mode"] == mode]
        times = sorted(r["latency_ms"] for r in sample)
        print(mode, f"{sum(r['passed'] for r in sample)}/{len(sample)} passed",
              f"p50={statistics.median(times):.2f}ms",
              f"p95={times[math.ceil(0.95 * len(times))-1]:.2f}ms",
              {k: sum(r[k] for r in sample) for k in ("calls", "input_units", "output_units")},
              file=sys.stderr)
    if not all(r["passed"] for r in rows):
        raise SystemExit("Failed checks: " + str([r for r in rows if not r["passed"]]))


if __name__ == "__main__":
    main()
