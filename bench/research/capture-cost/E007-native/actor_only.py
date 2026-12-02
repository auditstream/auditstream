#!/usr/bin/env python3
"""Writes two functions from capture()'s declarations and actor resolution:
pl_actor_only() returns after resolving (measured); pl_actor_check() also reports what it resolved in
the setting rx.actor (used only by the setup check, so its set_config does not weigh on the measure).
Usage: actor_only.py <capture definition file>"""
import pathlib
import sys

src = pathlib.Path(sys.argv[1]).read_text()
head = src[: src.index("BEGIN\n  pk_cols := '{}';")]
block = src[src.index("  <<resolve_actor>>\n") : src.index("  IF TG_OP = 'TRUNCATE' THEN\n")]
head = head.replace(" SECURITY DEFINER\n", "\n")
report = ("  PERFORM pg_catalog.set_config('rx.actor', coalesce(v_actor->>'type', '') || '/' || "
          "coalesce(v_actor->>'id', '') || '/' || coalesce(v_actor_source, ''), true);\n")
for name, extra in (("pl_actor_only", ""), ("pl_actor_check", report)):
    h = head.replace("CREATE OR REPLACE FUNCTION auditstream.capture()", f"CREATE OR REPLACE FUNCTION public.{name}()")
    print(h + "BEGIN\n" + block + extra + "  RETURN NULL;\nEND\n$function$;")
