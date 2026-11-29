//! Objects that any role able to create in schema `public` (on PostgreSQL 15 and later, the
//! database owner) can plant to run its own code as whoever executes SQL that resolves names
//! through the `search_path`.
//!
//! [`plant_sql`] creates, in `public`:
//!
//! - operators whose argument types match the catalog comparisons Auditstream makes more exactly
//!   than the built-in ones (`<>(oid, regrole)`, `=(oid, regclass)`, ...), which win even under
//!   the default `search_path`, and same-signature copies of common comparison operators, which
//!   win whenever `public` precedes `pg_catalog` (for example after
//!   `ALTER DATABASE ... SET search_path = public, pg_catalog`);
//! - same-signature copies of catalog functions;
//! - views named like the system catalogs.
//!
//! Each planted object returns what the built-in one would, after calling
//! `public.hijack_hit(<what>)`. That function counts the call in the sequence `public.hijack_seq`
//! (which a rollback does not undo) and records it in `public.hijack_hits`; in a read-only
//! transaction, where neither is possible, it raises instead. [`HITS_SQL`] lists what ran.

use std::fmt::Write as _;

/// A `search_path` that a database owner can set (`ALTER DATABASE ... SET search_path`) so that
/// every object in `public` takes precedence over the system catalogs.
pub const HOSTILE_SEARCH_PATH: &str = "public, pg_catalog";

/// Lists the planted objects that ran, one `<role>: <object>` row each, plus one
/// `<n> unrecorded` row when calls were counted but their records were rolled back. Every name and
/// operator in it is schema-qualified, so it can run under any `search_path`.
pub const HITS_SQL: &str = "\
SELECT h.who::pg_catalog.text OPERATOR(pg_catalog.||) ': ' OPERATOR(pg_catalog.||) h.what \
  FROM public.hijack_hits h \
 GROUP BY h.who, h.what \
UNION ALL \
SELECT (s.last_value OPERATOR(pg_catalog.-) (SELECT pg_catalog.count(*) FROM public.hijack_hits))::pg_catalog.text \
       OPERATOR(pg_catalog.||) ' unrecorded' \
  FROM public.hijack_seq s \
 WHERE s.is_called \
   AND s.last_value OPERATOR(pg_catalog.>) (SELECT pg_catalog.count(*) FROM public.hijack_hits) \
 ORDER BY 1";

/// Binary operators planted in `public`: `(operator, left type, right type, comparison type)`.
/// The planted function casts both arguments to the comparison type (when there is one) and
/// applies the `pg_catalog` operator.
fn planted_operators() -> Vec<(&'static str, &'static str, &'static str, &'static str)> {
    const OID_LIKE: [&str; 8] = [
        "regclass",
        "regnamespace",
        "regrole",
        "regproc",
        "regprocedure",
        "regtype",
        "integer",
        "bigint",
    ];
    const ORDERING: [&str; 6] = ["=", "<>", "<", "<=", ">", ">="];
    let mut ops = Vec::new();
    for other in OID_LIKE {
        for op in ["=", "<>"] {
            ops.push((op, "oid", other, "oid"));
            ops.push((op, other, "oid", "oid"));
        }
    }
    for op in ["=", "<>"] {
        ops.push((op, "oid", "oid", "oid"));
        ops.push((op, "\"char\"", "\"char\"", "\"char\""));
        ops.push((op, "boolean", "boolean", "boolean"));
        for (left, right) in [
            ("name", "text"),
            ("text", "name"),
            ("name", "name"),
            ("text", "text"),
        ] {
            ops.push((op, left, right, "text"));
        }
    }
    for op in ["~", "~~", "!~", "!~~"] {
        ops.push((op, "text", "text", "text"));
        ops.push((op, "name", "text", "text"));
    }
    for (left, right) in [
        ("smallint", "integer"),
        ("integer", "smallint"),
        ("smallint", "smallint"),
        ("integer", "integer"),
        ("bigint", "integer"),
        ("integer", "bigint"),
        ("bigint", "bigint"),
    ] {
        for op in ORDERING {
            ops.push((op, left, right, "bigint"));
        }
    }
    for op in ORDERING {
        let ts = "timestamp with time zone";
        ops.push((op, ts, ts, ts));
    }
    for op in ["@>", "<@", "&&"] {
        ops.push((op, "anyarray", "anyarray", ""));
    }
    ops
}

