/*
 * Research prototypes of native capture for #319. Not for production: each function does one part of
 * what auditstream.capture() does, so that its cost can be compared with the PL/pgSQL version.
 *
 *   rx_empty()   AFTER ROW trigger that returns at once.
 *   rx_actor()   reads the actor from a trailing comment of the statement, /x*auditstream='<base64url>'*x/,
 *                as capture() does in its fast path: base64url check and decode, at most 512 bytes, a JSON
 *                object with a string "type" among the five types and a non-empty string "id".
 *   rx_msg()     writes the event (both row images as JSON, table, operation, key) as a transactional
 *                logical message in the WAL.
 *   rx_insert()  inserts the event into the table named by its second argument through a saved SPI plan.
 *   rx_insert_simple()  inserts the same row straight into the table named by its third argument (a leaf
 *                partition), as logical replication applies a row: ExecSimpleRelationInsert, which checks
 *                the constraints and inserts the index entries, without planning or running an INSERT
 *                statement. The defaults (identity, event ID, clock, transaction ID, session user) are
 *                computed here, since that path does not apply them.
 *   rx_insert_cached()  the same insert, but the executor state (result relation, index info, compiled
 *                CHECK, partition and index expressions) is built once per session and reused. The table
 *                and its indexes are opened once per transaction, under the top transaction's resource
 *                owner, and closed before commit. A relcache invalidation of the table, its parent or an
 *                index makes the next call rebuild the state. Not handled: the trigger argument is
 *                resolved again only on a rebuild, so a search_path change does not reach it.
 */
#include "postgres.h"

#include "access/genam.h"
#include "access/htup_details.h"
#include "access/table.h"
#include "access/xact.h"
#include "catalog/dependency.h"
#include "catalog/partition.h"
#include "utils/inval.h"
#include "utils/memutils.h"
#include "utils/resowner.h"
#include "catalog/pg_type.h"
#include "commands/sequence.h"
#include "executor/executor.h"
#include "executor/execPartition.h"
#include "mb/pg_wchar.h"
#include "nodes/execnodes.h"
#include "utils/json.h"
#include "utils/jsonfuncs.h"
#include "utils/guc.h"
#include "catalog/namespace.h"
#include "parser/parse_relation.h"
#include "utils/array.h"
#include "utils/timestamp.h"
#include "utils/uuid.h"
#include "utils/xid8.h"
#include "commands/trigger.h"
#include "common/base64.h"
#include "executor/spi.h"
#include "fmgr.h"
#include "funcapi.h"
#include "lib/stringinfo.h"
#include "miscadmin.h"
#include "nodes/miscnodes.h"
#include "replication/message.h"
#include "storage/lmgr.h"
#include "tcop/tcopprot.h"
#include "utils/builtins.h"
#include "utils/jsonb.h"
#include "utils/lsyscache.h"
#include "utils/rel.h"

PG_MODULE_MAGIC;

PG_FUNCTION_INFO_V1(rx_empty);
PG_FUNCTION_INFO_V1(rx_actor);
PG_FUNCTION_INFO_V1(rx_msg);
PG_FUNCTION_INFO_V1(rx_insert);
PG_FUNCTION_INFO_V1(rx_last_actor);
PG_FUNCTION_INFO_V1(rx_insert_simple);
PG_FUNCTION_INFO_V1(rx_insert_cached);
PG_FUNCTION_INFO_V1(rx_capture);
PG_FUNCTION_INFO_V1(rx_capture_lp);
PG_FUNCTION_INFO_V1(rx_capture_msg);

static char last_actor[600] = "";

static TriggerData *
trigger_data(FunctionCallInfo fcinfo)
{
	if (!CALLED_AS_TRIGGER(fcinfo))
		elog(ERROR, "must be called as a trigger");
	return (TriggerData *) fcinfo->context;
}

Datum
rx_empty(PG_FUNCTION_ARGS)
{
	(void) trigger_data(fcinfo);
	return PointerGetDatum(NULL);
}

/* The value of a string member of a JSON object, or NULL. */
static JsonbValue *
member(Jsonb *jb, const char *key)
{
	JsonbValue	k;

	k.type = jbvString;
	k.val.string.val = (char *) key;
	k.val.string.len = strlen(key);
	return findJsonbValueFromContainer(&jb->root, JB_FOBJECT, &k);
}

/*
 * Resolves the actor of the current statement from its trailing comment. Returns the jsonb actor, or
 * NULL when there is none or it is invalid (capture() records actor_source 'invalid' then).
 */
static Jsonb *
resolve_comment_actor(void)
{
	const char *q = debug_query_string;
	const char *tag = "auditstream='";
	int			n, end, start, b64len, padded, declen;
	char	   *b64, *dec;
	Jsonb	   *jb;
	JsonbValue *t, *id;

	if (q == NULL)
		return NULL;
	n = strlen(q);
	end = n;
	while (end > 0 && strchr(" \t\n\r\f\v;", q[end - 1]) != NULL)
		end--;
	if (end < 4 || q[end - 1] != '/' || q[end - 2] != '*' || q[end - 3] != '\'')
		return NULL;
	/* Find the opening /x of the last comment and the tag right after it. */
	start = end - 3;
	while (start > 1 && !(q[start - 2] == '/' && q[start - 1] == '*'))
		start--;
	if (start <= 1 || end - 3 - start < (int) strlen(tag) ||
		strncmp(q + start, tag, strlen(tag)) != 0)
		return NULL;
	start += strlen(tag);
	b64len = end - 3 - start;
	if (b64len < 1 || b64len > 683 || b64len % 4 == 1)
		return NULL;
	padded = b64len + (4 - b64len % 4) % 4;
	b64 = palloc(padded + 1);
	for (int i = 0; i < b64len; i++)
	{
		char		c = q[start + i];

		if (c == '-')
			c = '+';
		else if (c == '_')
			c = '/';
		else if (!((c >= 'A' && c <= 'Z') || (c >= 'a' && c <= 'z') || (c >= '0' && c <= '9')))
			return NULL;
		b64[i] = c;
	}
	for (int i = b64len; i < padded; i++)
		b64[i] = '=';
	b64[padded] = '\0';
	dec = palloc(pg_b64_dec_len(padded) + 1);
	declen = pg_b64_decode(b64, padded, (uint8 *) dec, pg_b64_dec_len(padded));
	if (declen < 0 || declen > 512)
		return NULL;
	dec[declen] = '\0';
	{
		/* Invalid JSON must not abort the write: parse with a soft error (PostgreSQL 16+). */
		ErrorSaveContext escontext = {T_ErrorSaveContext};
		Datum		parsed;

		if (!DirectInputFunctionCallSafe(jsonb_in, dec, InvalidOid, -1, (Node *) &escontext, &parsed))
			return NULL;
		jb = DatumGetJsonbP(parsed);
	}
	if (!JB_ROOT_IS_OBJECT(jb))
		return NULL;
	t = member(jb, "type");
	id = member(jb, "id");
	if (t == NULL || t->type != jbvString || id == NULL || id->type != jbvString || id->val.string.len == 0)
		return NULL;
	if (!((t->val.string.len == 4 && strncmp(t->val.string.val, "user", 4) == 0) ||
		  (t->val.string.len == 7 && strncmp(t->val.string.val, "api_key", 7) == 0) ||
		  (t->val.string.len == 8 && strncmp(t->val.string.val, "ai_agent", 8) == 0) ||
		  (t->val.string.len == 7 && strncmp(t->val.string.val, "service", 7) == 0) ||
		  (t->val.string.len == 6 && strncmp(t->val.string.val, "system", 6) == 0)))
		return NULL;
	snprintf(last_actor, sizeof(last_actor), "%.*s/%.*s/comment",
			 t->val.string.len, t->val.string.val, id->val.string.len, id->val.string.val);
	return jb;
}

