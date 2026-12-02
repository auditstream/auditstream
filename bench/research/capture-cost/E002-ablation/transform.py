#!/usr/bin/env python3
"""Writes the variants of E002 from the definition of auditstream.capture() that the server holds.

Usage: transform.py <capture definition file> <output dir>
Each variant is the same function under another name, with one part removed. Every edit must match
exactly once, so a change of the generated function stops the experiment instead of measuring
something else.
"""
import pathlib
import sys

src = pathlib.Path(sys.argv[1]).read_text()
out = pathlib.Path(sys.argv[2])
out.mkdir(parents=True, exist_ok=True)


def once(text: str, old: str, new: str, what: str) -> str:
    n = text.count(old)
    if n != 1:
        sys.exit(f"{what}: expected one match, found {n}")
    return text.replace(old, new)


def between(text: str, start: str, end: str, new: str, what: str) -> str:
    """Replaces from `start` up to, not including, `end`."""
    i = text.find(start)
    j = text.find(end, i + 1)
    if i < 0 or j < 0 or text.count(start) != 1:
        sys.exit(f"{what}: anchors not found once")
    return text[:i] + new + text[j:]


head = "CREATE OR REPLACE FUNCTION auditstream.capture()"
base = once(src, head, "CREATE OR REPLACE FUNCTION ablate.NAME()", "name")

variants = {}
# The same function: must cost what the real one costs, or the method is wrong.
variants["copy"] = base
# Without SET search_path (still SECURITY DEFINER): the cost of setting and restoring a GUC per call.
variants["no_set_path"] = once(base, " SET search_path TO 'pg_catalog', 'pg_temp'\n", "", "set path")
# The actor block replaced by "no actor".
variants["no_actor"] = between(
    base, "  <<resolve_actor>>\n", "  IF TG_OP = 'TRUNCATE' THEN\n",
    "  v_actor := NULL; v_context := NULL; v_actor_source := NULL;\n\n", "actor")
# changed computed by nobody.
variants["no_changed"] = once(
    base,
    """      ARRAY(
        SELECT e.k
          FROM pg_catalog.jsonb_each(v_after) AS e(k, v)
         WHERE v_before->e.k IS DISTINCT FROM e.v
      ),
      v_actor,""",
    "      NULL,\n      v_actor,", "changed")
# The trigger arguments as constants instead of parsing their JSON on every row.
variants["no_args"] = between(
    base, "  IF TG_OP <> 'TRUNCATE' THEN\n    IF TG_NARGS >= 2 THEN", "  IF TG_WHEN = 'BEFORE' THEN\n",
    "  pk_single := 'id';\n\n", "args")
# Everything up to the INSERT, then stop: what is left is the cost of the INSERT into auditstream.changes.
variants["no_insert"] = once(
    base,
    "  IF TG_OP = 'UPDATE' AND TG_LEVEL = 'ROW' THEN\n    IF pk_single IS NOT NULL THEN",
    "  IF TG_OP = 'UPDATE' AND TG_LEVEL = 'ROW' THEN\n    RETURN NULL;\n    IF pk_single IS NOT NULL THEN",
    "insert")
# Return at once: the cost of calling a SECURITY DEFINER function with SET search_path at all.
variants["return_at_once"] = once(base, "BEGIN\n  pk_cols := '{}';", "BEGIN\n  RETURN NULL;\n  pk_cols := '{}';", "return")

for name, text in variants.items():
    (out / f"{name}.sql").write_text(text.replace("ablate.NAME()", f"ablate.{name}()"))
print(" ".join(variants))
