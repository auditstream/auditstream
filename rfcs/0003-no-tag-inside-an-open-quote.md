# RFC 0003: No tag on text that ends inside an open quote

- **Status:** Proposed on 2026-12-07. Final comments until 2026-12-10, on the pull request that adds this file; a change they need is made before the merge.
- **Spec version:** `0.3.0` (breaking)
- **Advisory:** [GHSA-2v6g-8x42-w93m](https://github.com/auditstream/auditstream-js/security/advisories/GHSA-2v6g-8x42-w93m)
- **Affects:** `spec/transport.md` and `spec/conformance/transport/active-scope.json`; encoders: `@auditstream/node`, the `@auditstream/prisma` plugin, the engine's Rust `tag()` in `auditstream-core`, and the unreleased Python SDK. The wire format, the reader extraction algorithm and `auditstream.resolve_actor()` are unaffected.

## Problem

Specification `0.2.1` says where an encoder appends the trailing comment, and that it appends it after a line feed when the text ends inside a `--` line comment. It says nothing about text that ends inside an unterminated string constant, escape string, quoted identifier or dollar-quoted string.

`tagSql()` and the driver wrappers of `@auditstream/node` 0.2.0 to 0.7.2 appended the tag to such text. The tag's first `'` closed the open string, and the base64url value became SQL. Base64url can contain `--`; when it did, the rest of the tag became a line comment, and a statement that PostgreSQL rejects as an unterminated quoted string ran inside the scope, with no actor recorded. The text comes from SQL built by string concatenation, which is already unsafe, but the encoder turned an error into a statement that runs.

## Proposal

- An encoder MUST NOT append a comment to, or merge an `auditstream` pair into, SQL text that ends inside an unterminated string constant (including an escape string), quoted identifier, or dollar-quoted string. It MUST fail with an error before the statement is sent, or leave the text unchanged, so that PostgreSQL rejects the statement as it would without the encoder.
- The encoder finds where the text ends with PostgreSQL's lexical rules, as it already must to find trailing comments: doubled quotes, backslash escapes in escape strings, dollar-quote tags.
- An adapter that only contributes pairs to a framework's comment MUST fail instead of contributing its pair when the framework gives it such text, and MUST document the case when the framework does not give it the text (for example Prisma Accelerate).
- Text that ends inside an unterminated block comment needs no rule: block comments nest, so the appended comment stays inside the open one and PostgreSQL still rejects the statement. An encoder MAY refuse it too.
- Conformance: a second form of `expected` in `transport_active_scope` cases, `{ "no_tag": true }`, and 10 cases: 4 that end inside each kind of open token, and 6 whose quotes close (a doubled quote, a backslash before the closing quote with `standard_conforming_strings = on`, an escaped backslash in an escape string, quotes inside a dollar quote, a quote in a trailing `--` line comment and in a block comment) and which are tagged as before.

## Alternatives considered

- **Close the open token, then append the tag.** Changes the statement the application wrote. The encoder does not repair SQL. Rejected.
- **Only fail, never send the text unchanged.** Both are safe, because the statement never runs with a tag in it. Driver wrappers that send the text unchanged let PostgreSQL report its own error, as without the adapter. Rejected as a requirement; either is allowed.
- **Detect it in the database.** When the tag's `--` hid the rest of the comment, the statement that ran is valid SQL with no tag; the reader has nothing to see. Rejected.
- **Document "do not build SQL by concatenation" and change nothing.** The defect is the encoder turning an error into a running statement. Rejected.

## Migration path

- `@auditstream/node`: 0.7.3 and later already meet the rule (`tagSql()` throws `INVALID_QUERY` inside a scope; the wrappers send the text unchanged). Upgrade with the advisory.
- `@auditstream/prisma`: the plugin does not read `context.sql` yet. An implementation sub-issue after the release makes it fail on such text and documents the case where Prisma does not pass the text.
- Engine: `auditstream_core::transport::tag()` appends the tag to such text today (read in the code; nothing in the engine calls it outside its tests). An implementation sub-issue makes it return an error.
- Python SDK (unreleased): `tag_sql()`, `retag_sql()` and the drivers raise `UnsupportedQueryError` for such text already.
- Applications: none for valid SQL. A statement that ends inside an open quote fails inside a scope as it does outside.

## Why this is breaking

An encoder that conforms to `0.2.x` may append a tag to text that ends inside an open quote; that no longer conforms, and `@auditstream/node` 0.2.0 to 0.7.2 fail the new `no_tag` cases. Every valid statement, the wire format and the readers are unchanged.

## Comment period

The fix shipped first, in `@auditstream/node` 0.7.3 with its advisory. This RFC and the specification change follow under the normal process: public from 2026-12-07, merged no earlier than 2026-12-10, after 3 business days of final comments. No implementation waits on the merge.
