#!/usr/bin/env python3
"""Interleaved A/B runs of e2e.py scenarios; prints median [min-max] per step.

usage: compare.py FIXTURE_DIR REPS SCENARIO[,SCENARIO..] LABEL=BIN [LABEL=BIN ..]
Runs are interleaved (A, B, A, B, ...) so drift in machine state hits both.
Raw JSON lines are appended to results.jsonl next to this script unless
E2E_RESULTS is set.
"""
import json, os, statistics, subprocess, sys

here = os.path.dirname(os.path.abspath(__file__))
fx, reps, scens = sys.argv[1], int(sys.argv[2]), sys.argv[3].split(",")
bins = [a.split("=", 1) for a in sys.argv[4:]]
out_path = os.environ.get("E2E_RESULTS", os.path.join(here, "results.jsonl"))
for sc in scens:
    res = {label: [] for label, _ in bins}
    for _ in range(reps):
        for label, b in bins:
            p = subprocess.run([sys.executable, os.path.join(here, "e2e.py"), b, sc, fx,
                                "--reps", "1", "--timeout", "600"], capture_output=True, text=True)
            if p.returncode != 0:
                print(f"{sc} {label} FAILED: {p.stderr.strip()[-400:]}"); continue
            d = json.loads(p.stdout.strip().splitlines()[-1]); d["label"] = label
            res[label].append(d)
            with open(out_path, "a") as f:
                f.write(json.dumps(d) + "\n")
    print(f"== {sc} (n={reps})")
    for label, runs in res.items():
        if not runs: continue
        parts = []
        for step in runs[0]["steps"]:
            w = [r["steps"][step]["wall_ms"] for r in runs]
            parts.append(f"{step}={statistics.median(w):.1f}ms[{min(w):.1f}-{max(w):.1f}]")
        last = list(runs[0]["steps"])[-1]
        hwm = [r["steps"][last]["hwm_kb"] / 1024 for r in runs]
        cpu = [r["steps"][last]["cpu_s"] for r in runs]
        parts.append(f"peakRSS={statistics.median(hwm):.1f}MB[{min(hwm):.1f}-{max(hwm):.1f}]")
        parts.append(f"cpu={statistics.median(cpu):.2f}s")
        print(f"  {label:6} " + "  ".join(parts))
    sys.stdout.flush()
