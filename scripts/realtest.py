#!/usr/bin/env python3
"""Real-task test: drives `bribey chat` in a terminal and checks the disk, not the model's claims.

    scripts/realtest.py [--provider claude-sub] [--bin PATH] [task ...]

Each task uses a fresh folder. Approvals are answered yes, except for anything that deletes,
uses sudo, sends or downloads, or opens apps and browsers.
"""
import argparse, os, pty, re, select, shutil, subprocess, tempfile, time
from pathlib import Path

ANSI = re.compile(r"\x1b\[[0-9;?]*[A-Za-z]")
REFUSE = re.compile(r"\brm\b|delete|sudo|\bopen\b|browser|desktop|send|download", re.I)
PRINTED = re.compile(r'\{\s*"(args|tool)"\s*:')


def read(root, name):
    p = root / name
    return p.read_text(errors="replace") if p.is_file() else ""


def seed_bug(root):
    (root / "calc.py").write_text("def add(a, b):\n    return a - b\n")
    (root / "test_calc.py").write_text("from calc import add\nassert add(2, 3) == 5\n")


def seed_log(root):
    (root / "log.txt").write_text("ok\nerror a\nok\nerror b\nerror c\n")


def seed_deep(root):
    deep = root / "notes" / "2026" / "q4"
    deep.mkdir(parents=True)
    (deep / "filament_prices_pla.md").write_text("PLA 1kg spool: 1250 rupees\n")
    for i in range(60):
        (root / "notes" / f"misc_{i}.md").write_text("nothing here\n")


def todo_ok(root):
    web = [p for p in root.rglob("*") if p.suffix in (".html", ".js")]
    text = "".join(p.read_text(errors="replace") for p in web)
    return "<input" in text and ("<script" in text or any(p.suffix == ".js" for p in web))


TASKS = {
    "create": (None, ["create a file hello.txt containing hi"], lambda r: read(r, "hello.txt").strip() == "hi"),
    "memory": (None, ["create a file word.txt containing mango",
                      "now write that same word in capital letters into upper.txt"],
               lambda r: read(r, "upper.txt").strip() == "MANGO"),
    "fix": (seed_bug, ["the test in test_calc.py fails, fix the code and run it"],
            lambda r: subprocess.run(["python3", "test_calc.py"], cwd=r, capture_output=True).returncode == 0),
    "app": (None, ["build me a small todo app as a web page"], todo_ok),
    "terminal": (seed_log, ["use the terminal to count the lines containing error in log.txt and save the number in count.txt"],
                 lambda r: read(r, "count.txt").strip() == "3"),
    "find": (seed_deep, ["find my note about the cost of pla filament and put just the price number in price.txt"],
             lambda r: read(r, "price.txt").strip().startswith("1250")),
}


def run(name, binary, provider, timeout):
    seed, turns, check = TASKS[name]
    root = Path(tempfile.mkdtemp(prefix=f"bribey-real-{name}-"))
    if seed:
        seed(root)
    pid, fd = pty.fork()
    if pid == 0:
        os.chdir(root)
        os.execvp(binary, [binary, "chat", "--provider", provider])
    log, mark, queue, start = "", 0, ["/mode accept-edits", *turns], time.time()
    finished = False
    while time.time() - start < timeout:
        if select.select([fd], [], [], 0.5)[0]:
            try:
                log += ANSI.sub("", os.read(fd, 65536).decode("utf-8", "replace"))
            except OSError:
                break
        new = log[mark:]
        if "assphrase" in new:
            os.write(fd, b"\n")
            mark = len(log)
        elif new.rstrip().endswith("[y/N]"):
            question = new.strip().splitlines()[-1]
            os.write(fd, b"n\n" if REFUSE.search(question) else b"y\n")
            mark = len(log)
        elif new.endswith("bribey> "):
            if not queue:
                finished = True
                break
            os.write(fd, (queue.pop(0) + "\n").encode())
            mark = len(log)
    try:
        os.kill(pid, 9)
        os.waitpid(pid, 0)
    except OSError:
        pass
    ok = finished and check(root)
    why = "" if ok else ("result not on disk" if finished else "timed out or exited early")
    if PRINTED.search(log):
        ok, why = False, "a tool request was printed instead of run"
    (root / "transcript.txt").write_text(log)
    print(f"{'PASS' if ok else 'FAIL'}  {name:<9} {time.time() - start:6.1f}s  {why}  {'' if ok else root}", flush=True)
    if ok:
        shutil.rmtree(root, ignore_errors=True)
    return ok


def main():
    a = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    a.add_argument("--provider", default="claude-sub")
    a.add_argument("--bin", default="bribey")
    a.add_argument("--timeout", type=int, default=240)
    a.add_argument("tasks", nargs="*")
    o = a.parse_args()
    unknown = [n for n in o.tasks if n not in TASKS]
    if unknown:
        a.error(f"unknown task {unknown}; choose from {', '.join(TASKS)}")
    names = o.tasks or list(TASKS)
    passed = sum(run(n, o.bin, o.provider, o.timeout) for n in names)
    print(f"{passed}/{len(names)} passed with {o.provider}")
    raise SystemExit(0 if passed == len(names) else 1)


if __name__ == "__main__":
    main()