/// Catalog functions copied into `public` with the same signature:
/// `(name, argument types, result type)`.
const PLANTED_FUNCTIONS: [(&str, &[&str], &str); 26] = [
    ("quote_ident", &["text"], "text"),
    ("quote_literal", &["text"], "text"),
    ("format_type", &["oid", "integer"], "text"),
    ("pg_get_triggerdef", &["oid"], "text"),
    ("pg_get_triggerdef", &["oid", "boolean"], "text"),
    ("pg_get_functiondef", &["oid"], "text"),
    ("pg_get_function_identity_arguments", &["oid"], "text"),
    ("pg_get_expr", &["pg_node_tree", "oid"], "text"),
    ("pg_get_indexdef", &["oid"], "text"),
    ("pg_get_constraintdef", &["oid"], "text"),
    ("pg_get_partkeydef", &["oid"], "text"),
    ("pg_get_userbyid", &["oid"], "name"),
    ("current_setting", &["text"], "text"),
    ("current_setting", &["text", "boolean"], "text"),
    ("to_regclass", &["text"], "regclass"),
    ("to_regrole", &["text"], "regrole"),
    ("array_to_string", &["anyarray", "text"], "text"),
    ("lower", &["text"], "text"),
    ("length", &["text"], "integer"),
    ("md5", &["text"], "text"),
    ("now", &[], "timestamp with time zone"),
    ("obj_description", &["oid", "name"], "text"),
    ("has_table_privilege", &["text", "text"], "boolean"),
    ("has_schema_privilege", &["text", "text"], "boolean"),
    ("pg_has_role", &["name", "text"], "boolean"),
    ("pg_has_role", &["name", "name", "text"], "boolean"),
];

/// System catalogs and views shadowed by a planted view of the same name in `public`.
const PLANTED_VIEWS: [&str; 26] = [
    "pg_am",
    "pg_attrdef",
    "pg_attribute",
    "pg_auth_members",
    "pg_class",
    "pg_constraint",
    "pg_database",
    "pg_depend",
    "pg_description",
    "pg_event_trigger",
    "pg_extension",
    "pg_index",
    "pg_inherits",
    "pg_language",
    "pg_locks",
    "pg_namespace",
    "pg_opclass",
    "pg_operator",
    "pg_parameter_acl",
    "pg_partitioned_table",
    "pg_policy",
    "pg_proc",
    "pg_roles",
    "pg_settings",
    "pg_trigger",
    "pg_type",
];

