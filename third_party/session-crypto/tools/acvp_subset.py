#!/usr/bin/env python3
"""Takes the tests that we can use out of a vector file of ACVP or Wycheproof.

    acvp_subset.py IN OUT [--group NAME=VALUE[,VALUE...]]... [--whole-bytes]
                          [--drop NAME]... [--at-most N]

--group       keeps the groups in which NAME is one of the values
--whole-bytes drops tests of which len or outLen is not a multiple of 8
--drop        leaves a member of the tests out (what cannot be checked, say)
--at-most     keeps the first N tests of each group

Nothing else is changed. It prints a line for SOURCES.md. Run it with python3 -I.
"""
import argparse
import hashlib
import json

p = argparse.ArgumentParser()
p.add_argument("input")
p.add_argument("output")
p.add_argument("--group", action="append", default=[])
p.add_argument("--whole-bytes", action="store_true")
p.add_argument("--drop", action="append", default=[])
p.add_argument("--at-most", type=int)
a = p.parse_args()

raw = open(a.input, "rb").read()
data = json.loads(raw)
wanted = {n: v.split(",") for n, v in (g.split("=", 1) for g in a.group)}
before = sum(len(g["tests"]) for g in data["testGroups"])
groups = []
for g in data["testGroups"]:
    if any(str(g.get(n)) not in v for n, v in wanted.items()):
        continue
    tests = g["tests"]
    if a.whole_bytes:
        tests = [t for t in tests if t.get("len", 0) % 8 == 0 and t.get("outLen", 0) % 8 == 0]
    tests = tests[: a.at_most]
    g["tests"] = [{n: v for n, v in t.items() if n not in a.drop} for t in tests]
    if tests:
        groups.append(g)
data["testGroups"] = groups
after = sum(len(g["tests"]) for g in groups)
with open(a.output, "w") as f:
    json.dump(data, f, indent=0, separators=(",", ":"), ensure_ascii=False)
    f.write("\n")
print(f"{after} of {before} tests, sha256 of the original {hashlib.sha256(raw).hexdigest()}")
