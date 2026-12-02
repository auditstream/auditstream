#!/usr/bin/env python3
"""Paired differences from E013's results files: no new measurement, only arithmetic on the recorded rounds.

Usage: paired.py <results file>...

Within a round every table runs the same workload one after another, so the round-to-round drift of the
machine (load, frequency) affects a variant and t_real alike. For each workload and variant this prints,
over the rounds of all the files given, variant minus t_real in server CPU per row (negative: the variant
is cheaper), as median, minimum and maximum, and in how many rounds the variant was cheaper.

It also prints, for t_real and t_none, the cost of a transaction of one UPDATE against the cost per UPDATE in
a transaction of ten, round by round: with a fixed cost F per transaction and v per UPDATE, one UPDATE
costs F + v and each of ten F / 10 + v, so F = (single - per UPDATE of ten) / 0.9. That arithmetic assumes the
ten UPDATEs cost the same as the single one apart from F; E013 does not test that assumption.
"""
import re
import statistics
import sys

ROWS = {"comment_100": 100, "plain_tx10": 10, "comment_tx10": 10}


def rounds(path):
    """{workload: {table: [CPU us per transaction, by round]}}"""
    out, w = {}, None
    for line in open(path, encoding="utf-8"):
        m = re.match(r"## workload: (\S+)", line)
        if m:
            w = m.group(1)
            out[w] = {}
            continue
        if w and "|" in line and not line.startswith(("table", "#")):
            parts = line.split("|")
            table = parts[0].split()[0]
            out[w][table] = [float(x) for x in parts[1].split()]
        if line.startswith("# server log"):
            w = None
    return out


files = sys.argv[1:]
data = [rounds(f) for f in files]
workloads = list(data[0])
variants = [t for t in data[0][workloads[0]] if t not in ("none", "real")]


def fmt(xs):
    return f"{statistics.median(xs):7.2f} {min(xs):7.2f} {max(xs):7.2f}"


print(f"# {len(files)} file(s), {sum(len(d[workloads[0]]['real']) for d in data)} rounds per workload")
print("# variant minus t_real, server CPU us per row: median, min, max over the rounds; rounds where cheaper")
for w in workloads:
    n = ROWS.get(w, 1)
    print(f"## {w}")
    for v in variants:
        diffs = [(a - b) / n for d in data for a, b in zip(d[w][v], d[w]["real"])]
        cheaper = sum(1 for x in diffs if x < 0)
        print(f"{v:8s} {fmt(diffs)}   {cheaper}/{len(diffs)}")

print("# fixed cost per transaction, F = (one UPDATE - per UPDATE of ten) / 0.9, us: median, min, max over the rounds")
for single, ten in (("plain", "plain_tx10"), ("comment", "comment_tx10")):
    for t in ("none", "real"):
        fs = [(a - b / 10) / 0.9 for d in data for a, b in zip(d[single][t], d[ten][t])]
        print(f"{single:8s} t_{t:5s} {fmt(fs)}")
    # capture()'s own share: t_real minus t_none, round by round.
    fs = [((a - c) - (b - e) / 10) / 0.9 for d in data
          for a, b, c, e in zip(d[single]["real"], d[ten]["real"], d[single]["none"], d[ten]["none"])]
    print(f"{single:8s} real-none {fmt(fs)}")
