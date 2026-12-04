#!/usr/bin/env python3
"""End-to-end latency/memory driver for rless (or any less-like pager).

Runs the pager on a real pseudo-terminal, types keys, and times each step
from the moment the keys are written until the terminal output shows the
step's completion marker (ANSI-stripped text). After each step it records
the pager's peak RSS (VmHWM) and CPU time (utime+stime) from /proc.

usage: e2e.py BIN SCENARIO FIXTURE_DIR [--reps N] [--cols C --rows R]
prints one JSON object per repetition.
"""
import fcntl, json, os, pty, re, select, signal, struct, sys, termios, time

ANSI = re.compile(rb"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b[()][0-9A-Za-z]|\x1b[=>78]|\x1b\][^\x07]*\x07")

def scenarios(fx):
    plain = os.path.join(fx, "plain.log")
    jsonl = os.path.join(fx, "app.jsonl")
    return {
        # open a 1.1 GB log, see the first screen, jump to the end
        "plain_open_G": dict(argv=[plain], steps=[
            ("first_screen", b"", rb"plain\.log"),
            ("G_end", b"G", rb"\(END\)"),
        ]),
        # search for a token near the end of the file from the first screen
        "plain_search_end": dict(argv=[plain], steps=[
            ("first_screen", b"", rb"plain\.log"),
            ("search_needle", b"/needle-7f3a\r", rb"needle-7f3a msg"),
        ]),
        # search again in a file already read to its end (G, then g, then /)
        "plain_G_g_search": dict(argv=[plain], steps=[
            ("first_screen", b"", rb"plain\.log"),
            ("G_end", b"G", rb"\(END\)"),
            ("g_top", b"g", rb"00:00:01\.334Z"),
            ("search_needle", b"/needle-7f3a\r", rb"needle-7f3a msg"),
        ]),
        # JSON lines: structured search for a value near the end, then n
        "jsonl_selector_search": dict(argv=[jsonl], steps=[
            ("first_screen", b"", rb"app\.jsonl"),
            ("search_first", b"/.status >= 500\r", rb'"status":500'),
            # long JSON lines wrap; the last line's content marks the end
            ("G_end", b"G", rb"items/66859"),
            ("g_top", b"g", rb"00:00:01Z"),
            ("search_again", b"/.latency_ms == 9999\r", rb"Pattern not found"),
        ]),
        # filter to ERROR lines, then jump to the end of the filtered view
        "plain_filter_G": dict(argv=[plain], steps=[
            ("first_screen", b"", rb"plain\.log"),
            ("filter_first", b"&ERROR\r", rb"Filter: &ERROR"),
            ("filter_G_end", b"G", rb"\(END\)"),
        ]),
        # pipe: cat file | rless, then G
        "pipe_open_G": dict(argv=[], stdin_file=plain, steps=[
            ("first_screen", b"", rb"^.*2026-08-23T00:00:2"),
            ("G_end", b"G", rb"\(END\)"),
        ]),
        # JSON lines: structured filter, then G
        "jsonl_selector_G": dict(argv=[jsonl], steps=[
            ("first_screen", b"", rb"app\.jsonl"),
            ("filter_first", b"&.status >= 500\r", rb"Filter: &\.status"),
            ("filter_G_end", b"G", rb"\(END\)"),
        ]),
        # JSON lines: table view, then G
        "jsonl_table_G": dict(argv=[jsonl], steps=[
            ("first_screen", b"", rb"app\.jsonl"),
            ("table", b"c", rb"request handled"),
            ("G_end", b"G", rb"\(END\)"),
        ]),
        # -N line numbers, G (line count needed for numbering the end)
        "plain_N_G": dict(argv=["-N", plain], steps=[
            ("first_screen", b"", rb"plain\.log"),
            ("G_end", b"G", rb"\(END\)"),
        ]),
        # long prompt with percent (-M) then G
        "plain_M_G": dict(argv=["-M", plain], steps=[
            ("first_screen", b"", rb"plain\.log"),
            ("G_end", b"G", rb"\(END\)"),
        ]),
    }