Datum
rx_actor(PG_FUNCTION_ARGS)
{
	(void) trigger_data(fcinfo);
	last_actor[0] = '\0';
	(void) resolve_comment_actor();
	return PointerGetDatum(NULL);
}

Datum
rx_last_actor(PG_FUNCTION_ARGS)
{
	PG_RETURN_TEXT_P(cstring_to_text(last_actor));
}

/* A row of the trigger's relation as JSON text. */
static char *
row_json(TriggerData *td, HeapTuple tuple)
{
	Datum		d = heap_copy_tuple_as_datum(tuple, RelationGetDescr(td->tg_relation));

	return text_to_cstring(DatumGetTextPP(DirectFunctionCall1(row_to_json, d)));
}

/* The value of the first key column (the trigger's first argument) of NEW, as text. */
static char *
key_value(TriggerData *td, bool *isnull)
{
	TupleDesc	desc = RelationGetDescr(td->tg_relation);
	int			attno = SPI_fnumber(desc, td->tg_trigger->tgargs[0]);
	Datum		v;
	Oid			typout;
	bool		varlena;

	if (attno <= 0)
		elog(ERROR, "no column %s", td->tg_trigger->tgargs[0]);
	v = heap_getattr(td->tg_newtuple, attno, desc, isnull);
	if (*isnull)
		return NULL;
	getTypeOutputInfo(TupleDescAttr(desc, attno - 1)->atttypid, &typout, &varlena);
	return OidOutputFunctionCall(typout, v);
}

Datum
rx_msg(PG_FUNCTION_ARGS)
{
	TriggerData *td = trigger_data(fcinfo);
	StringInfoData buf;
	bool		isnull;
	char	   *key;

	if (td->tg_trigger->tgnargs < 1)
		elog(ERROR, "rx_msg needs the key column as its first argument");
	key = key_value(td, &isnull);
	initStringInfo(&buf);
	appendStringInfo(&buf, "{\"schema_name\":\"%s\",\"table_name\":\"%s\",\"table_oid\":%u,\"op\":\"UPDATE\",",
					 get_namespace_name(RelationGetNamespace(td->tg_relation)),
					 RelationGetRelationName(td->tg_relation), RelationGetRelid(td->tg_relation));
	appendStringInfo(&buf, "\"record_id\":{\"%s\":%s},\"before\":%s,\"after\":%s}",
					 td->tg_trigger->tgargs[0], isnull ? "null" : key,
					 row_json(td, td->tg_trigtuple), row_json(td, td->tg_newtuple));
	LogLogicalMessage("auditstream", buf.data, buf.len, true, false);
	return PointerGetDatum(NULL);
}

static SPIPlanPtr insert_plan = NULL;
static char insert_table[NAMEDATALEN * 2 + 2] = "";

Datum
rx_insert(PG_FUNCTION_ARGS)
{
	TriggerData *td = trigger_data(fcinfo);
	Datum		values[6];
	char		nulls[6] = {' ', ' ', ' ', ' ', ' ', ' '};
	bool		isnull;
	char	   *key;
	StringInfoData rid;

	if (td->tg_trigger->tgnargs < 2)
		elog(ERROR, "rx_insert needs the key column and the history table as arguments");
	SPI_connect();
	if (insert_plan == NULL || strcmp(insert_table, td->tg_trigger->tgargs[1]) != 0)
	{
		Oid			types[6] = {TEXTOID, TEXTOID, OIDOID, TEXTOID, TEXTOID, TEXTOID};
		char	   *sql = psprintf(
			"INSERT INTO %s (source, schema_name, table_name, table_oid, op, record_id, before, after, "
			"changed, actor, context, actor_source, db_user, schema_version) "
			"VALUES ('db', $1, $2, $3, 'UPDATE', $4::jsonb, $5::jsonb, $6::jsonb, ARRAY['v'], NULL, NULL, NULL, "
			"session_user, 1)", td->tg_trigger->tgargs[1]);

		insert_plan = SPI_prepare(sql, 6, types);
		if (insert_plan == NULL)
			elog(ERROR, "SPI_prepare failed: %s", SPI_result_code_string(SPI_result));
		SPI_keepplan(insert_plan);
		strlcpy(insert_table, td->tg_trigger->tgargs[1], sizeof(insert_table));
	}
	key = key_value(td, &isnull);
	initStringInfo(&rid);
	appendStringInfo(&rid, "{\"%s\":%s}", td->tg_trigger->tgargs[0], isnull ? "null" : key);
	values[0] = CStringGetTextDatum(get_namespace_name(RelationGetNamespace(td->tg_relation)));
	values[1] = CStringGetTextDatum(RelationGetRelationName(td->tg_relation));
	values[2] = ObjectIdGetDatum(RelationGetRelid(td->tg_relation));
	values[3] = CStringGetTextDatum(rid.data);
	values[4] = CStringGetTextDatum(row_json(td, td->tg_trigtuple));
	values[5] = CStringGetTextDatum(row_json(td, td->tg_newtuple));
	if (SPI_execute_plan(insert_plan, values, nulls, false, 0) != SPI_OK_INSERT)
		elog(ERROR, "insert failed");
	SPI_finish();
	return PointerGetDatum(NULL);
}

/* Sets the value of the column named name in a virtual slot. */
static void
set_col(TupleTableSlot *slot, TupleDesc desc, const char *name, Datum value, bool isnull)
{
	int			attno = SPI_fnumber(desc, name);

	if (attno <= 0)
		elog(ERROR, "no column %s", name);
	slot->tts_values[attno - 1] = value;
	slot->tts_isnull[attno - 1] = isnull;
}

