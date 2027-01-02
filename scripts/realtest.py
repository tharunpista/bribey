#!/usr/bin/env python3
"""Real-task test: drives `bribey chat` in a terminal and checks the disk, not the model's claims.

    scripts/realtest.py [--provider claude-sub] [--bin PATH] [task ...]

Each task uses a fresh folder. Approvals are answered yes, except for anything that deletes,
uses sudo, sends or downloads, reaches outside the task's folder, or opens apps and browsers. Notes, logs and
undo copies go to a throwaway settings folder, never to the user's.
"""
import argparse, os, pty, re, select, shutil, subprocess, tempfile, time, urllib.request
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

ANSI = re.compile(r"\x1b\[[0-9;?]*[A-Za-z]")
REFUSE = re.compile(r"\brm\b|delete|sudo|\bopen\b|browser|desktop|send|download", re.I)
PRINTED = re.compile(r'\{\s*"(args|tool)"\s*:|<tool>|<tool_call>|<function=')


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


def seed_modules(root):
    (root / "src").mkdir()
    for i in range(40):
        (root / "src" / f"mod_{i}.py").write_text(f"import mod_{(i + 1) % 40}\nLIMIT = None\n")
    (root / "src" / "mod_23.py").write_text("RETRY_CEILING = 17  # tries before a job is given up\n")


def rust_ok(root):
    with urllib.request.urlopen("https://github.com/rust-lang/rust/releases/latest", timeout=20) as page:
        return used(root, "web") and read(root, "rust.txt").strip() == page.url.rsplit("/", 1)[1]


def used(root, tool):
    return f"tool: {tool} " in read(root, "transcript.txt")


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
    "web": (None, ["look up the version number of the latest stable Rust release on the web and put only the number in rust.txt"], rust_ok),
    "todo": (None, ["keep a task list while you do this: make a.txt containing A, then b.txt containing B, then c.txt containing C"],
             lambda r: [read(r, f"{n}.txt").strip() for n in "abc"] == list("ABC") and "plan: 3 of 3 done" in read(r, "transcript.txt")),
    "ask": (None, ["ask me which colour I want, then write only that colour into colour.txt"],
            lambda r: used(r, "ask") and read(r, "colour.txt").strip().lower() == "teal"),
    "task": (seed_modules, ["use your task helper to find out how many times a job is tried before it is given up in this code, then write just that number to tries.txt"],
             lambda r: used(r, "task") and read(r, "tries.txt").strip() == "17"),
}


def run(name, binary, provider, timeout):
    """A terminal for stdin (so approvals can be answered) and a pipe for stdout (so chat stays in line mode)."""
    seed, turns, check = TASKS[name]
    root = Path(tempfile.mkdtemp(prefix=f"bribey-real-{name}-"))
    if seed:
        seed(root)
    home = tempfile.mkdtemp(prefix="bribey-real-home-")
    master, slave = pty.openpty()
    p = subprocess.Popen(["setsid", "--ctty", "--wait", binary, "chat", "--provider", provider],
                         cwd=root, stdin=slave, stdout=subprocess.PIPE, stderr=slave, start_new_session=True,
                         env={**os.environ, "BRIBEY_HOME": home})
    os.close(slave)
    out, tty, seen_out, seen_tty = "", "", 0, 0
    queue, start, finished = ["/mode accept-edits", *turns], time.time(), False

    def send(text):
        os.write(master, (text + "\n").encode())

    while time.time() - start < timeout and p.poll() is None and not finished:
        for fd in select.select([p.stdout.fileno(), master], [], [], 0.5)[0]:
            try:
                data = ANSI.sub("", os.read(fd, 65536).decode("utf-8", "replace"))
            except OSError:
                data = ""
            if fd == master:
                tty += data
            else:
                out += data
        if "assphrase" in tty[seen_tty:]:
            seen_tty = len(tty)
            send("")
        elif tty[seen_tty:].rstrip().endswith("[y/N]"):
            question = tty[seen_tty:].strip()
            seen_tty = len(tty)
            # The body of an edit follows its question, so only "outside" is looked for in all of it.
            send("n" if "outside the project" in question or REFUSE.search(question.splitlines()[-1]) else "y")
        elif out[seen_out:].endswith("answer> "):
            seen_out = len(out)
            send("teal")
        # An empty input line reprints the prompt alone; that is not the end of a turn.
        elif out[seen_out:].endswith("bribey> ") and (not seen_out or out[seen_out:].replace("bribey> ", "").strip()):
            seen_out = len(out)
            if queue:
                send(queue.pop(0))
            else:
                finished = True
    exited = p.poll() is not None and not finished
    if not exited:
        send("/exit")
        try:
            p.wait(5)
        except subprocess.TimeoutExpired:
            subprocess.run(["pkill", "-KILL", "-P", str(p.pid)], check=False)
            p.kill()
            p.wait()
    os.close(master)
    shutil.rmtree(home, ignore_errors=True)
    (root / "transcript.txt").write_text(out + "\n--- terminal ---\n" + tty)
    ok = finished and check(root)
    why = "" if ok else "result not on disk" if finished else "exited early" if exited else "timed out"
    if PRINTED.search(out):
        ok, why = False, "a tool request was printed instead of run"
    print(f"{'PASS' if ok else 'FAIL'}  {name:<9} {time.time() - start:6.1f}s  {why}  {'' if ok else root}", flush=True)
    if ok:
        shutil.rmtree(root, ignore_errors=True)
    return ok


def main():
    a = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    a.add_argument("--provider", default="claude-sub")
    a.add_argument("--bin", default="bribey")
    a.add_argument("--timeout", type=int, default=150)
    a.add_argument("--jobs", type=int, help="tasks at once; default 3, or 1 for a local model, which needs the whole GPU")
    a.add_argument("tasks", nargs="*")
    o = a.parse_args()
    unknown = [n for n in o.tasks if n not in TASKS]
    if unknown:
        a.error(f"unknown task {unknown}; choose from {', '.join(TASKS)}")
    binary = shutil.which(o.bin)
    if not binary:
        a.error(f"{o.bin} not found")
    binary = os.path.abspath(binary)  # each task runs in its own folder
    names = o.tasks or list(TASKS)
    jobs = o.jobs or (1 if re.search("local|gguf", o.provider) else 3)
    with ThreadPoolExecutor(jobs) as pool:
        passed = sum(pool.map(lambda n: run(n, binary, o.provider, o.timeout), names))
    print(f"{passed}/{len(names)} passed with {o.provider}")
    raise SystemExit(0 if passed == len(names) else 1)


if __name__ == "__main__":
    main()
