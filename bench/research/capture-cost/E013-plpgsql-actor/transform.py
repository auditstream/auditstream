#!/usr/bin/env python3
"""Writes the variants of E013 from the definition of auditstream.capture() that the server holds.

Usage: transform.py <capture definition file> <output dir>

Each variant is capture() under another name, in PL/pgSQL, with part of its actor block rewritten; the
rest of the function is the same text. Every edit must match exactly once, so a change of the generated
function stops the experiment instead of measuring something else.

  copy    the same function
  regex   the canonical comment, /*auditstream='...'*/ ending the statement, found by one regular
          expression; when it does not match, the original code runs
  nosub   the payload decoded and parsed without the exception block (a subtransaction) when it is ASCII
          and pg_input_is_valid(text, 'jsonb') accepts it; else the original block
  checks  the payload's checks in one expression instead of one statement each
  fast    regex, nosub and checks together

Why each rewrite gives the original's result:
  regex   it matches the trimmed statement tail P c /*auditstream='B'*/ with c not '*' and B without '
          or /. For that tail the original finds the comment's opening at the last '/' of the prefix,
          which is the one of /*auditstream, sees c before it, and takes the single-pair form with B.
          The checks of B that follow (length, alphabet, length mod 4) are shared and unchanged.
  nosub   with B's alphabet, length mod 4 and padding checked, decode() cannot fail (PostgreSQL 19.0
          src/backend/utils/adt/encode.c, pg_base64_decode_internal: its three errors need another
          symbol, '=' at position 0 or 1 of a group, or an incomplete last group). encode(..., 'escape')
          writes a zero byte and every byte over 0x7F as a backslash and three digits and doubles a
          backslash, so without a lone backslash the bytes are ASCII without NUL, which convert_from()
          accepts. pg_input_is_valid() returns false where the cast raises a soft error; the original
          block then runs and gives 'invalid' as before. A hard error of the cast is not caught by the
          rewrite (none is known for 512 bytes of ASCII; the equivalence cases include adversarial ones).
  checks  the original exits with 'invalid' when any of its conditions holds; the expression is their OR.
          Each condition is written so that it is not NULL wherever it decides (a NULL OR would skip the
          IF): ->> and NOT IN are NULL only when an IS NULL or IS DISTINCT FROM beside them is true.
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


def segment(text: str, start: str, end: str, what: str) -> tuple[int, int]:
    """The span from `start` up to, not including, `end`; both found once."""
    if text.count(start) != 1:
        sys.exit(f"{what}: start found {text.count(start)} times")
    i = text.find(start)
    j = text.find(end, i + len(start))
    if j < 0 or text.count(end) != 1:
        sys.exit(f"{what}: end found {text.count(end)} times")
    return i, j


def indent(block: str, n: int) -> str:
    return "".join((" " * n + line) if line.strip() else line for line in block.splitlines(keepends=True))


head = "CREATE OR REPLACE FUNCTION auditstream.capture()"
base = once(src, head, "CREATE OR REPLACE FUNCTION e013.NAME()", "name")
base = once(base, "DECLARE\n  v_actor jsonb;\n", "DECLARE\n  v_fast text[];\n  v_txt text;\n  v_actor jsonb;\n", "declare")


def regex(text: str) -> str:
    i, j = segment(text, "      v_last_ch := pg_catalog.right(v_q_tail, 1);\n", "      IF v_has_tag THEN\n", "regex")
    original = text[i:j]
    new = (
        "      -- E013 regex: the canonical comment ending the statement, by one regular expression.\n"
        "      v_fast := CASE WHEN pg_catalog.strpos(v_q_tail, 'auditstream=''') > 0\n"
        "                     THEN pg_catalog.regexp_match(v_q_tail,\n"
        "                            E'[^*]/\\\\*auditstream=''([^''/]*)''\\\\*/[ \\\\t\\\\n\\\\r\\\\f\\\\v;]*$') END;\n"
        "      IF v_fast IS NOT NULL THEN\n"
        "        v_raw_b64 := v_fast[1];\n"
        "        v_has_tag := true;\n"
        "      ELSE\n"
        + indent(original, 2)
        + "      END IF;\n"
    )
    return text[:i] + new + text[j:]


ORIGINAL_DECODE = """        BEGIN
          v_decoded_bytes := pg_catalog.decode(
            pg_catalog.translate(v_raw_b64, '-_', '+/')
              || pg_catalog.repeat('=', (4 - v_b64_len % 4) % 4),
            'base64'
          );
          IF pg_catalog.octet_length(v_decoded_bytes) > 512 THEN
            v_actor := NULL; v_context := NULL; v_actor_source := 'invalid'; EXIT resolve_actor;
          END IF;
          v_payload := pg_catalog.convert_from(v_decoded_bytes, 'UTF8')::jsonb;
        EXCEPTION WHEN others THEN
          v_actor := NULL; v_context := NULL; v_actor_source := 'invalid'; EXIT resolve_actor;
        END;