Datum
rx_insert_simple(PG_FUNCTION_ARGS)
{
	TriggerData *td = trigger_data(fcinfo);
	Oid			relid;
	Relation	rel;
	TupleDesc	desc;
	EState	   *estate;
	RangeTblEntry *rte;
	List	   *perminfos = NIL;
	ResultRelInfo *rri;
	TupleTableSlot *slot;
	bool		isnull;
	char	   *key;
	StringInfoData rid;
	Datum		changed_elem;

	if (td->tg_trigger->tgnargs < 3)
		elog(ERROR, "rx_insert_simple needs the key column, the history table and its leaf partition");
	relid = DatumGetObjectId(DirectFunctionCall1(regclassin, CStringGetDatum(td->tg_trigger->tgargs[2])));
	rel = table_open(relid, RowExclusiveLock);
	desc = RelationGetDescr(rel);

	estate = CreateExecutorState();
	rte = makeNode(RangeTblEntry);
	rte->rtekind = RTE_RELATION;
	rte->relid = relid;
	rte->relkind = rel->rd_rel->relkind;
	rte->rellockmode = RowExclusiveLock;
	addRTEPermissionInfo(&perminfos, rte);
	ExecInitRangeTable(estate, list_make1(rte), perminfos, bms_make_singleton(1));
	rri = makeNode(ResultRelInfo);
	InitResultRelInfo(rri, rel, 1, NULL, 0);
	estate->es_opened_result_relations = lappend(estate->es_opened_result_relations, rri);
	estate->es_output_cid = GetCurrentCommandId(true);
	ExecOpenIndices(rri, false);

	slot = ExecInitExtraTupleSlot(estate, desc, &TTSOpsVirtual);
	ExecClearTuple(slot);
	for (int i = 0; i < desc->natts; i++)
		slot->tts_isnull[i] = true;

	key = key_value(td, &isnull);
	initStringInfo(&rid);
	appendStringInfo(&rid, "{\"%s\":%s}", td->tg_trigger->tgargs[0], isnull ? "null" : key);
	changed_elem = CStringGetTextDatum("v");

	set_col(slot, desc, "id",
			Int64GetDatum(nextval_internal(getIdentitySequence(rel, SPI_fnumber(desc, "id"), false), false)), false);
	set_col(slot, desc, "event_id", DirectFunctionCall1(gen_random_uuid, (Datum) 0), false);
	set_col(slot, desc, "occurred_at", TimestampTzGetDatum(GetCurrentTimestamp()), false);
	set_col(slot, desc, "xact_id", FullTransactionIdGetDatum(GetTopFullTransactionId()), false);
	set_col(slot, desc, "source", CStringGetTextDatum("db"), false);
	set_col(slot, desc, "schema_name", CStringGetTextDatum(get_namespace_name(RelationGetNamespace(td->tg_relation))), false);
	set_col(slot, desc, "table_name", CStringGetTextDatum(RelationGetRelationName(td->tg_relation)), false);
	set_col(slot, desc, "table_oid", ObjectIdGetDatum(RelationGetRelid(td->tg_relation)), false);
	set_col(slot, desc, "op", CStringGetTextDatum("UPDATE"), false);
	set_col(slot, desc, "record_id", DirectFunctionCall1(jsonb_in, CStringGetDatum(rid.data)), false);
	set_col(slot, desc, "before", DirectFunctionCall1(jsonb_in, CStringGetDatum(row_json(td, td->tg_trigtuple))), false);
	set_col(slot, desc, "after", DirectFunctionCall1(jsonb_in, CStringGetDatum(row_json(td, td->tg_newtuple))), false);
	set_col(slot, desc, "changed",
			PointerGetDatum(construct_array(&changed_elem, 1, TEXTOID, -1, false, TYPALIGN_INT)), false);
	set_col(slot, desc, "db_user", CStringGetTextDatum(GetUserNameFromId(GetSessionUserId(), false)), false);
	set_col(slot, desc, "schema_version", Int16GetDatum(1), false);
	ExecStoreVirtualTuple(slot);

	ExecSimpleRelationInsert(rri, estate, slot);

	ExecCloseIndices(rri);
	ExecResetTupleTable(estate->es_tupleTable, false);
	FreeExecutorState(estate);
	table_close(rel, NoLock);
	return PointerGetDatum(NULL);
}

/* The values of the history row that rx_insert_simple() and rx_insert_cached() write. */
static void
fill_history_slot(TriggerData *td, TupleTableSlot *slot, TupleDesc desc, Oid seqid)
{
	bool		isnull;
	char	   *key = key_value(td, &isnull);
	StringInfoData rid;
	Datum		changed_elem = CStringGetTextDatum("v");

	ExecClearTuple(slot);
	for (int i = 0; i < desc->natts; i++)
		slot->tts_isnull[i] = true;
	initStringInfo(&rid);
	appendStringInfo(&rid, "{\"%s\":%s}", td->tg_trigger->tgargs[0], isnull ? "null" : key);
	set_col(slot, desc, "id", Int64GetDatum(nextval_internal(seqid, false)), false);
	set_col(slot, desc, "event_id", DirectFunctionCall1(gen_random_uuid, (Datum) 0), false);
	set_col(slot, desc, "occurred_at", TimestampTzGetDatum(GetCurrentTimestamp()), false);
	set_col(slot, desc, "xact_id", FullTransactionIdGetDatum(GetTopFullTransactionId()), false);
	set_col(slot, desc, "source", CStringGetTextDatum("db"), false);
	set_col(slot, desc, "schema_name", CStringGetTextDatum(get_namespace_name(RelationGetNamespace(td->tg_relation))), false);
	set_col(slot, desc, "table_name", CStringGetTextDatum(RelationGetRelationName(td->tg_relation)), false);
	set_col(slot, desc, "table_oid", ObjectIdGetDatum(RelationGetRelid(td->tg_relation)), false);
	set_col(slot, desc, "op", CStringGetTextDatum("UPDATE"), false);
	set_col(slot, desc, "record_id", DirectFunctionCall1(jsonb_in, CStringGetDatum(rid.data)), false);
	set_col(slot, desc, "before", DirectFunctionCall1(jsonb_in, CStringGetDatum(row_json(td, td->tg_trigtuple))), false);
	set_col(slot, desc, "after", DirectFunctionCall1(jsonb_in, CStringGetDatum(row_json(td, td->tg_newtuple))), false);
	set_col(slot, desc, "changed",
			PointerGetDatum(construct_array(&changed_elem, 1, TEXTOID, -1, false, TYPALIGN_INT)), false);
	set_col(slot, desc, "db_user", CStringGetTextDatum(GetUserNameFromId(GetSessionUserId(), false)), false);
	set_col(slot, desc, "schema_version", Int16GetDatum(1), false);
	ExecStoreVirtualTuple(slot);
}

typedef struct DirectCache
{
	MemoryContext cxt;			/* holds all of it, the EState's context included */
	char		key[NAMEDATALEN * 2 + 2];	/* rx_insert_cached(): the trigger argument it was built for */
	Oid			relid;			/* the leaf it inserts into */
	Oid			parentid;
	Oid			seqid;
	int			nindexes;
	Oid		   *index_oids;
	EState	   *estate;
	ResultRelInfo *rri;			/* ri_RelationDesc and ri_IndexRelationDescs[i] are NULL when closed */
	TupleDesc	desc;			/* a copy, not reference-counted, so the slot pins nothing */
	TupleTableSlot *slot;
	bool		stale;
} DirectCache;

/* [0] for rx_insert_cached(), [1] for rx_capture(); each backend keeps its own. */
static DirectCache *caches[2] = {NULL, NULL};
static bool callbacks_registered = false;

