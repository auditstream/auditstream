#!/usr/bin/env python3
"""Writes the seed corpus of each fuzz target to OUT/<target>/, one file per input.

The inputs come from spec/conformance: the SQL statements, `auditstream.actor` settings, JWT claims
and actor payloads of the transport fixtures, and the actors, keys and record ids of the capture
fixtures, plus a few edge cases. Targets that take several values get them separated by a 0xFF
byte, as the targets split them.

Usage: python3 fuzz/seed-corpora.py OUT
"""

import hashlib
import json
import sys
from pathlib import Path

SPEC = Path(__file__).resolve().parent.parent / "spec" / "conformance"
SEP = b"\xff"

EDGE_JSON = [
    '{"$serde_json::private::Number":"1"}',
    '{"$serde_json::private::RawValue":"{}"}',
    '{"\\u0024serde_json::private::Number":"x","a":1}',
    '{"a":1,"a":2}',
    '{"total":1.0,"n":-0,"big":123456789012345678901234567890.1234567890,"e":1E400}',
    '"\\ud83d\\ude00"',
    '"\\ud800"',
    "[" * 127 + "]" * 127,
    "[" * 128 + "]" * 128,
    ' {"k":[true,false,null,{}],"s":"\\u0000"} ',
]

EDGE_PAIRS = [
    ('{"total":1.0}', '{"total":1.00}'),
    ('{"a":null}', "{}"),
    ('{"a":{"b":1}}', '{"a":{"b":2}}'),
    ('{"a":1,"a":2}', '{"a":2}'),
    ('{"$serde_json::private::Number":"1"}', '{"$serde_json::private::Number":"2"}'),
    ('{"ssn":"1","\\u00e9":2,"0":3}', '{"ssn":"2","\xe9":2}'),
    ('{"s\\u0073n":"1","token":"t"}', '{"ssn":"1"}'),
    ("[]", "{}"),
]

EDGE_TERMINAL = [
    "plain Jos\xe9 \u2014 \u20ac10.50 \u2713",
    "\x1b[31mred\x1b[0m",
    "\u009b31mcsi8\u009b0m",
    "\x1b]52;c;YWJj\x07safe",
    "\x1b]8;;https://example.invalid\x1b\\link\x1b]8;;\x1b\\",
    "\u009d0;title\u009cok",
    "a\u202eb\u2066c\u2069",
    "line\nbreak\r\ttab\u2028sep\u2029end",
    "prefix\x1b]52;c;unterminated",
]


def cases(rel):
    return json.loads((SPEC / rel).read_text(encoding="utf-8"))["cases"]


def compact(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"))


def main(out):
    sqls, settings, claims, payloads, objects, pairs = [], [], [], [], [], []
    precedence = []

    for rel in ("transport/decode.json", "transport/precedence.json", "transport/active-scope.json"):
        sqls += [case["input"]["sql"] for case in cases(rel)]
    for case in cases("transport/precedence.json"):
        given = case["input"]
        precedence.append((given["sql"], given["set_config"] or "", given["jwt_claims"] or ""))
    for case in cases("transport/encode.json"):
        payloads.append(compact(case["input"]["actor"]))
        if case["expected"].get("comment"):
            sqls.append("SELECT 1 " + case["expected"]["comment"])
    for rel in ("capture/kit-t1-t9.json", "capture/edge-tables.json"):
        for case in cases(rel):
            for step in case["input"]["steps"]:
                sqls.append(step["sql"])
                precedence.append((step["sql"], step.get("set_config") or "", step.get("jwt_claims") or ""))
            for row in case["expected"]["rows"]:
                for key in ("record_id", "actor"):
                    if isinstance(row.get(key), dict):
                        objects.append(compact(row[key]))
                before_keys, after_keys = row.get("before_keys"), row.get("after_keys")
                if before_keys and after_keys:
                    changed = set(row.get("changed") or [])
                    before = {key: f"old {key}" for key in before_keys}
                    after = {key: (f"new {key}" if key in changed else f"old {key}") for key in after_keys}
                    pairs.append((compact(before), compact(after)))

    for sql, setting, claim in precedence:
        if setting:
            settings.append(setting)
        if claim:
            claims.append(claim)
    pairs += EDGE_PAIRS
    pairs += [(a, b) for a, b in zip(objects, objects[1:])]

    def joined(*parts):
        return SEP.join(part.encode("utf-8") for part in parts)

    corpora = {
        "transport_decode": [sql.encode("utf-8") for sql in sqls],
        "resolve_precedence": [joined(*entry) for entry in precedence],
        "json": [text.encode("utf-8") for text in settings + claims + payloads + objects + EDGE_JSON],
        "actor": [text.encode("utf-8") for text in payloads + settings],
        "diff": [joined(a, b) for a, b in pairs],
        "redact": [joined(a, b) for a, b in pairs],
        "sanitize_terminal": [text.encode("utf-8") for text in EDGE_TERMINAL + objects + sqls],
    }
    for target, inputs in corpora.items():
        directory = Path(out) / target
        directory.mkdir(parents=True, exist_ok=True)
        for data in set(inputs):
            (directory / hashlib.sha256(data).hexdigest()).write_bytes(data)
        print(f"{target}: {len(set(inputs))} inputs")


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    main(sys.argv[1])
