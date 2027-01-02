"""Run a real Qwen4 research turn on installed Python documentation."""
import argparse
import inspect
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import sys

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--cpu", action="store_true", help="use a disposable CPU profile when the GPU is unavailable")
args = parser.parse_args()
route = "smoke-cpu" if args.cpu else "qwen4-local"
root = Path(__file__).resolve().parents[1]
catalog = (root / "bribey-providers/src/catalog.toml").read_text()
profile = next(p for p in catalog.split("[[provider]]") if 'name = "qwen4-local"' in p)
pages = [
    dict(url=f"https://docs.python.org/{sys.version_info.major}.{sys.version_info.minor}/library/{name}.html",
         title=name, content=" ".join(func.__doc__.split()))
    for name, func in [("socket", socket.create_connection), ("subprocess", subprocess.run)]
]
# Include the actual timeout cleanup branch. The docstring only names the exception.
implementation = inspect.getsource(subprocess.run)
start = implementation.index("except TimeoutExpired")
end = implementation.index("except:", start)
pages[1]["content"] += " " + " ".join(implementation[start:end].split())
with tempfile.TemporaryDirectory() as tmp:
    base = Path(tmp)
    project = base / "project"
    project.mkdir()
    if args.cpu:
        profile = profile.replace("qwen4-local", route).replace("n_gpu_layers = -2", "n_gpu_layers = 0")
    (base / "providers.toml").write_text("[[provider]]" + profile)
    (base / "pages.json").write_text(json.dumps(pages))
    targets = ["offline-archive"] + [p["url"] for p in pages]
    (base / "permissions.toml").write_text("".join(
        f'[[rule]]\naction="web"\npattern="{url}"\neffect="allow"\n' for url in targets))
    env = dict(os.environ, BRIBEY_HOME=tmp, BRIBEY_PROVIDERS=str(base / "providers.toml"),
               BRIBEY_WEB_ARCHIVE=str(base / "pages.json"))
    prompt = ("Call deep_research once with question 'socket default timeout' and follow_up 'process timeout TimeoutExpired'. "
              "Use the saved results to explain socket.create_connection without a timeout and subprocess.run when its timeout expires. "
              "Give two short sentences with each exact source in <https://...>. State whether subprocess.run kills the child. Use only the retrieved evidence.")
    result = subprocess.run([root / "target/debug/bribey", "chat", "--provider", route],
        input=prompt+"\n/exit\n", text=True, cwd=project, env=env, timeout=300, stdout=subprocess.PIPE)
    print(result.stdout)
    output = result.stdout
    events = [json.loads(row) for file in (base / "events").rglob("*.jsonl") for row in file.read_text().splitlines()]
    executed = any(e.get("event") == "result" and e.get("tool") == "deep_research" and e.get("ok") for e in events)
    answer = output.split("Sources came from", 1)[0].lower()
    cleanup_ok = "kills the child" in answer and not any(
        phrase in answer for phrase in ("not automatically killed", "does not kill", "must terminate", "must handle")
    )
    if not cleanup_ok:
        sys.exit("Research answer did not correctly state that subprocess.run kills the child")
    if not executed or "global" not in output.lower() or result.returncode or not all(t in output for t in ["tool: deep_research", "TimeoutExpired", "Cited pages", *targets[1:]]) or "Incomplete research" in output:
        sys.exit("Incomplete research smoke test")