/* Opens what is not open yet in this transaction, under the top transaction's resource owner. */
static void
dcache_open(DirectCache *c)
{
	ResourceOwner saved = CurrentResourceOwner;

	CurrentResourceOwner = TopTransactionResourceOwner;
	if (c->rri->ri_RelationDesc == NULL)
		c->rri->ri_RelationDesc = table_open(c->relid, RowExclusiveLock);
	for (int i = 0; i < c->nindexes; i++)
		if (c->rri->ri_IndexRelationDescs[i] == NULL)
			c->rri->ri_IndexRelationDescs[i] = index_open(c->index_oids[i], RowExclusiveLock);
	CurrentResourceOwner = saved;
}

/* Closes what is open, keeping the locks until the end of the transaction. */
static void
dcache_close(DirectCache *c)
{
	ResourceOwner saved = CurrentResourceOwner;

	CurrentResourceOwner = TopTransactionResourceOwner;
	for (int i = 0; i < c->nindexes; i++)
	{
		/* Cleaned after each insert; set only by an insert that failed, whose pins are gone. */
		c->rri->ri_IndexRelationInfo[i]->ii_AmCache = NULL;
		if (c->rri->ri_IndexRelationDescs[i] != NULL)
			index_close(c->rri->ri_IndexRelationDescs[i], NoLock);
		c->rri->ri_IndexRelationDescs[i] = NULL;
	}
	if (c->rri->ri_RelationDesc != NULL)
		table_close(c->rri->ri_RelationDesc, NoLock);
	c->rri->ri_RelationDesc = NULL;
	CurrentResourceOwner = saved;
}

/* After an abort the resource owner releases the relations: only forget them. */
static void
dcache_forget(DirectCache *c)
{
	for (int i = 0; i < c->nindexes; i++)
	{
		c->rri->ri_IndexRelationInfo[i]->ii_AmCache = NULL;
		c->rri->ri_IndexRelationDescs[i] = NULL;
	}
	c->rri->ri_RelationDesc = NULL;
}

static void
dcache_xact_callback(XactEvent event, void *arg)
{
	for (int k = 0; k < 2; k++)
	{
		if (caches[k] == NULL)
			continue;
		switch (event)
		{
			case XACT_EVENT_PRE_COMMIT:
			case XACT_EVENT_PARALLEL_PRE_COMMIT:
			case XACT_EVENT_PRE_PREPARE:
				dcache_close(caches[k]);
				break;
			case XACT_EVENT_ABORT:
			case XACT_EVENT_PARALLEL_ABORT:
				dcache_forget(caches[k]);
				break;
			default:
				break;
		}
	}
}

static void
dcache_subxact_callback(SubXactEvent event, SubTransactionId mySubid, SubTransactionId parentSubid, void *arg)
{
	/* The pins of an insert that failed in the subtransaction are released: drop the BRIN state. */
	if (event != SUBXACT_EVENT_ABORT_SUB)
		return;
	for (int k = 0; k < 2; k++)
		if (caches[k] != NULL)
			for (int i = 0; i < caches[k]->nindexes; i++)
				caches[k]->rri->ri_IndexRelationInfo[i]->ii_AmCache = NULL;
}

static void
dcache_relcache_callback(Datum arg, Oid relid)
{
	for (int k = 0; k < 2; k++)
	{
		DirectCache *c = caches[k];

		if (c == NULL)
			continue;
		if (relid == InvalidOid || relid == c->relid || relid == c->parentid)
			c->stale = true;
		for (int i = 0; i < c->nindexes; i++)
			if (relid == c->index_oids[i])
				c->stale = true;
	}
}

static void
register_callbacks(void)
{
	if (callbacks_registered)
		return;
	CacheRegisterRelcacheCallback(dcache_relcache_callback, (Datum) 0);
	RegisterXactCallback(dcache_xact_callback, NULL);
	RegisterSubXactCallback(dcache_subxact_callback, NULL);
	callbacks_registered = true;
}

static void
dcache_drop(int k)
{
	DirectCache *c = caches[k];

	if (c == NULL)
		return;
	caches[k] = NULL;
	dcache_close(c);
	MemoryContextDelete(c->cxt);
}

/* Builds the executor state for inserting into relid, leaving the relations open in this transaction. */
static DirectCache *
dcache_build(Oid relid, const char *key)
{
	MemoryContext cxt = AllocSetContextCreate(TopMemoryContext, "auditstream_research direct cache",
											  ALLOCSET_DEFAULT_SIZES);
	MemoryContext old = MemoryContextSwitchTo(cxt);
	ResourceOwner saved = CurrentResourceOwner;
	DirectCache *c = palloc0(sizeof(DirectCache));
	RangeTblEntry *rte;
	List	   *perminfos = NIL;
	Relation	rel;

	c->cxt = cxt;
	strlcpy(c->key, key, sizeof(c->key));
	c->relid = relid;
	CurrentResourceOwner = TopTransactionResourceOwner;
	rel = table_open(c->relid, RowExclusiveLock);
	c->parentid = rel->rd_rel->relispartition ? get_partition_parent(c->relid, false) : InvalidOid;
	c->seqid = getIdentitySequence(rel, SPI_fnumber(RelationGetDescr(rel), "id"), false);
	c->desc = CreateTupleDescCopy(RelationGetDescr(rel));
	c->slot = MakeSingleTupleTableSlot(c->desc, &TTSOpsVirtual);

	c->estate = CreateExecutorState();
	MemoryContextSwitchTo(c->estate->es_query_cxt);
	rte = makeNode(RangeTblEntry);
	rte->rtekind = RTE_RELATION;
	rte->relid = c->relid;
	rte->relkind = rel->rd_rel->relkind;
	rte->rellockmode = RowExclusiveLock;
	addRTEPermissionInfo(&perminfos, rte);
	ExecInitRangeTable(c->estate, list_make1(rte), perminfos, bms_make_singleton(1));
	c->rri = makeNode(ResultRelInfo);
	InitResultRelInfo(c->rri, rel, 1, NULL, 0);
	ExecOpenIndices(c->rri, false);
	CurrentResourceOwner = saved;
	c->nindexes = c->rri->ri_NumIndices;
	c->index_oids = palloc(sizeof(Oid) * Max(c->nindexes, 1));
	for (int i = 0; i < c->nindexes; i++)
		c->index_oids[i] = RelationGetRelid(c->rri->ri_IndexRelationDescs[i]);
	MemoryContextSwitchTo(old);
	return c;
}

/* Inserts the row in c->slot, then drops what the insert left in the cache's per-row state. */
static void
dcache_insert(DirectCache *c)
{
	ResetPerTupleExprContext(c->estate);
	ExecSimpleRelationInsert(c->rri, c->estate, c->slot);
	for (int i = 0; i < c->nindexes; i++)
		index_insert_cleanup(c->rri->ri_IndexRelationDescs[i], c->rri->ri_IndexRelationInfo[i]);
	ResetPerTupleExprContext(c->estate);
	ExecClearTuple(c->slot);
}

