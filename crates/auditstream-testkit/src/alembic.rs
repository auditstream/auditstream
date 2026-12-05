//! Reads the SQL back out of an Alembic revision written by `auditstream init --migrations
//! alembic`, so that suites can apply it as Alembic does without running Python.
//!
//! This reader and the writer could agree with each other and still disagree with Python. Real
//! Alembic, Flask-Migrate and Python's own reading of `STATEMENTS` are checked by the CI job
//! `alembic` (`.github/scripts/alembic-e2e.sh`) on PostgreSQL 15 to 19.

/// One literal of the revision's `STATEMENTS` tuple.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Statement<'a> {
    /// The literal's text as written in the revision, between its `"""` quotes.
    pub literal: &'a str,
    /// The SQL it holds, with the writer's escaping (`\\`, `\"`, `\r`, `\xNN`) undone.
    pub sql: String,
}

/// The `STATEMENTS` tuple of `revision`, in order.
///
/// # Panics
///
/// Panics when the revision has no `STATEMENTS` tuple in the writer's layout, or holds an escape
/// the writer never emits.
#[must_use]
pub fn statements(revision: &str) -> Vec<Statement<'_>> {
    let (_, mut rest) = revision
        .split_once("STATEMENTS = (\n")
        .expect("STATEMENTS tuple");
    let mut statements = Vec::new();
    while let Some(body) = rest.strip_prefix("    \"\"\"") {
        let mut sql = String::new();
        let mut chars = body.char_indices();
        let end = loop {
            match chars.next().expect("unterminated statement") {
                (i, '"') => break i,
                (_, '\\') => match chars.next().expect("escape").1 {
                    'r' => sql.push('\r'),
                    'x' => {
                        let hex: String = chars.by_ref().take(2).map(|(_, c)| c).collect();
                        sql.push(char::from(u8::from_str_radix(&hex, 16).expect("hex")));
                    }
                    c @ ('\\' | '"') => sql.push(c),
                    other => panic!("unexpected escape \\{other}"),
                },
                (_, c) => sql.push(c),
            }
        };
        statements.push(Statement {
            literal: &body[..end],
            sql,
        });
        rest = body[end..]
            .strip_prefix("\"\"\",\n")
            .expect("statement ends with \"\"\",");
    }
    assert!(rest.starts_with(")\n"), "STATEMENTS tuple ends with )");
    statements
}

/// The SQL of each statement of `revision`, in order.
///
/// # Panics
///
/// As [`statements`].
#[must_use]
pub fn statement_sql(revision: &str) -> Vec<String> {
    statements(revision).into_iter().map(|s| s.sql).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn undoes_the_writers_escaping() {
        let revision = "x\nSTATEMENTS = (\n    \"\"\"SELECT 1\"\"\",\n    \
                        \"\"\"a\\\\b\\\"c\\r\\x01\nd\"\"\",\n)\n\ndef upgrade():\n";
        assert_eq!(
            statements(revision),
            [
                Statement {
                    literal: "SELECT 1",
                    sql: "SELECT 1".to_owned(),
                },
                Statement {
                    literal: "a\\\\b\\\"c\\r\\x01\nd",
                    sql: "a\\b\"c\r\u{1}\nd".to_owned(),
                },
            ]
        );
    }
}
