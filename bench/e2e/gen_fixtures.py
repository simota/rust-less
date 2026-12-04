#!/usr/bin/env python3
"""Deterministic large fixtures for the end-to-end benchmarks.

usage: gen_fixtures.py OUT_DIR [--plain-lines N] [--jsonl-lines N]

plain.log  : syslog/app-log style lines (~120 B), 1 in 1000 is ERROR, a
             unique token `needle-7f3a` sits 5 lines before the end.
app.jsonl  : JSON-lines access log (~170 B), status 500 on 1 in 1000.
Content depends only on N (fixed LCG seed), so every run sees the same bytes.
"""
import os, sys

def lcg(seed):
    while True:
        seed = (seed * 6364136223846793005 + 1442695040888963407) & ((1 << 64) - 1)
        yield seed >> 33

def plain(path, n):
    rnd = lcg(42)
    paths = ["/api/v1/users", "/api/v1/orders", "/healthz", "/api/v2/search", "/static/app.js", "/api/v1/cart"]
    svcs = ["api", "auth", "billing", "search", "gateway"]
    with open(path, "wb", buffering=1 << 20) as f:
        buf = []
        for i in range(1, n + 1):
            r = next(rnd)
            lvl = "ERROR" if i % 1000 == 0 else ("WARN " if i % 97 == 0 else "INFO ")
            st = 500 if i % 1000 == 0 else (404 if i % 211 == 0 else 200)
            s = i % 86400
            tok = "needle-7f3a " if i == n - 5 else ""
            buf.append(
                f"2026-08-23T{s//3600:02d}:{s//60%60:02d}:{s%60:02d}.{r%1000:03d}Z {lvl} [svc-{svcs[r%5]}] "
                f"req={r:08x} GET {paths[r%6]}/{r%10000} status={st} latency={r%900}ms "
                f"user=u{r%50000} {tok}msg=\"request handled\"\n")
            if len(buf) >= 10000:
                f.write("".join(buf).encode()); buf.clear()
        f.write("".join(buf).encode())

def jsonl(path, n):
    rnd = lcg(7)
    with open(path, "wb", buffering=1 << 20) as f:
        buf = []
        for i in range(1, n + 1):
            r = next(rnd)
            lvl = "ERROR" if i % 1000 == 0 else "INFO"
            st = 500 if i % 1000 == 0 else 200
            s = i % 86400
            buf.append(
                f'{{"ts":"2026-08-23T{s//3600:02d}:{s//60%60:02d}:{s%60:02d}Z","level":"{lvl}","status":{st},'
                f'"service":"svc{r%7}","latency_ms":{r%400},"user":{{"id":{r%5000}}},'
                f'"path":"/api/v1/items/{r%100000}","msg":"request handled"}}\n')
            if len(buf) >= 10000:
                f.write("".join(buf).encode()); buf.clear()
        f.write("".join(buf).encode())

if __name__ == "__main__":
    out = sys.argv[1]
    args = sys.argv[2:]
    pn = int(args[args.index("--plain-lines") + 1]) if "--plain-lines" in args else 8_000_000
    jn = int(args[args.index("--jsonl-lines") + 1]) if "--jsonl-lines" in args else 3_000_000
    os.makedirs(out, exist_ok=True)
    plain(os.path.join(out, "plain.log"), pn)
    jsonl(os.path.join(out, "app.jsonl"), jn)