Datum
rx_insert_cached(PG_FUNCTION_ARGS)
{
	TriggerData *td = trigger_data(fcinfo);
	const char *table;
	DirectCache *c;

	if (td->tg_trigger->tgnargs < 3)
		elog(ERROR, "rx_insert_cached needs the key column, the history table and its leaf partition");
	table = td->tg_trigger->tgargs[2];
	register_callbacks();
	c = caches[0];
	if (c != NULL && !c->stale && strcmp(c->key, table) == 0)
		dcache_open(c);			/* takes the locks, which may deliver an invalidation */
	if (c == NULL || c->stale || strcmp(c->key, table) != 0)
	{
		dcache_drop(0);
		caches[0] = c = dcache_build(DatumGetObjectId(DirectFunctionCall1(regclassin, CStringGetDatum(table))), table);
	}
	fill_history_slot(td, c->slot, c->desc, c->seqid);
	dcache_insert(c);
	return PointerGetDatum(NULL);
}

/* ---------------------------------------------------------------------------------------------
 * rx_capture(): auditstream.capture() for row-level UPDATE triggers, in C (E009).
 *
 * Covered, with the semantics of capture() in 0.2.6: the row images (to_jsonb of OLD and NEW), no
 * event when they are equal, record_id from a single key column, changed (the keys of after whose
 * value differs from before, in the order of after), the actor from set_config('auditstream.actor'),
 * then from a trailing comment /x*auditstream='<base64url>'*x/ in the last 4096 characters, then from
 * the claim sub of request.jwt.claims, with every check of the payload (type, id, tenant, onBehalfOf,
 * context) and 'invalid' when one fails. The event goes into auditstream.changes, routed to its
 * partition: the cached leaf when the row satisfies its partition constraint, else the leaf that
 * ExecFindPartition() finds, which becomes the cached one.
 *
 * Not covered, and an error when met: other operations and trigger levels, keys of several columns,
 * excluded columns, partitioned audited tables (four trigger arguments), the comment form with
 * several key='value' pairs, and a database encoding other than UTF8.
 * ------------------------------------------------------------------------------------------- */

static const char *const history_columns[] = {
	"id", "event_id", "occurred_at", "xact_id", "source", "schema_name", "table_name", "table_oid", "op",
	"record_id", "before", "after", "changed", "actor", "context", "actor_source", "db_user", "schema_version"
};

typedef struct Actor
{
	Jsonb	   *actor;
	Jsonb	   *context;
	const char *source;			/* NULL, set_config, comment, jwt or invalid */
} Actor;

static JsonbValue *
key_of(JsonbContainer *c, const char *key)
{
	JsonbValue	k;

	k.type = jbvString;
	k.val.string.val = (char *) key;
	k.val.string.len = strlen(key);
	return findJsonbValueFromContainer(c, JB_FOBJECT, &k);
}

static bool
nonempty_string(JsonbValue *v)
{
	return v != NULL && v->type == jbvString && v->val.string.len > 0;
}

static bool
is_object(JsonbValue *v)
{
	return v != NULL && v->type == jbvBinary && JsonContainerIsObject(v->val.binary.data);
}

/* An optional member: absent, or a non-empty string. */
static bool
optional_string(JsonbContainer *c, const char *key)
{
	JsonbValue *v = key_of(c, key);

	return v == NULL || nonempty_string(v);
}

static bool
valid_type_and_id(JsonbContainer *c)
{
	static const char *const types[] = {"user", "api_key", "ai_agent", "service", "system"};
	JsonbValue *t = key_of(c, "type");

	if (t == NULL || t->type != jbvString || !nonempty_string(key_of(c, "id")))
		return false;
	for (int i = 0; i < lengthof(types); i++)
		if (t->val.string.len == (int) strlen(types[i]) && memcmp(t->val.string.val, types[i], t->val.string.len) == 0)
			return true;
	return false;
}

static Jsonb *
parse_jsonb_soft(const char *s)
{
	ErrorSaveContext escontext = {T_ErrorSaveContext};
	Datum		d;

	if (!DirectInputFunctionCallSafe(jsonb_in, (char *) s, InvalidOid, -1, (Node *) &escontext, &d))
		return NULL;
	return DatumGetJsonbP(d);
}

static void
set_invalid(Actor *a)
{
	a->actor = NULL;
	a->context = NULL;
	a->source = "invalid";
}

/* The checks of capture() on a parsed payload from set_config or a comment. */
static void
actor_from_payload(Jsonb *payload, const char *source, Actor *a)
{
	JsonbContainer *root = &payload->root;
	JsonbValue *obo;
	JsonbValue *ctx;

	set_invalid(a);
	if (!JB_ROOT_IS_OBJECT(payload) || !valid_type_and_id(root) || !optional_string(root, "tenant"))
		return;
	obo = key_of(root, "onBehalfOf");
	if (obo != NULL &&
		(!is_object(obo) || !valid_type_and_id(obo->val.binary.data) ||
		 key_of(obo->val.binary.data, "onBehalfOf") != NULL || !optional_string(obo->val.binary.data, "tenant")))
		return;
	ctx = key_of(root, "context");
	if (ctx != NULL)
	{
		if (!is_object(ctx) ||
			!optional_string(ctx->val.binary.data, "requestId") || !optional_string(ctx->val.binary.data, "source") ||
			!optional_string(ctx->val.binary.data, "ip") || !optional_string(ctx->val.binary.data, "userAgent"))
			return;
		a->context = JsonbValueToJsonb(ctx);
		a->actor = DatumGetJsonbP(DirectFunctionCall2(jsonb_delete, JsonbPGetDatum(payload),
													  CStringGetTextDatum("context")));
	}
	else
		a->actor = payload;
	a->source = source;
}

/*
 * The base64url text of the statement's trailing actor comment, as capture() finds it, or NULL.
 * Positions are in bytes: every character compared is ASCII, which no UTF8 sequence contains.
 */
static char *
comment_tag(void)
{
	const char *q = debug_query_string;
	const char *tag = "auditstream='";
	int			n, start, chars = 0, end, open, blen;
	const char *tail, *body;

	if (q == NULL)
		return NULL;
	if (GetDatabaseEncoding() != PG_UTF8)
		elog(ERROR, "rx_capture covers UTF8 databases only");
	/* right(current_query(), 4096): the last 4096 characters. */
	n = strlen(q);
	start = n;
	while (start > 0 && chars < 4096)
	{
		start--;
		if ((q[start] & 0xC0) != 0x80)
			chars++;
	}
	tail = q + start;
	end = n - start;
	if (end == 0)
		return NULL;
	if (tail[end - 1] != '/')
	{
		if (strchr(" \t\n\r\f\v;", tail[end - 1]) == NULL)
			return NULL;
		while (end > 0 && strchr(" \t\n\r\f\v;", tail[end - 1]) != NULL)
			end--;
	}
	if (end < 4 || tail[end - 1] != '/' || tail[end - 2] != '*' ||
		memmem(tail, end, tag, strlen(tag)) == NULL)
		return NULL;
	/* The last '/' before the closing star and slash opens the comment. */
	open = end - 3;
	while (open >= 0 && tail[open] != '/')
		open--;
	if (open < 0 || open + 1 > end - 3 || tail[open + 1] != '*')
		return NULL;
	if (open > 0 ? tail[open - 1] == '*' : (start > 0 && q[start - 1] == '*'))
		return NULL;
	body = tail + open + 2;
	blen = (end - 2) - (open + 2);
	if (blen >= 14 && strncmp(body, tag, strlen(tag)) == 0 && body[blen - 1] == '\'' &&
		memchr(body + 13, '\'', blen - 14) == NULL)
		return pnstrdup(body + 13, blen - 14);
	if (memmem(body, blen, tag, strlen(tag)) != NULL)
		elog(ERROR, "rx_capture does not cover the comment form with several key='value' pairs");
	return NULL;
}