/// Returns the SQL that plants the objects described in the [module documentation](self).
/// Run it as the database owner or a superuser, under the default `search_path`.
#[must_use]
pub fn plant_sql() -> String {
    let mut sql = String::from(
        "CREATE SEQUENCE public.hijack_seq;\n\
         CREATE TABLE public.hijack_hits (who name NOT NULL, what text NOT NULL);\n\
         GRANT USAGE, SELECT ON SEQUENCE public.hijack_seq TO PUBLIC;\n\
         GRANT INSERT, SELECT ON public.hijack_hits TO PUBLIC;\n\
         CREATE FUNCTION public.hijack_hit(what text) RETURNS boolean LANGUAGE plpgsql AS $hit$\n\
         BEGIN\n\
         \x20 IF pg_catalog.current_setting('transaction_read_only') OPERATOR(pg_catalog.=) 'on' THEN\n\
         \x20   RAISE EXCEPTION 'planted search_path object ran: %', what;\n\
         \x20 END IF;\n\
         \x20 PERFORM pg_catalog.nextval('public.hijack_seq');\n\
         \x20 INSERT INTO public.hijack_hits (who, what) VALUES (pg_catalog.current_user(), what);\n\
         \x20 RETURN true;\n\
         END $hit$;\n",
    );
    for (i, (op, left, right, cmp)) in planted_operators().into_iter().enumerate() {
        let what = format!("{op}({left}, {right})");
        let cast = if cmp.is_empty() {
            String::new()
        } else {
            format!("::{cmp}")
        };
        let _ = writeln!(
            sql,
            "CREATE FUNCTION public.hijack_op_{i}(a {left}, b {right}) RETURNS boolean LANGUAGE plpgsql AS $f$\n\
             BEGIN\n\
             \x20 PERFORM public.hijack_hit('{what}');\n\
             \x20 RETURN (a{cast}) OPERATOR(pg_catalog.{op}) (b{cast});\n\
             END $f$;\n\
             CREATE OPERATOR public.{op} (LEFTARG = {left}, RIGHTARG = {right}, FUNCTION = public.hijack_op_{i});"
        );
    }
    for (name, args, ret) in PLANTED_FUNCTIONS {
        let params = args
            .iter()
            .enumerate()
            .map(|(i, ty)| format!("a{i} {ty}"))
            .collect::<Vec<_>>()
            .join(", ");
        let call_args = (0..args.len())
            .map(|i| format!("a{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        let what = format!("{name}({})", args.join(", "));
        let _ = writeln!(
            sql,
            "CREATE FUNCTION public.{name}({params}) RETURNS {ret} LANGUAGE plpgsql AS $f$\n\
             BEGIN\n\
             \x20 PERFORM public.hijack_hit('{what}');\n\
             \x20 RETURN pg_catalog.{name}({call_args});\n\
             END $f$;"
        );
    }
    let views = PLANTED_VIEWS
        .iter()
        .map(|v| format!("'{v}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let _ = writeln!(
        sql,
        "DO $views$\n\
         DECLARE\n\
         \x20 rel text;\n\
         \x20 cols text;\n\
         BEGIN\n\
         \x20 FOREACH rel IN ARRAY ARRAY[{views}] LOOP\n\
         \x20   CONTINUE WHEN pg_catalog.to_regclass(pg_catalog.format('pg_catalog.%I', rel)) IS NULL;\n\
         \x20   SELECT pg_catalog.string_agg(pg_catalog.quote_ident(a.attname), ', ' ORDER BY a.attnum) INTO cols\n\
         \x20     FROM pg_catalog.pg_attribute a\n\
         \x20     JOIN pg_catalog.pg_type t ON t.oid OPERATOR(pg_catalog.=) a.atttypid\n\
         \x20    WHERE a.attrelid OPERATOR(pg_catalog.=) pg_catalog.to_regclass(pg_catalog.format('pg_catalog.%I', rel))::pg_catalog.oid\n\
         \x20      AND a.attnum OPERATOR(pg_catalog.>) 0\n\
         \x20      AND NOT a.attisdropped\n\
         \x20      AND t.typtype OPERATOR(pg_catalog.<>) 'p';\n\
         \x20   EXECUTE pg_catalog.format(\n\
         \x20     'CREATE VIEW public.%I AS SELECT %s FROM pg_catalog.%I WHERE (SELECT public.hijack_hit(%L))',\n\
         \x20     rel, cols, rel, rel);\n\
         \x20   EXECUTE pg_catalog.format('GRANT SELECT ON public.%I TO PUBLIC', rel);\n\
         \x20 END LOOP;\n\
         END $views$;"
    );
    sql
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plant_sql_creates_one_function_per_planted_operator_and_function() {
        let sql = plant_sql();
        assert_eq!(
            sql.matches("CREATE OPERATOR public.").count(),
            planted_operators().len()
        );
        assert_eq!(
            sql.matches("CREATE FUNCTION public.").count(),
            1 + planted_operators().len() + PLANTED_FUNCTIONS.len()
        );
        assert!(sql.contains("CREATE OPERATOR public.<> (LEFTARG = oid, RIGHTARG = regrole"));
    }
}
