"""Library of verified knowledge. Search returns key points only; get returns the body.

Data: library.json, a list of {"id", "tags": [..], "key_points": [..], "detail", "source", "verified_by"}.
Entries are added only from a verified outcome: `verified_by` names the check that proved it."""
import json
import re
from pathlib import Path

WORD = re.compile(r"[a-z0-9_]+")


def _words(text):
    return set(WORD.findall(text.lower()))


class Library:
    def __init__(self, path):
        self.path = Path(path)
        self.entries = json.loads(self.path.read_text(encoding="utf-8")) if self.path.exists() else []

    def search(self, query, k=3):
        """Score entries by word overlap with tags and key points. Returns (id, key_points) only."""
        q = _words(query)
        scored = []
        for e in self.entries:
            text = " ".join(e.get("tags", []) + e.get("key_points", []))
            score = len(q & _words(text))
            if score:
                scored.append((score, e["id"], e.get("key_points", [])))
        scored.sort(key=lambda t: (-t[0], t[1]))
        return [(i, kp) for _, i, kp in scored[:k]]

    def get(self, entry_id):
        for e in self.entries:
            if e["id"] == entry_id:
                return e.get("detail", "")
        raise KeyError(entry_id)

    def add(self, entry):
        """Refuse entries without a verifying check. Lessons come from verified outcomes only."""
        if not entry.get("verified_by"):
            raise ValueError("entry needs verified_by: the check that proved it")
        self.entries.append(entry)
        self.path.parent.mkdir(parents=True, exist_ok=True)
        self.path.write_text(json.dumps(self.entries, indent=2), encoding="utf-8")