static void
resolve_actor(Actor *a)
{
	const char *raw = GetConfigOption("auditstream.actor", true, false);
	char	   *b64;

	a->actor = NULL;
	a->context = NULL;
	a->source = NULL;
	if (raw != NULL && raw[0] != '\0')
	{
		Jsonb	   *payload;

		if (strlen(raw) > 512 || (payload = parse_jsonb_soft(raw)) == NULL)
		{
			set_invalid(a);
			return;
		}
		actor_from_payload(payload, "set_config", a);
		return;
	}
	b64 = comment_tag();
	if (b64 != NULL)
	{
		int			len = strlen(b64);
		StringInfoData padded;
		bytea	   *decoded;
		int			dlen;
		char	   *text;
		Jsonb	   *payload;

		if (len < 1 || len > 683 || len % 4 == 1)
		{
			set_invalid(a);
			return;
		}
		initStringInfo(&padded);
		for (int i = 0; i < len; i++)
		{
			char		ch = b64[i];

			if (!((ch >= 'A' && ch <= 'Z') || (ch >= 'a' && ch <= 'z') || (ch >= '0' && ch <= '9') || ch == '_' || ch == '-'))
			{
				set_invalid(a);
				return;
			}
			appendStringInfoChar(&padded, ch == '-' ? '+' : ch == '_' ? '/' : ch);
		}
		for (int i = 0; i < (4 - len % 4) % 4; i++)
			appendStringInfoChar(&padded, '=');
		decoded = DatumGetByteaPP(DirectFunctionCall2(binary_decode, CStringGetTextDatum(padded.data),
													  CStringGetTextDatum("base64")));
		dlen = VARSIZE_ANY_EXHDR(decoded);
		if (dlen > 512 || !pg_verify_mbstr(PG_UTF8, VARDATA_ANY(decoded), dlen, true))
		{
			set_invalid(a);
			return;
		}
		text = pnstrdup(VARDATA_ANY(decoded), dlen);
		if ((payload = parse_jsonb_soft(text)) == NULL)
		{
			set_invalid(a);
			return;
		}
		actor_from_payload(payload, "comment", a);
		return;
	}
	raw = GetConfigOption("request.jwt.claims", true, false);
	if (raw != NULL && raw[0] != '\0')
	{
		Jsonb	   *claims = parse_jsonb_soft(raw);
		JsonbValue *sub;

		if (claims == NULL || !JB_ROOT_IS_OBJECT(claims))
		{
			set_invalid(a);
			return;
		}
		sub = key_of(&claims->root, "sub");
		if (sub != NULL && sub->type != jbvNull)
		{
			StringInfoData quoted;
			JsonbInState st = {0};
			JsonbValue	k, v;

			if (sub->type != jbvString || sub->val.string.len == 0)
			{
				set_invalid(a);
				return;
			}
			initStringInfo(&quoted);
			escape_json_with_len(&quoted, sub->val.string.val, sub->val.string.len);
			if (21 + quoted.len > 512)
			{
				set_invalid(a);
				return;
			}
			pushJsonbValue(&st, WJB_BEGIN_OBJECT, NULL);
			k.type = jbvString;
			k.val.string.val = "type";
			k.val.string.len = 4;
			pushJsonbValue(&st, WJB_KEY, &k);
			v.type = jbvString;
			v.val.string.val = "user";
			v.val.string.len = 4;
			pushJsonbValue(&st, WJB_VALUE, &v);
			k.val.string.val = "id";
			k.val.string.len = 2;
			pushJsonbValue(&st, WJB_KEY, &k);
			pushJsonbValue(&st, WJB_VALUE, sub);
			pushJsonbValue(&st, WJB_END_OBJECT, NULL);
			a->actor = JsonbValueToJsonb(st.result);
			a->source = "jwt";
		}
	}
}

/* The key column named by the first trigger argument, '["<column>"]'. */
static char *
single_key(const char *arg)
{
	Jsonb	   *jb = parse_jsonb_soft(arg);
	JsonbValue *v;

	if (jb == NULL || !JB_ROOT_IS_ARRAY(jb) || JB_ROOT_IS_SCALAR(jb) || JB_ROOT_COUNT(jb) != 1 ||
		(v = getIthJsonbValueFromContainer(&jb->root, 0)) == NULL || v->type != jbvString)
		elog(ERROR, "rx_capture covers a key of one column only, given as '[\"<column>\"]'");
	return pnstrdup(v->val.string.val, v->val.string.len);
}

static Jsonb *
row_jsonb(TriggerData *td, HeapTuple tuple)
{
	JsonTypeCategory cat;
	Oid			outfunc;

	json_categorize_type(td->tg_relation->rd_rel->reltype, true, &cat, &outfunc);
	return DatumGetJsonbP(datum_to_jsonb(heap_copy_tuple_as_datum(tuple, RelationGetDescr(td->tg_relation)),
										 cat, outfunc));
}

static bool
jsonb_values_equal(JsonbValue *a, JsonbValue *b)
{
	return compareJsonbContainers(&JsonbValueToJsonb(a)->root, &JsonbValueToJsonb(b)->root) == 0;
}

/* The keys of after whose value differs from before, in the order of after. */
static Datum
changed_keys(Jsonb *before, Jsonb *after)
{
	JsonbIterator *it = JsonbIteratorInit(&after->root);
	JsonbValue	k, v;
	JsonbIteratorToken tok;
	Datum	   *keys = palloc(sizeof(Datum) * Max(JB_ROOT_COUNT(after), 1));
	int			n = 0;

	while ((tok = JsonbIteratorNext(&it, &k, true)) != WJB_DONE)
	{
		JsonbValue *b;

		if (tok != WJB_KEY)
			continue;
		tok = JsonbIteratorNext(&it, &v, true);
		b = findJsonbValueFromContainer(&before->root, JB_FOBJECT, &k);
		if (b == NULL || !jsonb_values_equal(b, &v))
			keys[n++] = PointerGetDatum(cstring_to_text_with_len(k.val.string.val, k.val.string.len));
	}
	if (n == 0)
		return PointerGetDatum(construct_empty_array(TEXTOID));
	return PointerGetDatum(construct_array(keys, n, TEXTOID, -1, false, TYPALIGN_INT));
}

