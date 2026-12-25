#!/usr/bin/env python3
"""Read-only aggregate over run traces (tool-call-efficiency D5).

Counts tool calls, placeholder bash calls (echo/true/pwd/ls/date/sleep with a
tiny result), large gdrive read_file results, and compactions: done, failed
and skipped for too little to summarize, by trigger, with the summary length
and output tokens (compaction-summary-size D3; older lines have no length). Prints counts only, never
message text; a placeholder command is shown only when it is <= 40 chars.

Usage:
  python3 -I scripts/trace-stats.py <data_dir>/runs [--since YYYY-MM-DD]

Prod (the VM mounts the repo read-only at the same path):
  limactl shell agents-prod -- sudo -u agents python3 -I \
    <repo>/scripts/trace-stats.py /var/lib/agents/data/runs --since 2026-11-21

--since keeps runs whose trace day directory (runs/<tenant>/<agent>/<day>/)
is on or after that day.
"""
import collections
import json
import pathlib
import re
import sys

args = sys.argv[1:]
since = None
if "--since" in args:
    i = args.index("--since")
    since = args[i + 1] if i + 1 < len(args) else ""
    del args[i : i + 2]
if len(args) != 1 or (since is not None and not re.fullmatch(r"\d{4}-\d{2}-\d{2}", since)):
    sys.exit("usage: trace-stats.py <runs dir> [--since YYYY-MM-DD]")
root = pathlib.Path(args[0])
TRIVIAL = re.compile(r"^\s*(echo\b|true\b|:|pwd\b|date\b|whoami\b|ls\b|sleep\b)")

runs = 0
tool_calls = collections.Counter()
bash_total = 0
bash_trivial = collections.Counter()
bash_trivial_runs = set()
reads = []  # (bytes, had_match, had_range)
read_runs_with_full_after_match = 0
big_read_followup_cw = []  # cache_write of the model call after a >10KB read
compactions = collections.Counter()  # (trigger, "ok" | "failed" | "skipped")
summary_chars = []
compaction_output = 0

for f in sorted(root.rglob("*.jsonl")):
    if since and f.parent.name < since:
        continue
    events = []
    for line in f.read_text(errors="replace").splitlines():
        try:
            events.append(json.loads(line))
        except ValueError:
            pass
    if not events:
        continue
    runs += 1
    saw_match = False
    full_after_match = False
    pending_big = False
    for e in events:
        if e.get("ev") == "compaction":
            compactions[(e.get("trigger", "threshold"), "ok" if e.get("ok") else "failed")] += 1
            compaction_output += sum(a.get("output", 0) for a in e.get("attempts") or [])
            if e.get("summary_chars") is not None:
                summary_chars.append(e["summary_chars"])
        elif e.get("ev") == "compaction_skipped":
            compactions[(e.get("trigger", "?"), "skipped")] += 1
        if e.get("ev") == "model_call":
            if pending_big:
                a = (e.get("attempts") or [{}])[-1]
                big_read_followup_cw.append(a.get("cache_write", 0))
                pending_big = False
        if e.get("ev") != "tool":
            continue
        name = e.get("name", "")
        tool_calls[name] += 1
        try:
            inp = json.loads(e.get("input_excerpt") or "{}")
        except ValueError:
            inp = {}
        if name == "bash":
            bash_total += 1
            cmd = str(inp.get("command", e.get("input_excerpt", "")))
            if TRIVIAL.match(cmd) and e.get("result_bytes", 0) <= 64:
                bash_trivial[cmd if len(cmd) <= 40 else cmd.split()[0] + " ..."] += 1
                bash_trivial_runs.add(f.stem)
        if name.endswith("read_file"):
            has_match = bool(inp.get("match"))
            has_range = bool(inp.get("range") or inp.get("offset") or inp.get("limit"))
            b = e.get("result_bytes", 0)
            reads.append((b, has_match, has_range))
            if has_match:
                saw_match = True
            elif saw_match and b > 10_000:
                full_after_match = True
            if b > 10_000:
                pending_big = True
    if full_after_match:
        read_runs_with_full_after_match += 1

print(f"runs with trace: {runs}")
print("tool calls:", dict(tool_calls.most_common()))
print(f"bash calls: {bash_total}; trivial (echo/true/pwd/ls/date..., result<=64B): "
      f"{sum(bash_trivial.values())} in {len(bash_trivial_runs)} runs")
for cmd, n in bash_trivial.most_common(15):
    print(f"   {n:4d}  {cmd}")
if reads:
    sizes = sorted(b for b, _, _ in reads)
    def pct(p):
        return sizes[min(len(sizes) - 1, int(len(sizes) * p))]
    print(f"read_file calls: {len(reads)}; bytes p50={pct(.5)} p90={pct(.9)} max={sizes[-1]}")
    big = [r for r in reads if r[0] > 10_000]
    print(f"  >10KB: {len(big)} (with match {sum(1 for r in big if r[1])}, "
          f"range/offset/limit only {sum(1 for r in big if r[2] and not r[1])}, "
          f"unscoped {sum(1 for r in big if not r[1] and not r[2])})")
    print(f"  match returned 0-1 rows (<600B): {sum(1 for r in reads if r[1] and r[0] < 600)} "
          f"of {sum(1 for r in reads if r[1])} match reads")
    print(f"  runs with a >10KB non-match read after a match read: {read_runs_with_full_after_match}")
    if big_read_followup_cw:
        print(f"  cache_write on the call after a >10KB read: avg "
              f"{sum(big_read_followup_cw) // len(big_read_followup_cw)} tokens")
if compactions:
    print("compactions:", ", ".join(
        f"{t}/{k}={n}" for (t, k), n in sorted(compactions.items())))
    print(f"  compaction output tokens: {compaction_output}")
    if summary_chars:
        sc = sorted(summary_chars)
        print(f"  summary chars: n={len(sc)} p50={sc[len(sc) // 2]} max={sc[-1]}")
    else:
        print("  summary chars: none recorded (traces before compaction-summary-size)")
