\set ON_ERROR_STOP on
-- Run as the admin role directly against PostgreSQL (never through the pooler):
--   psql "$ADMIN_URL" -v app_pw="$APP_PW" -f bench/poolers/fixtures.sql
--
-- Roles are reused and never dropped: a connection pooler keeps sessions logged in as the
-- original role OID, and re-creating a role would break pooled sessions with "permission denied".

-- The audit schema of an earlier run belongs to the database's owner role
-- (`auditstream_owner_<database>_<hash>`). On managed PostgreSQL the admin role is not a
-- superuser, and setup leaves it with only the ADMIN option on that role (the managed PostgreSQL
-- self-grant rule of spec/history-table.md), which does not allow the drop. The admin joins the
-- role for the drop and leaves it again in the same statement, so the suite can run again on the
-- same database, as the `Poolers (cloud)` workflow does after every release.
DO $$
DECLARE
  schema_owner name;
  joined boolean := false;
BEGIN
  -- Keeps the list of dropped objects out of the outputs.
  PERFORM pg_catalog.set_config('client_min_messages', 'warning', true);
  SELECT pg_catalog.pg_get_userbyid(n.nspowner) INTO schema_owner
    FROM pg_catalog.pg_namespace AS n
   WHERE n.nspname = 'auditstream';
  IF schema_owner IS NOT NULL AND NOT pg_catalog.pg_has_role(current_user, schema_owner, 'USAGE') THEN
    EXECUTE pg_catalog.format('GRANT %I TO %I', schema_owner, current_user);
    joined := true;
  END IF;
  DROP SCHEMA IF EXISTS auditstream CASCADE;
  IF joined THEN
    EXECUTE pg_catalog.format('REVOKE %I FROM %I', schema_owner, current_user);
  END IF;
END
$$;
DROP TABLE IF EXISTS public.line_item, public.invoice, public.up_t, public.up_plain;

DO $$
BEGIN
  IF NOT EXISTS (SELECT 1 FROM pg_catalog.pg_roles WHERE rolname = 'auditstream_owner') THEN
    EXECUTE 'CREATE ROLE auditstream_owner NOLOGIN';
  END IF;
  IF NOT EXISTS (SELECT 1 FROM pg_catalog.pg_roles WHERE rolname = 'app_user') THEN
    EXECUTE 'CREATE ROLE app_user LOGIN';
  END IF;
  IF NOT pg_catalog.pg_has_role(current_user, 'auditstream_owner', 'USAGE') THEN
    EXECUTE pg_catalog.format('GRANT auditstream_owner TO %I', current_user);
  END IF;
  IF NOT pg_catalog.pg_has_role(current_user, 'app_user', 'USAGE') THEN
    EXECUTE pg_catalog.format('GRANT app_user TO %I', current_user);
  END IF;
END
$$;

-- Every ALTER ROLE ... PASSWORD writes a new SCRAM secret with a new salt, even for the same
-- password. Supavisor keeps the secret it fetched and fails the next logins until it reloads it,
-- so run.sh sets keep_app_pw when APP_URL already logs in, and the password is then left alone.
\if :{?keep_app_pw}
\else
\set keep_app_pw off
\endif
\if :keep_app_pw
ALTER ROLE app_user LOGIN;
\else
ALTER ROLE app_user LOGIN PASSWORD :'app_pw';
\endif

CREATE TABLE public.invoice (
  id int PRIMARY KEY,
  status text,
  total numeric,
  password_hash text
);

CREATE TABLE public.line_item (
  id int PRIMARY KEY,
  invoice_id int REFERENCES public.invoice(id) ON DELETE CASCADE,
  qty int
);

-- pgbench tables, seeded before capture triggers are installed so seeding is not audited.
CREATE TABLE public.up_t (
  id int PRIMARY KEY,
  v int NOT NULL DEFAULT 0
);

CREATE TABLE public.up_plain (
  id int PRIMARY KEY,
  v int NOT NULL DEFAULT 0
);

INSERT INTO public.up_t SELECT g FROM generate_series(1, 10000) AS g;
INSERT INTO public.up_plain SELECT g FROM generate_series(1, 10000) AS g;

GRANT SELECT, INSERT, UPDATE, DELETE, TRUNCATE ON public.invoice, public.line_item TO app_user;
GRANT SELECT, UPDATE ON public.up_t, public.up_plain TO app_user;