static Jsonb *
record_id_of(Jsonb *after, const char *key)
{
	JsonbInState st = {0};
	JsonbValue	k, nullv;
	JsonbValue *v;

	k.type = jbvString;
	k.val.string.val = (char *) key;
	k.val.string.len = strlen(key);
	v = findJsonbValueFromContainer(&after->root, JB_FOBJECT, &k);
	if (v == NULL)
	{
		nullv.type = jbvNull;
		v = &nullv;
	}
	pushJsonbValue(&st, WJB_BEGIN_OBJECT, NULL);
	pushJsonbValue(&st, WJB_KEY, &k);
	pushJsonbValue(&st, WJB_VALUE, v);
	pushJsonbValue(&st, WJB_END_OBJECT, NULL);
	return JsonbValueToJsonb(st.result);
}

/* The leaf partition of auditstream.changes for the row in slot, by the executor's own routing. */
static Oid
route_to_leaf(Oid rootid, TupleTableSlot *slot)
{
	EState	   *estate = CreateExecutorState();
	Relation	root = table_open(rootid, RowExclusiveLock);
	RangeTblEntry *rte = makeNode(RangeTblEntry);
	List	   *perminfos = NIL;
	ResultRelInfo *rootrri = makeNode(ResultRelInfo);
	ModifyTableState *mtstate = makeNode(ModifyTableState);
	PartitionTupleRouting *proute;
	ResultRelInfo *leaf;
	Oid			leafid;

	rte->rtekind = RTE_RELATION;
	rte->relid = rootid;
	rte->relkind = root->rd_rel->relkind;
	rte->rellockmode = RowExclusiveLock;
	addRTEPermissionInfo(&perminfos, rte);
	ExecInitRangeTable(estate, list_make1(rte), perminfos, bms_make_singleton(1));
	InitResultRelInfo(rootrri, root, 1, NULL, 0);
	mtstate->ps.plan = NULL;
	mtstate->ps.state = estate;
	mtstate->operation = CMD_INSERT;
	mtstate->resultRelInfo = rootrri;
	proute = ExecSetupPartitionTupleRouting(estate, root);
	leaf = ExecFindPartition(mtstate, rootrri, proute, slot, estate);
	leafid = RelationGetRelid(leaf->ri_RelationDesc);
	ExecCleanupTupleRouting(mtstate, proute);
	FreeExecutorState(estate);
	table_close(root, NoLock);
	return leafid;
}

/* The leaf has exactly the columns of the history table, at the positions of the root. */
static void
check_history_layout(Relation root, DirectCache *c)
{
	TupleDesc	rd = RelationGetDescr(root);
	int			live = 0;

	if (rd->natts != c->desc->natts)
		elog(ERROR, "rx_capture: the partition's columns differ from auditstream.changes");
	for (int i = 0; i < rd->natts; i++)
	{
		Form_pg_attribute ra = TupleDescAttr(rd, i);
		Form_pg_attribute la = TupleDescAttr(c->desc, i);
		bool		known = false;

		if (ra->attisdropped || la->attisdropped || ra->atttypid != la->atttypid ||
			strcmp(NameStr(ra->attname), NameStr(la->attname)) != 0)
			elog(ERROR, "rx_capture covers partitions laid out like auditstream.changes, without dropped columns");
		for (int j = 0; j < lengthof(history_columns); j++)
			if (strcmp(NameStr(ra->attname), history_columns[j]) == 0)
				known = true;
		if (!known)
			elog(ERROR, "rx_capture: auditstream.changes has a column it does not fill: %s", NameStr(ra->attname));
		live++;
	}
	if (live != lengthof(history_columns))
		elog(ERROR, "rx_capture: auditstream.changes lacks columns it fills");
}

typedef struct CaptureEvent
{
	char	   *key;
	Jsonb	   *before;
	Jsonb	   *after;
	Jsonb	   *record_id;
	Datum		changed;
	Actor		actor;
} CaptureEvent;

/* The event capture() records for this row-level UPDATE; false when the row images are equal. */
static bool
build_event(FunctionCallInfo fcinfo, const char *fn, CaptureEvent *ev)
{
	TriggerData *td = trigger_data(fcinfo);
	Trigger    *tg = td->tg_trigger;

	if (!TRIGGER_FIRED_AFTER(td->tg_event) || !TRIGGER_FIRED_FOR_ROW(td->tg_event) ||
		!TRIGGER_FIRED_BY_UPDATE(td->tg_event))
		elog(ERROR, "%s covers AFTER UPDATE FOR EACH ROW triggers only", fn);
	if (tg->tgnargs != 2 || strcmp(tg->tgargs[1], "[]") != 0)
		elog(ERROR, "%s covers two trigger arguments, without excluded columns", fn);
	ev->key = single_key(tg->tgargs[0]);
	ev->before = row_jsonb(td, td->tg_trigtuple);
	ev->after = row_jsonb(td, td->tg_newtuple);
	if (compareJsonbContainers(&ev->after->root, &ev->before->root) == 0)
		return false;
	resolve_actor(&ev->actor);
	ev->record_id = record_id_of(ev->after, ev->key);
	ev->changed = changed_keys(ev->before, ev->after);
	return true;
}

/*
 * rx_capture() and rx_capture_lp() (E020). On its cached path rx_capture() locks only the leaf partition
 * and its indexes; rx_capture_lp() first takes RowExclusiveLock on the leaf's parent, as an INSERT through
 * the parent does, so that the parent is locked before the leaf (E011 found deadlocks with DDL on the
 * history without it).
 */
