#!/usr/bin/env python3
"""Structural check for agents/ceo.md. Run: python3 checks/check_ceo.py
Fails if the agent loses a required rule, section or the frontmatter it needs to load."""
import os
import re
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
AGENT = os.path.join(ROOT, "agents", "ceo.md")
PREFS = os.path.join(ROOT, "preferences.md")

REQUIRED_SECTIONS = ["## Method", "## Hard limits", "## Growth", "## Preferences", "## Report format"]
REQUIRED_RULES = [
    "Never mark DONE on an agent's word alone",
    "Max 3 delegations per goal",
    "never delete or overwrite them yourself",
    "Ask the user before: deleting anything",
    "Do not install software",
    "Temporary helper",
    "Hire:",
    "lessons.md",
]
REQUIRED_METHOD_STEPS = ["Question the requirement", "Delete.", "Simplify.", "Delegate.", "Verify.", "Automate last."]


def main():
    errors = []
    text = open(AGENT, encoding="utf-8").read()
    fm = re.match(r"^---\n(.*?)\n---\n", text, re.S)
    if not fm:
        errors.append("frontmatter missing")
    else:
        for key in ("name:", "description:", "tools:"):
            if key not in fm.group(1):
                errors.append(f"frontmatter lacks {key}")
        if "name: ceo" not in fm.group(1):
            errors.append("frontmatter name is not 'ceo'")
    for s in REQUIRED_SECTIONS:
        if s not in text:
            errors.append(f"missing section: {s}")
    for r in REQUIRED_RULES:
        if r not in text:
            errors.append(f"missing rule: {r!r}")
    for step in REQUIRED_METHOD_STEPS:
        if step not in text:
            errors.append(f"missing method step: {step!r}")
    if not os.path.exists(PREFS):
        errors.append("preferences.md missing")
    if "/home/sakomoto/Projects/ceo-agent/preferences.md" not in text:
        errors.append("agent must reference preferences.md by absolute path")
    if re.search(r"in this project", text):
        errors.append("agent uses a relative 'in this project' path, which breaks when installed")
    if errors:
        print("FAIL")
        for e in errors:
            print(" -", e)
        return 1
    print("PASS: ceo.md has frontmatter, all sections, rules and method steps")
    return 0


if __name__ == "__main__":
    sys.exit(main())
