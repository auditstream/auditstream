# Actor Transport and Precedence

**Spec version:** 0.2.1 (tag: `spec-v0.2.1`)

This document defines how adapters send an actor payload to PostgreSQL, how the engine resolves it, and how malformed inputs are handled. The key words "MUST", "MUST NOT", "SHOULD", "SHOULD NOT", and "MAY" are interpreted as described in [spec/README.md](README.md#normative-wording).

The actor and context payload schema and the 512-byte limit are defined in `spec/actor.md`.

## Trailing SQL comment transport

The trailing SQL comment is the default transport. It requires no explicit transaction and does not pin sessions behind AWS RDS Proxy.

### Comment placement and grammar

Except as [Statements that end inside a quoted token](#statements-that-end-inside-a-quoted-token) requires, an encoder MUST append the comment at the very end of the SQL statement, preceded by a single ASCII space (`0x20`), or by a single ASCII line feed (`LF`, `0x0A`) when the SQL statement ends inside an unterminated `--` single-line comment so PostgreSQL does not treat the block comment as part of the line comment. Only ASCII SQL whitespace (`SP`, `HTAB`, `CR`, `LF`, `FF` `0x0C`, and on PostgreSQL 17+ `VT` `0x0B`) or semicolons (`;`) MAY follow the closing `*/`.

The comment follows sqlcommenter syntax and MAY share the comment block with other sqlcommenter key-value pairs (such as `traceparent`), separated by `,` with no spaces around the comma. The comment body MUST NOT contain `/`. Encoders MUST emit at most one `auditstream` key in the trailing comment.

When an encoder checks whether a statement is already tagged, it MUST inspect trailing block comments lexically (ignoring comment delimiters inside string literals, `E'...'` escape strings, dollar-quoted strings, quoted identifiers, nested block comments, and `--` single-line comments) and parse sqlcommenter `key='value'` pairs respecting single-quoted value boundaries so `,auditstream='...'` embedded in another value, a malformed/free-form comment, or a `--` line comment does not suppress tagging. When an encoder merges `auditstream` into an existing sqlcommenter block comment, it MUST ensure the entire merged comment plus trailing whitespace/semicolons fits within the 4,096-character tail window scanned by database readers (`right(current_query(), 4096)`) and does not collide with an earlier key's value; otherwise it MUST append a standalone trailing `/*auditstream='...'*/` comment instead of merging.

```abnf
trailing-comment   = ( SP / LF ) "/*" comment-body "*/" *( SP / HTAB / CR / LF / FF / VT / ";" )
FF                 = %x0C
VT                 = %x0B
comment-body       = pair *( "," pair )
pair               = auditstream-pair / other-pair
auditstream-pair   = "auditstream='" base64url-unpadded "'"
base64url-unpadded = 1*( ALPHA / DIGIT / "-" / "_" )
other-pair         = other-key "='" other-value "'"
other-key          = 1*( ALPHA / DIGIT / "_" / "-" / "." / "%" / "!" / "~" / "*" / "(" / ")" ) ; MUST NOT equal "auditstream"
other-value        = *( %x20-26 / %x28-2E / %x30-7E / %x80-FF ) ; valid UTF-8 bytes, MUST NOT contain "'" or "/"
```

Because `base64url-unpadded` contains only ASCII letters, digits, `-`, and `_`, it can never contain `'`, `/`, or `*/` and therefore cannot break out of the single-quoted value or close the block comment.

### Statements that end inside a quoted token

An encoder MUST NOT append a comment to, or merge an `auditstream` pair into, SQL text that ends inside an unterminated string constant (including an `E'...'` escape string), quoted identifier, or dollar-quoted string. It MUST instead fail with an error before the statement is sent, or leave the text unchanged so that PostgreSQL rejects the statement as it would without the encoder. The encoder MUST find where the text ends with PostgreSQL's lexical rules, as in [Comment placement and grammar](#comment-placement-and-grammar): a doubled quote does not end a string constant or a quoted identifier, a backslash escapes the next character in an escape string, and a dollar-quoted string ends only at its own tag.

An adapter that only contributes key-value pairs to a comment that a framework appends MUST fail with an error instead of contributing its pair when the framework gives it the statement's text and that text ends inside such a token. When the framework does not give it the text, the adapter MUST document that the framework may append the comment to such a statement.

*(Informative)* The first `'` of an appended comment would close the open token, and the rest of the comment would become SQL text. Unpadded base64url can contain `--`, which turns what follows into a line comment, so a statement that PostgreSQL would reject as an unterminated quoted string could run, and record no actor ([GHSA-2v6g-8x42-w93m](https://github.com/auditstream/auditstream-js/security/advisories/GHSA-2v6g-8x42-w93m)).

*(Informative)* The conformance cases assume `standard_conforming_strings = on`, the default since PostgreSQL 9.1, under which a backslash in an ordinary string constant is a plain character; with it off, a backslash also escapes the next character there. SQL text that ends inside an unterminated block comment needs no such rule: block comments nest, so an appended comment stays inside the open one and PostgreSQL still rejects the statement. An encoder MAY refuse such text too.

Conformance cases for this rule are the cases with `expected.no_tag` in `spec/conformance/transport/active-scope.json`, next to cases whose quotes close and which are tagged.

### Statements that already carry a tag

When an adapter sends a statement while an actor scope is active, the trailing comment that database readers extract MUST carry the active scope's payload, except for a statement that ends inside a quoted token, to which [Statements that end inside a quoted token](#statements-that-end-inside-a-quoted-token) applies. An adapter MUST NOT let an existing tag override the active scope, whether the tag was built for another actor, built in an enclosing scope, reused from a prepared statement, or taken from input.

An adapter that sends the SQL text itself (for example a driver wrapper) MUST handle a statement that already ends with one or more sqlcommenter comments as follows:

- If the comment that the [reader extraction algorithm](#reader-extraction-algorithm-for-comments) extracts carries an `auditstream` value equal to the active scope's encoding, and no other block comment in the run of comments that ends the statement carries an `auditstream` key, the adapter MAY send the statement unchanged. A final comment that readers do not extract (for example one whose `/*` directly follows `*`) does not qualify.
- Otherwise, and whenever it does not send the statement unchanged, the adapter MUST remove every `auditstream` key-value pair, valid or malformed, from the sqlcommenter comments that end the statement, MUST keep their other key-value pairs, and MUST remove a comment left without pairs. It MUST then append the active scope's comment as specified in [Comment placement and grammar](#comment-placement-and-grammar). The statement MUST end with exactly one valid `auditstream` key. Pairs outside the 4,096-character tail that database readers scan, and text in comments that are not sqlcommenter comments (for example because they contain `/`), MAY stay: readers never extract them.

An adapter that only contributes key-value pairs to a comment that a framework appends (for example a Prisma SQL comments plugin) cannot rewrite the statement. It MUST contribute the active scope's `auditstream` pair, and the framework's comment MUST be the final comment of the statement.

An adapter that does not tag some kind of call, such as a driver's tagged templates, MUST document it: those statements record the actor of a tag already in their text, or none.

When no actor scope is active, an adapter MAY send a statement that already carries a tag unchanged. The [named prepared statements prohibition](#named-prepared-statements-prohibition) still applies to such a statement.

*(Informative)* To attribute one statement to a different actor, an application opens a nested actor scope rather than writing its own comment.

Conformance cases for these rules are in `spec/conformance/transport/active-scope.json`.

### Canonical JSON and base64url encoding

Before encoding, encoders MUST validate the payload against the full actor and context schema (`spec/actor.md`) and serialize it to **canonical compact JSON**:

- No insignificant whitespace between tokens.
- Raw UTF-8 characters (do not needlessly `\uXXXX`-escape non-ASCII characters).
- Omit absent optional keys.
- Emit known keys in fixed order:
  - Top-level actor object: `type`, `id`, `onBehalfOf`, `tenant`, `context`.
  - Nested `onBehalfOf` object: `type`, `id`, `tenant`.
  - `context` object: `requestId`, `source`, `ip`, `userAgent`.
  - Any additional unknown keys follow known keys in lexicographic order.

Encoders MUST then encode the UTF-8 bytes of the canonical JSON using RFC 4648 Section 5 **unpadded base64url** (`A-Z`, `a-z`, `0-9`, `-`, `_` with all trailing `=` stripped).

Decoders MUST accept any valid JSON key order and any valid JSON whitespace once decoded.

#### Worked examples *(Informative)*

1. Minimal user actor:
   - Canonical JSON (30 UTF-8 bytes): `{"type":"user","id":"usr_42"}`
   - Unpadded base64url (40 chars): `eyJ0eXBlIjoidXNlciIsImlkIjoidXNyXzQyIn0`
   - SQL statement:
     ```sql
     UPDATE invoice SET status = $1 WHERE id = $2 /*auditstream='eyJ0eXBlIjoidXNlciIsImlkIjoidXNyXzQyIn0'*/
     ```
2. Handbook AI agent actor:
   - Canonical JSON (103 UTF-8 bytes): `{"type":"ai_agent","id":"billing-agent","onBehalfOf":{"type":"user","id":"usr_42"},"tenant":"org_acme"}`
   - Unpadded base64url (138 chars): `eyJ0eXBlIjoiYWlfYWdlbnQiLCJpZCI6ImJpbGxpbmctYWdlbnQiLCJvbkJlaGFsZk9mIjp7InR5cGUiOiJ1c2VyIiwiaWQiOiJ1c3JfNDIifSwidGVuYW50Ijoib3JnX2FjbWUifQ`
   - SQL statement (combined with another sqlcommenter key):
     ```sql
     UPDATE invoice SET status = $1 WHERE id = $2 /*traceparent='00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01',auditstream='eyJ0eXBlIjoiYWlfYWdlbnQiLCJpZCI6ImJpbGxpbmctYWdlbnQiLCJvbkJlaGFsZk9mIjp7InR5cGUiOiJ1c2VyIiwiaWQiOiJ1c3JfNDIifSwidGVuYW50Ijoib3JnX2FjbWUifQ'*/
     ```

### Named prepared statements prohibition

Adapters MUST NOT combine per-actor trailing SQL comments with named prepared statements (for example `node-postgres` `name` or `postgres.js` default `prepare: true`). Each distinct actor produces a different SQL string and creates a distinct server-side prepared statement; drivers such as `node-postgres` never evict named statements, causing unbounded backend memory growth. When named prepared statements are required, adapters MUST use the `set_config` transport inside a transaction instead.

## Transaction-local `set_config` transport

When trailing comments are unavailable (such as behind Prisma Accelerate or when named prepared statements are required), adapters MAY send the actor JSON inside an explicit transaction using `set_config`:

```sql
SELECT set_config('auditstream.actor', '{"type":"user","id":"usr_42"}', true);
```

- The configuration parameter name MUST be `auditstream.actor`.
- The value MUST be valid compact UTF-8 JSON conforming to the actor schema and the 512-byte limit (raw JSON, not base64url-encoded).
- The third argument (`is_local`) MUST be `true`. A session-level setting (`is_local = false`) would outlive the transaction and leak the actor onto subsequent requests sharing the same server connection behind transaction-mode poolers (PgBouncer, Supavisor, Neon pooler).
- After the transaction ends, PostgreSQL reports `current_setting('auditstream.actor', true)` as an empty string (`''`), so readers MUST read it through `nullif(current_setting('auditstream.actor', true), '')`.

*(Informative)* Behind AWS RDS Proxy, `set_config(..., true)` pins the server session, whereas trailing comments do not.

## Resolution precedence and `actor_source`

Database readers MUST resolve the actor in the following strict precedence order and set `actor_source` accordingly:

| Priority | Source | Condition | Resulting `actor` | Resulting `actor_source` |
| --- | --- | --- | --- | --- |
| 1 | `set_config` | `nullif(current_setting('auditstream.actor', true), '')` is non-NULL and valid | Parsed JSON object | `'set_config'` |
| 1 (malformed) | `set_config` | `nullif(current_setting('auditstream.actor', true), '')` is non-NULL and malformed | `NULL` | `'invalid'` (MUST NOT fall through) |
| 2 | `comment` | Trailing comment in `right(current_query(), 4096)` has key `auditstream` and valid payload | Decoded JSON object | `'comment'` |
| 2 (malformed) | `comment` | Trailing comment in `right(current_query(), 4096)` has key `auditstream` and malformed payload | `NULL` | `'invalid'` (MUST NOT fall through) |
| 3 | `jwt` | `nullif(current_setting('request.jwt.claims', true), '')` is a valid JSON object with non-empty string `sub` whose resulting compact JSON actor `{"type":"user","id":"<sub>"}` fits within 512 UTF-8 bytes | `{"type":"user","id":"<sub>"}` | `'jwt'` |
| 3 (absent `sub`) | `jwt` | `nullif(current_setting('request.jwt.claims', true), '')` is a valid JSON object with no `sub` key (or `sub: null`) | `NULL` | `NULL` |
| 3 (malformed) | `jwt` | `nullif(current_setting('request.jwt.claims', true), '')` is invalid JSON, contains NUL (`U+0000`), is a non-object JSON value, or has a non-null `sub` that is not a non-empty string or produces a compact JSON actor exceeding 512 UTF-8 bytes | `NULL` | `'invalid'` |
| 4 | none | None of the above produced an actor | `NULL` | `NULL` |

In all cases — including when `actor` is `NULL` — the trigger MUST still write the history row with `db_user` set to `session_user`.

### Trust model

A trailing comment, like a `set_config` value, is an assertion made by the application over its database connection. It is not authentication. Database readers record the asserted actor (`actor_source = 'comment'` or `'set_config'`) without verifying it, and any code that can append text to a statement can assert any actor. Adapters MUST NOT build comment text from untrusted input. Consumers MUST NOT treat a recorded actor as stronger evidence of identity than the trust placed in the database role that sent the statement (`db_user`).

### Reader extraction algorithm for comments

To avoid scanning arbitrarily large SQL statements and to work within PostgreSQL's regex quantifier limit (maximum repetition count of 255):

1. Slice the tail of the query with `right(current_query(), 4096)` and strip trailing ASCII SQL whitespace (`E' \t\n\r\f\x0b'`) and semicolons (`;`).
2. Extract the body of the final trailing `/*...*/` block comment whose body contains no `/` (the opening `/*` MUST lie inside the 4,096-character tail window and MUST NOT immediately follow `*`, rejecting nested-comment `*/` + `*` false boundaries).
3. Parse the trailing comment body lexically as comma-separated sqlcommenter `key='value'` pairs respecting single-quoted value boundaries. Readers MUST first attempt strict unescaped ABNF parsing; when strict parsing finds no `auditstream` key and the comment body contains `\'`, readers MUST fall back to Drizzle/Google sqlcommenter escape mode (allowing `\'` in non-`auditstream` keys and `\'` / `\\` in non-`auditstream` values):
   - If the body is not a valid sqlcommenter pair list (for example a free-form comment containing `,auditstream='...'` or trailing garbage), treat the `auditstream` key as absent and fall through to priority 3 (`jwt`).
   - If the `auditstream` key is absent (for example `/*traceparent='00-...'*/` or `/*route='foo,auditstream=',other='bar'*/`), fall through to priority 3 (`jwt`).
   - If the `auditstream` key appears more than once in a valid sqlcommenter comment, yield `actor = NULL`, `actor_source = 'invalid'`, and MUST NOT fall through to `jwt`.
   - If a single `auditstream` key is present, validate outside any regex that `length(raw) BETWEEN 1 AND 683`, `length(raw) % 4 <> 1`, and `raw` contains only `[A-Za-z0-9_-]`.
   - Convert unpadded base64url to standard padded base64, decode to UTF-8, verify decoded octet length `<= 512`, and parse as JSON.
   - Any failure in validation or decoding yields `actor = NULL`, `actor_source = 'invalid'`, and MUST NOT fall through to `jwt`.

*(Informative)* Because step 3 captures any characters inside `auditstream='...'` before validating the base64url alphabet, a malformed value such as `/*auditstream='!!!notbase64'*/` produces `actor_source = 'invalid'` rather than silently being skipped as `NULL`. Because database trigger readers scan only `right(current_query(), 4096)` rather than lexing arbitrarily large statements from byte 0, untagged SQL ending inside a `--` line comment that contains `/*auditstream='...'*/` is outside the database reader's lexical scope; encoders lexically detect trailing `--` line comments and append `\n/*auditstream='...'*/` so the real tag always supersedes earlier comment text.

## Size limits

| Representation | Maximum |
| --- | --- |
| Compact UTF-8 JSON payload (actor + optional `context`) | **512 bytes** |
| Unpadded base64url encoded value (`ceil(512 * 4 / 3)`) | **683 characters** |

- **Encoders** MUST reject any payload exceeding 512 UTF-8 bytes (or 683 unpadded base64url characters) with an error and MUST NOT truncate or send it.
- **Database readers** MUST check the length outside the regex (because PostgreSQL caps regex repetition counts at 255) and treat any `set_config` value over 512 UTF-8 bytes, any `auditstream` comment value over 683 characters (or decoding to over 512 UTF-8 bytes), or any `request.jwt.claims` `sub` whose resulting compact JSON actor `{"type":"user","id":"<sub>"}` exceeds 512 UTF-8 bytes as malformed (`actor = NULL`, `actor_source = 'invalid'`).

## Malformed inputs and validation parity

A malformed actor payload MUST NEVER abort the application's SQL write. Any of the following inputs count as malformed and MUST yield `actor = NULL`, `context = NULL`, and `actor_source = 'invalid'`:

- Invalid JSON syntax in `auditstream.actor`, decoded comment payload, or `request.jwt.claims`.
- Any NUL character (`U+0000`, whether a raw `0x00` byte or a JSON `\u0000` escape) anywhere in `auditstream.actor`, decoded comment payload, or `request.jwt.claims`.
- Non-object JSON (for example a JSON string, number, array, boolean, or `null`) in `auditstream.actor`, decoded comment payload, or `request.jwt.claims`.
- Missing, non-string, or invalid `type` (not one of `user`, `api_key`, `ai_agent`, `service`, `system`), or missing/non-string/empty `id`.
- Present `tenant` that is not a non-empty string.
- Present `onBehalfOf` that is not a JSON object, lacks a valid `type` (same 5-value enum) or non-empty string `id`, has a non-string or empty `tenant`, or contains a nested `onBehalfOf` key (even `null`; max nesting depth is 1).
- Present `context` that is not a JSON object, or contains any known context key (`requestId`, `source`, `ip`, `userAgent`) whose value is not a non-empty string. (Non-object `context` MUST yield `actor_source = 'invalid'` rather than being silently dropped.)
- Present non-null `sub` in `request.jwt.claims` that is not a non-empty string, or whose resulting compact JSON actor `{"type":"user","id":"<sub>"}` exceeds 512 UTF-8 bytes.
- Duplicate `auditstream` keys inside a valid trailing sqlcommenter comment (for example `/*auditstream='...',auditstream='...'*/`).
- `auditstream` comment value that is empty (`auditstream=''`), contains characters outside `[A-Za-z0-9_-]` (for example `auditstream='!!!notbase64'`), has invalid base64url length (`length % 4 = 1`), or decodes to invalid UTF-8.
- Payload exceeding 512 UTF-8 bytes or encoded comment value exceeding 683 characters.

### Validation parity between encoders and database readers

Both **encoders** and **database trigger readers** MUST enforce the full `spec/actor.md` actor and context schema — including the 5-value `type` enum, one-level `onBehalfOf`, non-empty string `tenant`, and `context` object/field types — plus the 512-byte limit. Unknown keys in `actor`, `onBehalfOf`, and `context` MUST remain permitted so additive fields stay backwards-compatible.

- **Encoders** MUST reject invalid payloads with an error before sending SQL.
- **Database trigger readers** MUST never abort the write; they MUST record `actor = NULL`, `context = NULL`, and `actor_source = 'invalid'` instead, guaranteeing that every stored actor with `actor_source IN ('set_config', 'comment', 'jwt')` conforms to `spec/schemas/event.schema.json`.