static Datum
capture_native(FunctionCallInfo fcinfo, const char *fn, bool lock_parent)
{
	TriggerData *td = trigger_data(fcinfo);
	CaptureEvent ev;
	DirectCache *c;
	Oid			rootid;
	Relation	root;
	TupleDesc	desc;
	TupleTableSlot *slot;
	Oid			seqid;
	Actor		a;
	bool		routed;

	if (!build_event(fcinfo, fn, &ev))
		return PointerGetDatum(NULL);
	a = ev.actor;

	register_callbacks();
	c = caches[1];
	if (lock_parent && c != NULL && !c->stale && OidIsValid(c->parentid))
		LockRelationOid(c->parentid, RowExclusiveLock);	/* may deliver an invalidation too */
	if (c != NULL && !c->stale)
		dcache_open(c);			/* takes the locks, which may deliver an invalidation */
	if (c != NULL && !c->stale)
	{
		desc = c->desc;
		slot = c->slot;
		seqid = c->seqid;
		rootid = c->parentid;
	}
	else
	{
		/* No usable leaf yet: fill a slot of the root and route it. */
		rootid = get_relname_relid("changes", get_namespace_oid("auditstream", false));
		if (!OidIsValid(rootid))
			elog(ERROR, "rx_capture: no auditstream.changes");
		root = table_open(rootid, RowExclusiveLock);
		desc = CreateTupleDescCopy(RelationGetDescr(root));
		seqid = getIdentitySequence(root, SPI_fnumber(desc, "id"), false);
		table_close(root, NoLock);
		slot = MakeSingleTupleTableSlot(desc, &TTSOpsVirtual);
	}

	ExecClearTuple(slot);
	for (int i = 0; i < desc->natts; i++)
		slot->tts_isnull[i] = true;
	set_col(slot, desc, "id", Int64GetDatum(nextval_internal(seqid, false)), false);
	set_col(slot, desc, "event_id", DirectFunctionCall1(gen_random_uuid, (Datum) 0), false);
	set_col(slot, desc, "occurred_at", TimestampTzGetDatum(GetCurrentTimestamp()), false);
	set_col(slot, desc, "xact_id", FullTransactionIdGetDatum(GetTopFullTransactionId()), false);
	set_col(slot, desc, "source", CStringGetTextDatum("db"), false);
	set_col(slot, desc, "schema_name", CStringGetTextDatum(get_namespace_name(RelationGetNamespace(td->tg_relation))), false);
	set_col(slot, desc, "table_name", CStringGetTextDatum(RelationGetRelationName(td->tg_relation)), false);
	set_col(slot, desc, "table_oid", ObjectIdGetDatum(RelationGetRelid(td->tg_relation)), false);
	set_col(slot, desc, "op", CStringGetTextDatum("UPDATE"), false);
	set_col(slot, desc, "record_id", JsonbPGetDatum(ev.record_id), false);
	set_col(slot, desc, "before", JsonbPGetDatum(ev.before), false);
	set_col(slot, desc, "after", JsonbPGetDatum(ev.after), false);
	set_col(slot, desc, "changed", ev.changed, false);
	set_col(slot, desc, "actor", a.actor ? JsonbPGetDatum(a.actor) : (Datum) 0, a.actor == NULL);
	set_col(slot, desc, "context", a.context ? JsonbPGetDatum(a.context) : (Datum) 0, a.context == NULL);
	set_col(slot, desc, "actor_source", a.source ? CStringGetTextDatum(a.source) : (Datum) 0, a.source == NULL);
	set_col(slot, desc, "db_user", CStringGetTextDatum(GetUserNameFromId(GetSessionUserId(), false)), false);
	set_col(slot, desc, "schema_version", Int16GetDatum(1), false);
	ExecStoreVirtualTuple(slot);

	routed = (c != NULL && !c->stale);
	if (routed)
	{
		ResetPerTupleExprContext(c->estate);
		routed = ExecPartitionCheck(c->rri, slot, c->estate, false);
	}
	if (!routed)
	{
		/* The row belongs to another leaf (or there is none yet): route it and cache that leaf. */
		TupleTableSlot *row = MakeSingleTupleTableSlot(CreateTupleDescCopy(desc), &TTSOpsVirtual);
		Oid			leafid;

		ExecCopySlot(row, slot);
		if (c == NULL || c->stale)
			rootid = get_relname_relid("changes", get_namespace_oid("auditstream", false));
		leafid = route_to_leaf(rootid, row);
		dcache_drop(1);
		caches[1] = c = dcache_build(leafid, "auditstream.changes");
		root = table_open(rootid, NoLock);
		check_history_layout(root, c);
		table_close(root, NoLock);
		ExecCopySlot(c->slot, row);
		ExecDropSingleTupleTableSlot(row);
	}
	dcache_insert(c);
	return PointerGetDatum(NULL);
}

Datum
rx_capture(PG_FUNCTION_ARGS)
{
	return capture_native(fcinfo, "rx_capture", false);
}

Datum
rx_capture_lp(PG_FUNCTION_ARGS)
{
	return capture_native(fcinfo, "rx_capture_lp", true);
}

static void
append_jsonb(StringInfo buf, Jsonb *jb)
{
	(void) JsonbToCString(buf, &jb->root, VARSIZE(jb));
}

static void
append_json_string(StringInfo buf, const char *s)
{
	escape_json(buf, s);
}

/*
 * rx_capture_msg(): the event of rx_capture(), written to the WAL as a transactional logical message
 * with prefix 'auditstream' instead of inserted. The message is a JSON object with the history
 * columns a consumer cannot compute: event_id, occurred_at (ISO 8601 with offset), xact_id, schema_name,
 * table_name, table_oid, op, record_id, before, after, changed, actor, context, actor_source (the
 * last three only when not null) and db_user.
 */
Datum
rx_capture_msg(PG_FUNCTION_ARGS)
{
	TriggerData *td = trigger_data(fcinfo);
	CaptureEvent ev;
	StringInfoData buf;
	ArrayType  *arr;
	Datum	   *elems;
	bool	   *nulls;
	int			nelems;

	if (!build_event(fcinfo, "rx_capture_msg", &ev))
		return PointerGetDatum(NULL);
	initStringInfo(&buf);
	appendStringInfoString(&buf, "{\"event_id\":\"");
	appendStringInfoString(&buf, DatumGetCString(DirectFunctionCall1(uuid_out, DirectFunctionCall1(gen_random_uuid, (Datum) 0))));
	appendStringInfoString(&buf, "\",\"occurred_at\":");
	append_json_string(&buf, timestamptz_to_str(GetCurrentTimestamp()));
	appendStringInfo(&buf, ",\"xact_id\":" UINT64_FORMAT ",\"schema_name\":",
					 U64FromFullTransactionId(GetTopFullTransactionId()));
	append_json_string(&buf, get_namespace_name(RelationGetNamespace(td->tg_relation)));
	appendStringInfoString(&buf, ",\"table_name\":");
	append_json_string(&buf, RelationGetRelationName(td->tg_relation));
	appendStringInfo(&buf, ",\"table_oid\":%u,\"op\":\"UPDATE\",\"record_id\":", RelationGetRelid(td->tg_relation));
	append_jsonb(&buf, ev.record_id);
	appendStringInfoString(&buf, ",\"before\":");
	append_jsonb(&buf, ev.before);
	appendStringInfoString(&buf, ",\"after\":");
	append_jsonb(&buf, ev.after);
	appendStringInfoString(&buf, ",\"changed\":[");
	arr = DatumGetArrayTypeP(ev.changed);
	deconstruct_array(arr, TEXTOID, -1, false, TYPALIGN_INT, &elems, &nulls, &nelems);
	for (int i = 0; i < nelems; i++)
	{
		if (i > 0)
			appendStringInfoChar(&buf, ',');
		append_json_string(&buf, TextDatumGetCString(elems[i]));
	}
	appendStringInfoChar(&buf, ']');
	if (ev.actor.actor != NULL)
	{
		appendStringInfoString(&buf, ",\"actor\":");
		append_jsonb(&buf, ev.actor.actor);
	}
	if (ev.actor.context != NULL)
	{
		appendStringInfoString(&buf, ",\"context\":");
		append_jsonb(&buf, ev.actor.context);
	}
	if (ev.actor.source != NULL)
	{
		appendStringInfoString(&buf, ",\"actor_source\":");
		append_json_string(&buf, ev.actor.source);
	}
	appendStringInfoString(&buf, ",\"db_user\":");
	append_json_string(&buf, GetUserNameFromId(GetSessionUserId(), false));
	appendStringInfoChar(&buf, '}');
	LogLogicalMessage("auditstream", buf.data, buf.len, true, false);
	return PointerGetDatum(NULL);
}