def proc_stats(pid):
    try:
        with open(f"/proc/{pid}/status") as f:
            st = f.read()
        hwm = int(re.search(r"VmHWM:\s+(\d+)", st).group(1))
        rss = int(re.search(r"VmRSS:\s+(\d+)", st).group(1))
        with open(f"/proc/{pid}/stat") as f:
            fields = f.read().rsplit(")", 1)[1].split()
        tick = os.sysconf("SC_CLK_TCK")
        cpu = (int(fields[11]) + int(fields[12])) / tick
        return hwm, rss, cpu
    except Exception:
        return None, None, None

def run_once(binary, sc, cols, rows, timeout):
    pid, fd = pty.fork()
    if pid == 0:
        fcntl.ioctl(1, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
        if os.environ.get("E2E_AS_LIMIT_MB"):
            # Cap the pager's address space, to show what fits in a memory budget.
            import resource
            lim = int(os.environ["E2E_AS_LIMIT_MB"]) << 20
            resource.setrlimit(resource.RLIMIT_AS, (lim, lim))
        env = {k: v for k, v in os.environ.items() if not k.startswith("LESS")}
        env.update(TERM="xterm-256color", LANG="C.UTF-8", LESSHISTFILE="-")
        if sc.get("stdin_file"):
            r, w = os.pipe()
            if os.fork() == 0:
                os.dup2(w, 1); os.close(r); os.close(w)
                os.execvp("cat", ["cat", sc["stdin_file"]])
            os.dup2(r, 0); os.close(r); os.close(w)
        os.execv(binary, [binary] + sc["argv"])
    out = {"steps": {}}
    t0 = time.perf_counter()
    buf = b""
    try:
        for name, keys, marker in sc["steps"]:
            if keys:
                buf = b""
                ts = time.perf_counter()
                os.write(fd, keys)
            else:
                ts = t0
            pat = re.compile(marker, re.M)
            done = False
            while not done:
                left = timeout - (time.perf_counter() - ts)
                if left <= 0:
                    raise TimeoutError(f"{name}: marker {marker!r} not seen; tail={ANSI.sub(b'', buf)[-300:]!r}")
                r, _, _ = select.select([fd], [], [], left)
                if not r:
                    continue
                try:
                    chunk = os.read(fd, 1 << 16)
                except OSError:  # the pager exited (EIO on the pty)
                    chunk = b""
                if not chunk:
                    raise EOFError(f"{name}: pager exited; tail={ANSI.sub(b'', buf)[-300:]!r}")
                buf += chunk
                if pat.search(ANSI.sub(b"", buf)):
                    done = True
            elapsed = time.perf_counter() - ts
            hwm, rss, cpu = proc_stats(pid)
            out["steps"][name] = {"wall_ms": round(elapsed * 1000, 1), "hwm_kb": hwm, "rss_kb": rss, "cpu_s": cpu}
        os.write(fd, b"q")
        deadline = time.time() + 10
        while time.time() < deadline:
            p, status = os.waitpid(pid, os.WNOHANG)
            if p:
                break
            try:
                select.select([fd], [], [], 0.05) and os.read(fd, 1 << 16)
            except OSError:
                pass
        else:
            os.kill(pid, signal.SIGKILL); os.waitpid(pid, 0)
    except BaseException:
        os.kill(pid, signal.SIGKILL); os.waitpid(pid, 0)
        raise
    finally:
        os.close(fd)
    return out

def main():
    a = sys.argv[1:]
    binary, name, fx = a[0], a[1], a[2]
    reps = int(a[a.index("--reps") + 1]) if "--reps" in a else 5
    cols = int(a[a.index("--cols") + 1]) if "--cols" in a else 160
    rows = int(a[a.index("--rows") + 1]) if "--rows" in a else 48
    timeout = float(a[a.index("--timeout") + 1]) if "--timeout" in a else 120
    sc = scenarios(fx)[name]
    for i in range(reps):
        res = run_once(binary, sc, cols, rows, timeout)
        res.update(scenario=name, rep=i, bin=binary)
        print(json.dumps(res), flush=True)

if __name__ == "__main__":
    main()
