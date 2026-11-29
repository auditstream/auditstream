# RFC 0002: The active actor scope replaces an existing tag

- **Status:** Accepted on 2026-11-29 under the [embargoed security fix process](../docs/handbook/security-and-community.md#embargoed-security-fixes). Comments are welcome on [auditstream-js#125](https://github.com/auditstream/auditstream-js/issues/125); a change becomes a follow-up.
- **Spec version:** `0.2.0` (breaking)
- **Issue:** [auditstream-js#125](https://github.com/auditstream/auditstream-js/issues/125)
- **Affects:** `spec/transport.md`, `@auditstream/node` and `@auditstream/drizzle` 0.3.0. The engine, the wire format and the readers are unaffected.

## Problem

Specification `0.1.x` says when an encoder must treat a statement as already tagged, but not which actor wins when the tag belongs to somebody else. The driver wrappers (`wrapPgPool()`, `wrapPostgresJs()`, `wrapNeonHttp()`) sent any tagged statement unchanged, so the tag in the text won over the caller's active `audit.as()` scope:

- A Drizzle 1.x query with `.comment(auditComment())`, prepared or built by one actor and run by another, was recorded under the first actor.
- A query built as a user and awaited inside a nested `audit.as()` for an agent acting on the user's behalf was recorded as the user.
- Raw SQL, or text passed to `.comment()`, that ended in a forged tag was recorded under the forged actor.

## Proposal

Inside an actor scope, the trailing comment that database readers extract MUST carry the active scope's payload.

- **Adapters that send the SQL text** (driver wrappers) send a statement unchanged when it already carries exactly the active scope's tag. Otherwise they remove every `auditstream` pair from the sqlcommenter comments that end the statement, keep the other pairs, and append the active scope's comment.
- **Adapters that only contribute pairs to a framework's comment** (the Prisma plugin) cannot rewrite the statement. They contribute the active scope's pair, and the framework's comment is the final one.
- **Outside any scope** an existing tag MAY be sent unchanged.

The specification also states the trust model: a trailing comment, like a `set_config` value, is an assertion by the application, not authentication.

## Alternatives considered

- **Keep "existing tag wins" and document it.** Leaves the forged-tag cases open. Rejected.
- **Reject a statement whose tag differs from the active scope.** Breaks lazily prepared queries that are correct in every other way. Rejected.
- **Always strip existing tags, also outside a scope.** Breaks explicit tagging with `tagSql()` outside a scope. Rejected.

## Migration path

- Upgrade `@auditstream/node` and `@auditstream/drizzle` to 0.3.0 together; drizzle requires it.
- To attribute one statement to a different actor inside a scope, run it in a nested `audit.as()` instead of writing a tag.
- No change to the database, the engine, or readers of the history.

## Why this is breaking

An adapter that conforms to `0.1.x` may send an existing tag unchanged inside a scope; that no longer conforms.

## Comment period

This change fixes a vulnerability, so the RFC was written privately and is published with the change instead of before it.