"""


def nosub(text: str) -> str:
    new = (
        "        -- E013 nosub: decode() cannot fail here; an ASCII payload that pg_input_is_valid() accepts is\n"
        "        -- parsed without the exception block, anything else by the original block.\n"
        "        v_decoded_bytes := pg_catalog.decode(\n"
        "          pg_catalog.translate(v_raw_b64, '-_', '+/')\n"
        "            || pg_catalog.repeat('=', (4 - v_b64_len % 4) % 4),\n"
        "          'base64'\n"
        "        );\n"
        "        v_txt := CASE WHEN pg_catalog.octet_length(v_decoded_bytes) <= 512\n"
        "                       AND pg_catalog.strpos(pg_catalog.replace(pg_catalog.encode(v_decoded_bytes, 'escape'), E'\\\\\\\\', ''), E'\\\\') = 0\n"
        "                      THEN pg_catalog.convert_from(v_decoded_bytes, 'UTF8') END;\n"
        "        IF v_txt IS NOT NULL AND pg_catalog.pg_input_is_valid(v_txt, 'jsonb') THEN\n"
        "          v_payload := v_txt::jsonb;\n"
        "        ELSE\n"
        + indent(ORIGINAL_DECODE, 2)
        + "        END IF;\n"
    )
    return once(text, ORIGINAL_DECODE, new, "nosub")


def same_string(e: str) -> str:
    """An optional member that, when present, must be a non-empty string; never NULL."""
    return f"({e} IS NOT NULL AND (pg_catalog.jsonb_typeof({e}) IS DISTINCT FROM 'string' OR {e} = '\"\"'::jsonb))"


TYPES = "('user', 'api_key', 'ai_agent', 'service', 'system')"


def checks(text: str) -> str:
    i, j = segment(
        text,
        "    IF v_source IS NOT NULL THEN\n      IF pg_catalog.jsonb_typeof(v_payload) IS DISTINCT FROM 'object' THEN\n",
        "    v_raw_setting := NULLIF(pg_catalog.current_setting('request.jwt.claims', true), '');\n",
        "checks",
    )
    obo_tenant = same_string("v_obo->'tenant'")
    ctx_members = "\n".join(
        f"               OR {same_string(f'v_ctx->{chr(39)}{m}{chr(39)}')}" for m in ("requestId", "source", "ip", "userAgent"))
    cond = "\n         OR ".join([
        "pg_catalog.jsonb_typeof(v_payload) IS DISTINCT FROM 'object'",
        "(v_payload->>'type') IS NULL",
        "pg_catalog.jsonb_typeof(v_payload->'type') IS DISTINCT FROM 'string'",
        f"(v_payload->>'type') NOT IN {TYPES}",
        "pg_catalog.jsonb_typeof(v_payload->'id') IS DISTINCT FROM 'string'",
        "v_payload->'id' = '\"\"'::jsonb",
        same_string("v_payload->'tenant'"),
        "(v_obo IS NOT NULL AND (\n"
        "               pg_catalog.jsonb_typeof(v_obo) IS DISTINCT FROM 'object'\n"
        "               OR (v_obo->>'type') IS NULL\n"
        "               OR pg_catalog.jsonb_typeof(v_obo->'type') IS DISTINCT FROM 'string'\n"
        f"               OR (v_obo->>'type') NOT IN {TYPES}\n"
        "               OR pg_catalog.jsonb_typeof(v_obo->'id') IS DISTINCT FROM 'string'\n"
        "               OR v_obo->'id' = '\"\"'::jsonb\n"
        "               OR v_obo->'onBehalfOf' IS NOT NULL\n"
        f"               OR {obo_tenant}))",
        "(v_ctx IS NOT NULL AND (\n"
        "               pg_catalog.jsonb_typeof(v_ctx) IS DISTINCT FROM 'object'\n"
        f"{ctx_members}))",
    ])
    new = (
        "    IF v_source IS NOT NULL THEN\n"
        "      -- E013 checks: the original's conditions in one expression.\n"
        "      v_obo := v_payload->'onBehalfOf';\n"
        "      v_ctx := v_payload->'context';\n"
        f"      IF {cond} THEN\n"
        "        v_actor := NULL; v_context := NULL; v_actor_source := 'invalid'; EXIT resolve_actor;\n"
        "      END IF;\n"
        "      IF v_ctx IS NOT NULL THEN\n"
        "        v_context := v_ctx;\n"
        "        v_actor := v_payload - 'context';\n"
        "      ELSE\n"
        "        v_context := NULL;\n"
        "        v_actor := v_payload;\n"
        "      END IF;\n"
        "      v_actor_source := v_source;\n"
        "      EXIT resolve_actor;\n"
        "    END IF;\n"
        "\n"
    )
    return text[:i] + new + text[j:]


variants = {
    "copy": base,
    "regex": regex(base),
    "nosub": nosub(base),
    "checks": checks(base),
    "fast": checks(nosub(regex(base))),
}
for name, text in variants.items():
    (out / f"{name}.sql").write_text(text.replace("e013.NAME()", f"e013.{name}()"))
    print(name)
