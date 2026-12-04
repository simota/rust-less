# End-to-end benchmarks

`e2e.py` runs the pager on a real pseudo-terminal (160x48, `TERM=xterm-256color`),
types keys, and times each step from the moment the keys are written until the
ANSI-stripped terminal output shows the step's completion marker. After each
step it reads the pager's peak RSS (`VmHWM`) and CPU time from `/proc`.

```sh
python3 bench/e2e/gen_fixtures.py /tmp/fx          # 1.1 GB plain.log (8M lines), 490 MB app.jsonl (3M lines)
python3 bench/e2e/compare.py /tmp/fx 5 plain_open_G,plain_search_end old=/path/old new=target/release/rless
E2E_AS_LIMIT_MB=300 python3 bench/e2e/e2e.py target/release/rless plain_search_end /tmp/fx --reps 1
make bench-e2e                                      # all scenarios on the current build
```

`compare.py` interleaves the binaries (A, B, A, B, ...) and prints the median
and [min-max] per step; raw runs are appended to `results.jsonl` (or `$E2E_RESULTS`).
Fixtures are deterministic (fixed LCG seeds). Scenarios: see `scenarios()` in `e2e.py`.
