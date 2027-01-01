"""Publish a reviewed batch after separate code-owner approval of its exact digest."""
import json, sys, datetime
from pathlib import Path
from review import ROOT, digest
from library import Library

# Changes to claims or sources need a new review and an explicit matching test mapping.
APPROVED = {"board":"d769f49bf8450f5ffa7127e058a3493a9b59547cd25c63eba5781e8d8fd4e171"}

def check(key):
    if key=="finite":
        sample={"task":"café","n":2.5}
        if json.loads(json.dumps(sample,allow_nan=False))!=sample: raise ValueError("round trip")
        for num in (float("nan"),float("inf"),-float("inf")):
            try: json.dumps(num,allow_nan=False)
            except ValueError: continue
            raise ValueError("non-finite accepted")
        return "Python JSON round trip and three rejected non-finite floats"
    if key not in ("button","literal","reload"):raise ValueError(key)
    for app in ("claude","codex"):
        result=json.loads((ROOT.parent/"comparison"/app/"checks.json").read_text())
        if result.get(key) is not True: raise ValueError((app,key))
    return "comparison/check.py Firefox "+key+" passed on Claude and Codex"

def publish(name):
    expected=APPROVED[name]
    data=(ROOT/"inbox"/(name+".json")).read_bytes()
    review=json.loads((ROOT/(name+".review.json")).read_text())
    if digest(data)!=expected or review["sha256"]!=expected:raise ValueError("stale review")
    cards=json.loads(data)
    lib=Library(ROOT/"library.json")
    for c in cards:
        if review["reviews"].get(c["id"])!="PASS": raise ValueError(c["id"])
        c.update(verified_by=check(c.pop("check")),batch_sha256=expected,
                 reviewed_by=review["reviewer"],tested_on=str(datetime.date.today()))
    existing={c["id"]:c for c in lib.entries}
    for c in cards:
        if c["id"] in existing and existing[c["id"]].get("batch_sha256")!=expected:
            raise ValueError("version this entry instead of replacing it")
    for c in cards:
        if c["id"] not in existing: lib.add(c)
    print("Verified",len(cards),"cards.",len(lib.entries),"searchable.")
if __name__=="__main__":
    publish(sys.argv[1])
