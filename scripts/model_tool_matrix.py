"""Run repeatable, per-model Bribey tool probes and compare them with a baseline."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import signal
import subprocess
import tempfile
import time


ROOT = Path(__file__).resolve().parents[1]
FIXTURE_REVISION = "bribey-tool-fixtures-v2"
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("models", nargs="+", help="provider names or explicit GGUF paths")
parser.add_argument("--binary", type=Path, help="candidate Bribey executable")
parser.add_argument("--baseline", type=Path, help="baseline Bribey executable; run both on identical fixtures")
parser.add_argument("--baseline-results", type=Path, help="compare with a prior --save-results JSONL file")
parser.add_argument("--save-results", type=Path, help="write individual outcomes as JSONL for future comparisons")
parser.add_argument("--report", type=Path, help="write a JSON summary report")
parser.add_argument("--cpu", action="store_true", help="use CPU for GGUF files")
parser.add_argument("--tool", action="append", help="test only named tools; repeat to select multiple")
parser.add_argument("--runs", type=int, default=1, help="fresh-process repetitions per model/tool (default: 1)")
parser.add_argument("--timeout", type=int, default=120)
args = parser.parse_args()
if args.runs < 1:
    parser.error("--runs must be at least 1")
if args.baseline and args.baseline_results:
    parser.error("choose --baseline or --baseline-results, not both")
binary = args.binary.absolute() if args.binary else ROOT / "target/debug/bribey"

# Each contract has positive and negative controls. The probe hook checks the actual tool result,
# before the model can paraphrase, omit, or invent evidence in its final answer.
cases = {
    "find_references": ({"name": "alpha", "calls_only": True},
                        ["src/a.rs:2", "[possible call]"], ["src/a.rs:1:"]),
    "find_symbol": ({"name": "alpha"}, ["src/a.rs:1"], ["src/b.rs:"]),
    "grep": ({"pattern": "alpha(", "literal": True}, ["src/a.rs:2:"], ["src/b.rs:"]),
    "glob": ({"pattern": "**/*.rs", "here": True, "preview": False},
             ["src/a.rs", "src/b.rs"], ["outside/" ]),
    "tool_search": ({"name": "task"}, ['"name":"task"', '"prompt"'], ["not_a_tool"]),
    "web_search": ({"query": "socket timeout"}, ["https://one.example/", "https://two.example/"], ["https://three.example/"]),
    "web_read": ({"question": "default socket timeout", "urls": ["https://one.example/"]},
                 ["thirty seconds", "Source: https://one.example/"], ["https://two.example/"]),
    "deep_research": ({"question": "default socket timeout", "follow_up": "zero timeout error"},
                      ["Check 2", "thirty seconds", "raises an error", "https://one.example/", "https://two.example/"],
                      ["https://three.example/"]),
    "task": ({"prompt": "Find the caller of alpha and cite the source line.", "max_steps": 2},
             ["src/a.rs:2"], ["src/b.rs:"]),
}
if args.tool:
    unknown = set(args.tool) - cases.keys()
    if unknown:
        parser.error(f"unknown tool: {', '.join(sorted(unknown))}")
    cases = {name: cases[name] for name in dict.fromkeys(args.tool)}

def contract_id(tool, arguments, required, forbidden):
    contract = json.dumps([FIXTURE_REVISION, tool, arguments, required, forbidden], sort_keys=True)
    return hashlib.sha256(contract.encode()).hexdigest()

def probe(executable, model, tool, run_index):
    arguments, required, forbidden = cases[tool]
    with tempfile.TemporaryDirectory(prefix="bribey-probe-") as tmp:
        base = Path(tmp)
        settings, project = base / "settings", base / "project"
        settings.mkdir()
        (project / "src").mkdir(parents=True)
        (project / "src/a.rs").write_text("fn alpha() {}\nfn caller() { alpha(); }\n")
        (project / "src/b.rs").write_text("fn beta() {}\nfn unrelated() { beta(); }\n")
        urls = ["https://one.example/", "https://two.example/"]
        archive = base / "archive.json"
        archive.write_text(json.dumps([
            {"url": urls[0], "title": "Socket", "content": "The default socket timeout is thirty seconds."},
            {"url": urls[1], "title": "Subprocess", "content": "A zero timeout raises an error."},
        ]))
        (settings / "permissions.toml").write_text("".join(
            f'[[rule]]\naction="web"\npattern="{url}"\neffect="allow"\n'
            for url in ["offline-archive", *urls]))
        env = dict(os.environ, BRIBEY_HOME=str(settings), BRIBEY_WEB_ARCHIVE=str(archive))
        env["BRIBEY_TOOL_PROBE"] = json.dumps([tool, required, forbidden])
        route = model
        if model.endswith(".gguf"):
            route = "matrix-gguf"
            config = base / "providers.toml"
            config.write_text(
                f'[[provider]]\nname="{route}"\nwire="gguf"\naccess="local"\n'
                f'model={json.dumps(Path(model).name)}\nmodel_path={json.dumps(str(Path(model).absolute()))}\n'
                f'n_gpu_layers={0 if args.cpu else -2}\nn_ctx=8192\n')
            env["BRIBEY_PROVIDERS"] = str(config)
        output = base / "output.log"
        prompt = (f"Call {tool} with arguments {json.dumps(arguments)} using the tool interface. "
                  "Then report the result. The project contains a small Rust fixture.")
        started = time.monotonic()
        spawn_error = None
        with output.open("w+") as log:
            try:
                proc = subprocess.Popen([str(executable), "chat", "--provider", route], cwd=project, env=env,
                                        stdin=subprocess.PIPE, stdout=log, stderr=subprocess.STDOUT,
                                        text=True, start_new_session=True)
            except OSError as exc:
                proc = None
                spawn_error = f"cannot start Bribey: {exc}"
            timed_out = False
            if proc is not None:
                try:
                    proc.communicate(prompt + "\n/exit\n", timeout=args.timeout)
                except subprocess.TimeoutExpired:
                    timed_out = True
                    os.killpg(proc.pid, signal.SIGKILL)
                    proc.wait()
        events = [json.loads(line) for path in (settings / "events").rglob("*.jsonl")
                  for line in path.read_text().splitlines()]
        calls = [event["ok"] for event in events
                 if event.get("tool") == tool and event.get("event") == "result"]
        verdicts = [event["correct"] for event in events
                    if event.get("tool") == tool and event.get("event") == "probe_result"]
        raw = output.read_text(errors="replace")
        errors = [event["cause"] for event in events if event.get("cause")]
        if spawn_error:
            outcome = "provider_unavailable"
        elif timed_out:
            outcome = "deadline_exceeded"
        elif proc.returncode < 0:
            outcome = "process_signaled"
        elif proc.returncode or "error from " in raw:
            outcome = "turn_failed"
        elif not calls:
            outcome = "tool_not_called"
        elif not any(calls):
            outcome = "tool_rejected"
        elif not verdicts:
            outcome = "correctness_unavailable"
        elif all(verdicts):
            outcome = "fixture_passed"
        else:
            outcome = "wrong_result"
        return {"schema": 2, "fixture_revision": FIXTURE_REVISION, "contract_id": contract_id(tool, arguments, required, forbidden),
                "model": model, "tool": tool, "run": run_index, "binary": str(executable),
                "exit": proc.returncode if proc is not None else None,
                "elapsed_seconds": round(time.monotonic() - started, 2),
                "outcome": outcome, "calls": calls, "correctness": verdicts,
                "errors": [spawn_error] if spawn_error else errors, "output_tail": raw[-1200:]}

def load_baseline(path):
    rows = {}
    for line_number, line in enumerate(path.read_text().splitlines(), 1):
        if not line.strip():
            continue
        try:
            row = json.loads(line)
            key = (row["model"], row["tool"], row["run"])
        except (ValueError, KeyError, TypeError) as exc:
            raise SystemExit(f"invalid baseline row {line_number}: {exc}")
        if key in rows:
            raise SystemExit(f"duplicate baseline row {key}")
        rows[key] = row
    return rows

baseline_rows = load_baseline(args.baseline_results) if args.baseline_results else {}
saved_rows, comparisons = [], []
failed = False
for model in args.models:
    for tool, (arguments, required, forbidden) in cases.items():
        for run_index in range(1, args.runs + 1):
            if args.baseline:
                before = probe(args.baseline.absolute(), model, tool, run_index)
            elif args.baseline_results:
                before = baseline_rows.get((model, tool, run_index))
            else:
                before = None
            candidate = probe(binary, model, tool, run_index)
            saved_rows.append(candidate)
            if before is None:
                record = candidate
                if args.baseline_results:
                    record = {"candidate": candidate, "change": "incomparable", "reason": "baseline row missing"}
                    failed = True
            else:
                if before.get("contract_id") != candidate["contract_id"]:
                    change, reason = "incomparable", "fixture contract differs"
                    failed = True
                elif before.get("outcome") == candidate["outcome"]:
                    change, reason = "unchanged", None
                elif before.get("outcome") == "fixture_passed":
                    change, reason = "regression", None
                    failed = True
                elif candidate["outcome"] == "fixture_passed":
                    change, reason = "improvement", None
                elif before.get("outcome") == "correctness_unavailable" or candidate["outcome"] == "correctness_unavailable":
                    change, reason = "incomparable", "one executable lacks probe instrumentation"
                    failed = True
                else:
                    change, reason = "different_failure", None
                    failed = True
                record = {"baseline": before, "candidate": candidate, "change": change}
                if reason:
                    record["reason"] = reason
            comparisons.append(record)
            print(json.dumps(record, sort_keys=True), flush=True)
            failed |= candidate["outcome"] != "fixture_passed"

if args.save_results:
    args.save_results.parent.mkdir(parents=True, exist_ok=True)
    args.save_results.write_text("".join(json.dumps(row, sort_keys=True) + "\n" for row in saved_rows))
summary = {
    "schema": 2, "fixture_revision": FIXTURE_REVISION, "models": args.models,
    "tools": list(cases), "runs_per_tool": args.runs,
    "outcomes": {outcome: sum(row["outcome"] == outcome for row in saved_rows)
                 for outcome in sorted({row["outcome"] for row in saved_rows})},
    "changes": {change: sum(row.get("change") == change for row in comparisons)
                for change in sorted({row.get("change") for row in comparisons if row.get("change")})},
    "passed": not failed,
}
if args.report:
    args.report.parent.mkdir(parents=True, exist_ok=True)
    args.report.write_text(json.dumps(summary, indent=2) + "\n")
print(json.dumps({"summary": summary}, sort_keys=True), flush=True)
raise SystemExit(int(failed))
