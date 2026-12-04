# Performance report: large files without holding them in memory

Status: **goal met** for regular files. Code base: `1f24974` (before) vs the
commit that adds this report (after).

## 1. The wall

`Buffer` copied every line it read into one heap byte store. Any operation
that needs the end of the input (`G`, `-M`/`-m` totals, a search or filter
that runs to the end, `-N` past the last line read) therefore made the
process's resident memory **≈ 1.09 × the file size** and spent most of its
time copying and page-faulting that memory in:

| 1.1 GB log (8M lines), `G` | before |
|---|---|
| wall time | 947 ms |
| peak RSS | 1196 MB |

So a log larger than the free memory could not be paged to its end, searched
or filtered at all (the process aborts: "memory allocation of … bytes
failed"), and every whole-file step cost ~0.9 s/GB. GNU less 590 on the same
file uses 2 MB (but takes 4.1 s for `G` and 26 s for the search below).

**Target:** for regular files, peak memory proportional to the number of
lines (index only), not to the bytes; no user-visible step slower than
before; same output (parity, tests).

**Primary metrics:** peak RSS and wall time of whole-file steps on the
scenarios below. **Constraint metrics:** first-screen latency, per-keystroke
draw latency, repeated scans of an already-read file, pipe input, tests,
parity (40/40), feature probe (22/22).

## 2. What changed

1. **Indexed regular files** (`src/buffer.rs`). A regular file keeps only one
   `u64` end offset per line; a line's bytes are read back with `pread`
   through a 16 × 256 KiB LRU block cache. Newlines are found with `memchr`
   over 256 KiB reads (the first read is 16 KiB, doubling, so opening a file
   reads little). Non-seekable inputs (stdin, FIFOs, `/dev/fd/N`) keep the
   previous in-memory store. `Buffer::line` now takes `&mut self` (it may
   fill the cache); call sites were adjusted.
2. **Run-based scans** (`Buffer::scan_forward` / `scan_backward`). Search,
   filter fill and sorted-view construction read whole-line runs of 256 KiB
   into a reused buffer instead of looking up the cache per line.
3. **Candidate regex per run** (`search::candidate_regex`). For a positive
   regex search or `&` filter, the pattern is compiled once more in
   multi-line mode and run over a whole run; only lines where it finds a
   match are checked with the original line-by-line test, so the result is
   identical by construction. Patterns whose meaning would change between one
   line and a run (`\A`, `\z`, `(?-m)^…`, CRLF anchors; detected from the
   parsed HIR) and runs that are not valid UTF-8 fall back to visiting every
   line. A bug found by the new oracle test (an empty match at the end of an
   unterminated last line) was fixed before measuring.
4. Reused read buffers are not zero-filled again (a 10 % memset in the
   profile).

## 3. Measurement conditions

- Machine: 4 vCPU cloud container, 16 GB RAM, Linux 6.18, rustc 1.97,
  `cargo build --release` (profile in `Cargo.toml`).
- Fixtures: `bench/e2e/gen_fixtures.py` — `plain.log` 1,099,550,996 B /
  8,000,000 app-log lines (~137 B), `app.jsonl` 490,179,713 B / 3,000,000
  lines (~163 B). Deterministic. Files are in the page cache (warm) for both
  binaries; runs are interleaved before/after, 5 runs each, fresh process per
  run.
- Driver: `bench/e2e/e2e.py` — real pty 160×48, time from writing the keys to
  the step's marker appearing on the terminal; peak RSS = `VmHWM` of the pager.
- Micro-benchmarks: `src/bench.rs` (`make bench`), `taskset -c 2`, two
  interleaved rounds.

## 4. Results (end to end, median [min–max], n = 5)

| Scenario (step measured) | before | after | change |
|---|---|---|---|
| open 1.1 GB log: first screen | 3.0 [2.8–8.9] ms | 2.8 [2.7–6.4] ms | same |
| `G` to end | 947 [818–1403] ms | 253 [246–275] ms | 3.7× faster |
| `/needle` near the end (from top) | 1261 [1132–1311] ms | 397 [351–403] ms | 3.2× faster |
| `G`, `g`, then `/needle` (file already read) | 354 [323–384] ms | 233 [200–255] ms | 1.5× faster |
| `&ERROR` first screen | 8.6 [7.5–8.7] ms | 7.0 [5.9–7.3] ms | same/faster |
| `&ERROR` then `G` | 1180 [1046–1207] ms | 385 [369–395] ms | 3.1× faster |
| `-N`, `G` | 912 [818–979] ms | 252 [239–259] ms | 3.6× faster |
| `-M` first screen (needs totals) | 906 [844–930] ms | 258 [230–305] ms | 3.5× faster |
| JSONL `&.status >= 500` then `G` | 968 [809–1112] ms | 607 [595–649] ms | 1.6× faster |
| JSONL `G` | 388 [336–459] ms | 115 [108–130] ms | 3.4× faster |
| JSONL selector search over the already-read file | 567 [465–645] ms | 596 [557–635] ms | **+5 % (ranges overlap)** |
| JSONL table view, `G` | 388 [374–435] ms | 136 [108–155] ms | 2.8× faster |
| `cat 1.1 GB log \| rless`, `G` | 1456 [1311–1563] ms | 1020 [948–1022] ms | 1.4× faster |

Peak RSS after the scenario:

| Input | before | after |
|---|---|---|
| 1.1 GB plain log (any whole-file step) | 1196–1197 MB | 65–70 MB |
| 490 MB JSONL | 530 MB | 27–32 MB |
| 1.1 GB through a pipe | 1197 MB | 1197 MB (unchanged: a pipe cannot be re-read) |

Under a 300 MB address-space limit (`E2E_AS_LIMIT_MB=300`, `plain_search_end`):
before aborts with `memory allocation of 295698432 bytes failed`; after finds
the match in 411 ms with 67 MB peak RSS. In practice: a log the size of the
machine's free memory, or larger, can now be opened, paged to the end, searched
and filtered; memory is ~8 bytes per line (64 MB per 8M lines) plus ≤ 4 MB of
cache and 0.5 MB of read buffers.

Micro-benchmarks (`make bench`, p50, two rounds):

| Bench | before | after |
|---|---|---|
| buffer_full_read_1m | 77–84 ms | 16–18 ms |
| search_forward_regex_1m (already read) | 28–35 ms | 29–30 ms |
| search_backward_near_top_1m (fresh buffer) | 5.2–5.9 µs | 4.0–4.3 µs |
| render_window_plain_x1000 | 5.3–6.3 ms | 5.3–6.7 ms |
| draw_scroll_plain_x500 | 6.8–8.7 ms | 6.8–8.7 ms |
| filter_regex_draw_200k | 8.9–9.5 µs | 10.3–10.7 µs |
| tabular_draw_x200 | 10.2–11.3 ms | 11.4–11.5 ms |
| structured_search_200k (already read) | 22.2 ms | 27.2–27.6 ms (**+23 %**) |

`search_forward_regex_1m` now passes the candidate regex as the pager does;
before and after each run their own pager's search path for the same query
and result.

## 5. Costs and trade-offs

- **Re-reading instead of holding.** A scan of a file that was already read
  now copies its bytes from the page cache again (kernel `pread` copy; user
  instruction counts are equal, 2.74 G vs 2.78 G in callgrind). This is why a
  structured (selector) scan over an already-read file is ~+5 % end to end and
  +23 % in the 200k-line micro-benchmark. Regex searches and filters are not
  affected because the candidate regex skips non-matching lines.
- **Page cache, not RSS.** File bytes now live in the kernel page cache (shared,
  evictable) instead of private heap. If the page cache is evicted (file much
  larger than RAM), scans read from disk — as GNU less does.
- **Live files.** Lines are read when shown, so a file rewritten in place (not
  appended) while being viewed shows its current bytes, as in less; before,
  lines already read kept their old bytes. Truncation under the pager yields
  short/empty lines, never a crash (test
  `a_file_truncated_under_the_pager_yields_short_lines_not_a_crash`); follow
  mode still detects truncation/rotation and re-reads. Appends are unaffected.
- **Complexity.** `buffer.rs` gains a second store, a block cache and run scans
  (~400 lines); two direct dependencies (`memchr`, `regex-syntax`) that were
  already in the lockfile.

## 6. Correctness checks

- `make check`: fmt, clippy `-D warnings`, 162 tests pass (was 154), scenario
  validation OK.
- New tests: round trip of every line/offset across tiny scan/block sizes and
  access orders; laziness on a large file; truncation; FIFO path; follow mode
  across scan reads; candidate-regex scans vs a line-by-line oracle for 27
  patterns (anchors, `\b`, case folding, empty matches, cross-line classes,
  invalid UTF-8, CRLF, `\A`/`\z`, `(?x)` comments) × both directions × start
  lines × counts × 3 block sizes; filtered views vs the oracle.
- `make parity`: 40/40 against the captured GNU less baseline.
- `docs/fvi/fvi_probe.py`: 22/22 end-to-end feature tasks.

## 7. Remaining limits / next bottlenecks

- Pipes still hold all input in memory (needed to scroll back; spilling to a
  temp file would be the next step for multi-GB pipes).
- Whole-file steps are now bound by one sequential pass: indexing ~0.23 s/GB;
  regex search ~0.15 s/GB more; selector filters by JSON field parsing
  (~0.2 µs/line, `simd::scan_json_line`, 55 % of instructions).
- Line index is 8 B/line; a compact (base + u32 delta) index would halve it.
- Pre-existing, not changed: on a file of long wrapping lines, `G` shows `:`
  rather than `(END)` on the last screen (before and after alike).
- Not measured: cold page cache / slow disks, network filesystems, Windows.

## 8. Method notes (rules kept for next time)

| Observed problem | Rule (trial → status) |
|---|---|
| Earlier rounds tuned micro-benchmarks; the real limit (memory = file size) only showed in a pty run on a GB-scale file. | Before tuning, run the user flow end to end at realistic data sizes and record peak RSS with time. → adopted; it found the wall in the first measurement. |
| A micro-benchmark called the search without the candidate regex the app uses, making the change look 50 % slower. | A benchmark must call the same entry point, with the same arguments, as the app. → adopted. |
| Wall-time noise between runs (±15 %) hid a 4 ms effect. | Compare with callgrind instruction counts when wall time is ambiguous, and attribute the rest (syscalls/copies) explicitly. → adopted. |
| An optimisation with subtle semantics (multi-line regex) had an edge-case bug. | Every semantic shortcut gets an exhaustive oracle test against the plain path before any timing. → adopted; it caught the bug. |
| A scenario timed out for 10 minutes on a marker that never appeared. | Smoke-test new e2e scenarios with one run and a short timeout before batch runs. → adopted. |
