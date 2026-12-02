/*
 * auditstream_decoder: a research logical decoding output plugin for #319 (E018). Not for production.
 *
 * It turns the row changes of the tables named by the option "tables" into history events while the WAL
 * is decoded, so that nothing runs in the writing transaction. One line of JSON per row change:
 *
 *   {"lsn", "xact_id", "occurred_at" (the commit time), "schema_name", "table_name", "table_oid", "op",
 *    "record_id" (the primary key's columns), "before", "after", "changed" (UPDATE: the keys of after whose
 *    value differs from before), and "actor", "context", "actor_source" when the transaction gave one}
 *
 * The actor: a transactional logical message with the prefix "auditstream.actor" whose content is the
 * actor payload of capture() (a JSON object with "type" and "id", optional "tenant", "onBehalfOf" and
 * "context"), checked as capture() checks it. It applies to the changes after it in the same transaction,
 * in WAL order; a later message replaces it. A payload that fails the checks gives actor_source "invalid".
 *
 * An UPDATE that changes no column's value gives no event, as in capture().
 *
 * Row images: with REPLICA IDENTITY FULL the old row is in the WAL; a column stored out of line and not
 * changed is not in the new row, so its value is taken from the old row. Without the old value it is null
 * and the column is listed in "unchanged_toast".
 *
 * Option "skip_origin" (default true): changes made in a session with a replication origin are not
 * decoded at all (filter_by_origin_cb runs before they are queued), so a consumer that marks its own
 * writes with an origin does not decode them again.
 *
 * Not covered: db_user (the WAL does not carry the role that made a change), streamed and two-phase
 * transactions, tables without a primary key (record_id is then empty).
 */
#include "postgres.h"

#include "access/htup_details.h"
#include "access/transam.h"
#include "catalog/pg_type.h"
#include "common/hashfn.h"
#include "fmgr.h"
#include "lib/stringinfo.h"
#include "nodes/miscnodes.h"
#include "replication/logical.h"
#include "replication/origin.h"
#include "replication/output_plugin.h"
#include "replication/reorderbuffer.h"
#include "utils/builtins.h"
#include "utils/inval.h"
#include "utils/json.h"
#include "utils/jsonb.h"
#include "utils/jsonfuncs.h"
#include "utils/lsyscache.h"
#include "utils/memutils.h"
#include "utils/pg_lsn.h"
#include "utils/rel.h"
#include "utils/relcache.h"
#include "utils/timestamp.h"
#include "varatt.h"

PG_MODULE_MAGIC;

extern void _PG_output_plugin_init(OutputPluginCallbacks *cb);

typedef struct Actor
{
	Jsonb	   *actor;
	Jsonb	   *context;
	const char *source;			/* NULL, message or invalid */
} Actor;

typedef struct RelInfo
{
	Oid			relid;			/* hash key */
	bool		valid;
	bool		included;
	JsonTypeCategory cat;
	Oid			outfunc;
	int			nkeys;
	AttrNumber	keys[INDEX_MAX_KEYS];
} RelInfo;

typedef struct DecoderData
{
	MemoryContext context;		/* reset after every change */
	MemoryContext txn_context;	/* the current transaction's actor */
	List	   *tables;			/* "schema.table" strings */
	bool		skip_origin;
	Actor		actor;
} DecoderData;

static HTAB *relinfo_hash = NULL;

/* ------------------------------------------------------------------------------------------------
 * The checks of capture() on an actor payload (the same code as auditstream_research.c).
 * ---------------------------------------------------------------------------------------------- */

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

static void
set_invalid(Actor *a)
{
	a->actor = NULL;
	a->context = NULL;
	a->source = "invalid";
}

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

/* ------------------------------------------------------------------------------------------------
 * Relations
 * ---------------------------------------------------------------------------------------------- */

static void
relinfo_invalidate(Datum arg, Oid relid)
{
	HASH_SEQ_STATUS status;
	RelInfo    *ri;

	if (relinfo_hash == NULL)
		return;
	hash_seq_init(&status, relinfo_hash);
	while ((ri = hash_seq_search(&status)) != NULL)
		if (relid == InvalidOid || ri->relid == relid)
			ri->valid = false;
}

static RelInfo *
relinfo_get(DecoderData *data, Relation rel)
{
	Oid			relid = RelationGetRelid(rel);
	bool		found;
	RelInfo    *ri;

	if (relinfo_hash == NULL)
	{
		HASHCTL		ctl;

		ctl.keysize = sizeof(Oid);
		ctl.entrysize = sizeof(RelInfo);
		ctl.hcxt = CacheMemoryContext;
		relinfo_hash = hash_create("auditstream_decoder relations", 64, &ctl, HASH_ELEM | HASH_BLOBS | HASH_CONTEXT);
		CacheRegisterRelcacheCallback(relinfo_invalidate, (Datum) 0);
	}
	ri = hash_search(relinfo_hash, &relid, HASH_ENTER, &found);
	if (!found || !ri->valid)
	{
		char	   *nsp = get_namespace_name(RelationGetNamespace(rel));
		char	   *name = psprintf("%s.%s", nsp, RelationGetRelationName(rel));
		ListCell   *lc;
		Bitmapset  *pk;
		int			k = -1;

		ri->included = false;
		foreach(lc, data->tables)
			if (strcmp((char *) lfirst(lc), name) == 0)
				ri->included = true;
		json_categorize_type(rel->rd_rel->reltype, true, &ri->cat, &ri->outfunc);
		ri->nkeys = 0;
		pk = RelationGetIndexAttrBitmap(rel, INDEX_ATTR_BITMAP_PRIMARY_KEY);
		while ((k = bms_next_member(pk, k)) >= 0 && ri->nkeys < INDEX_MAX_KEYS)
			ri->keys[ri->nkeys++] = k + FirstLowInvalidHeapAttributeNumber;
		ri->valid = true;
	}
	return ri;
}

/* ------------------------------------------------------------------------------------------------
 * Row images
 * ---------------------------------------------------------------------------------------------- */

static bool
is_ondisk_toast(Form_pg_attribute att, Datum value, bool isnull)
{
	return !isnull && att->attlen == -1 && VARATT_IS_EXTERNAL_ONDISK(DatumGetPointer(value));
}

/*
 * The row as jsonb. Values stored out of line that the WAL did not carry are taken from fill (the old
 * row) when it has them, else set to null and their names appended to missing.
 */
static Jsonb *
row_image(RelInfo *ri, TupleDesc desc, HeapTuple tuple, HeapTuple fill, StringInfo missing)
{
	Datum	   *values = palloc(sizeof(Datum) * desc->natts);
	bool	   *nulls = palloc(sizeof(bool) * desc->natts);
	Datum	   *fvalues = NULL;
	bool	   *fnulls = NULL;
	HeapTuple	built;

	heap_deform_tuple(tuple, desc, values, nulls);
	for (int i = 0; i < desc->natts; i++)
	{
		Form_pg_attribute att = TupleDescAttr(desc, i);

		if (att->attisdropped || !is_ondisk_toast(att, values[i], nulls[i]))
			continue;
		if (fill != NULL && fvalues == NULL)
		{
			fvalues = palloc(sizeof(Datum) * desc->natts);
			fnulls = palloc(sizeof(bool) * desc->natts);
			heap_deform_tuple(fill, desc, fvalues, fnulls);
		}
		if (fvalues != NULL && !is_ondisk_toast(att, fvalues[i], fnulls[i]))
		{
			values[i] = fvalues[i];
			nulls[i] = fnulls[i];
		}
		else
		{
			nulls[i] = true;
			if (missing->len > 0)
				appendStringInfoChar(missing, ',');
			escape_json(missing, NameStr(att->attname));
		}
	}
	built = heap_form_tuple(desc, values, nulls);
	return DatumGetJsonbP(datum_to_jsonb(heap_copy_tuple_as_datum(built, desc), ri->cat, ri->outfunc));
}

static void
append_jsonb(StringInfo buf, Jsonb *jb)
{
	(void) JsonbToCString(buf, &jb->root, VARSIZE(jb));
}

/* The primary key's columns of row, as an object. */
static void
append_record_id(StringInfo buf, RelInfo *ri, TupleDesc desc, Jsonb *row)
{
	appendStringInfoChar(buf, '{');
	for (int i = 0; i < ri->nkeys; i++)
	{
		const char *name = NameStr(TupleDescAttr(desc, ri->keys[i] - 1)->attname);
		JsonbValue *v = key_of(&row->root, name);

		if (i > 0)
			appendStringInfoChar(buf, ',');
		escape_json(buf, name);
		appendStringInfoChar(buf, ':');
		if (v == NULL)
			appendStringInfoString(buf, "null");
		else
			append_jsonb(buf, JsonbValueToJsonb(v));
	}
	appendStringInfoChar(buf, '}');
}

/* The keys of after whose value differs from before, in the order of after, as a JSON array. */
static void
append_changed(StringInfo buf, Jsonb *before, Jsonb *after)
{
	JsonbIterator *it = JsonbIteratorInit(&after->root);
	JsonbValue	k, v;
	JsonbIteratorToken tok;
	bool		first = true;

	appendStringInfoChar(buf, '[');
	while ((tok = JsonbIteratorNext(&it, &k, true)) != WJB_DONE)
	{
		JsonbValue *b;

		if (tok != WJB_KEY)
			continue;
		tok = JsonbIteratorNext(&it, &v, true);
		b = findJsonbValueFromContainer(&before->root, JB_FOBJECT, &k);
		if (b == NULL ||
			compareJsonbContainers(&JsonbValueToJsonb(b)->root, &JsonbValueToJsonb(&v)->root) != 0)
		{
			if (!first)
				appendStringInfoChar(buf, ',');
			first = false;
			escape_json_with_len(buf, k.val.string.val, k.val.string.len);
		}
	}
	appendStringInfoChar(buf, ']');
}

/* ------------------------------------------------------------------------------------------------
 * Callbacks
 * ---------------------------------------------------------------------------------------------- */

static void
dec_startup(LogicalDecodingContext *ctx, OutputPluginOptions *opt, bool is_init)
{
	DecoderData *data = palloc0(sizeof(DecoderData));
	ListCell   *lc;

	data->context = AllocSetContextCreate(ctx->context, "auditstream_decoder change", ALLOCSET_DEFAULT_SIZES);
	data->txn_context = AllocSetContextCreate(ctx->context, "auditstream_decoder transaction", ALLOCSET_DEFAULT_SIZES);
	data->skip_origin = true;
	foreach(lc, ctx->output_plugin_options)
	{
		DefElem    *elem = lfirst(lc);
		char	   *val = elem->arg ? strVal(elem->arg) : NULL;

		if (strcmp(elem->defname, "tables") == 0 && val != NULL)
		{
			char	   *s = pstrdup(val);
			char	   *tok;

			for (tok = strtok(s, ","); tok != NULL; tok = strtok(NULL, ","))
				data->tables = lappend(data->tables, pstrdup(tok));
		}
		else if (strcmp(elem->defname, "skip_origin") == 0 && val != NULL)
		{
			if (!parse_bool(val, &data->skip_origin))
				ereport(ERROR, errmsg("could not parse value \"%s\" for parameter \"skip_origin\"", val));
		}
		else
			ereport(ERROR, errmsg("option \"%s\" = \"%s\" is unknown", elem->defname, val ? val : "(null)"));
	}
	ctx->output_plugin_private = data;
	opt->output_type = OUTPUT_PLUGIN_TEXTUAL_OUTPUT;
	opt->receive_rewrites = false;
}

static void
dec_shutdown(LogicalDecodingContext *ctx)
{
	DecoderData *data = ctx->output_plugin_private;

	MemoryContextDelete(data->context);
	MemoryContextDelete(data->txn_context);
}

static bool
dec_filter_origin(LogicalDecodingContext *ctx, ReplOriginId origin_id)
{
	DecoderData *data = ctx->output_plugin_private;

	return data->skip_origin && origin_id != InvalidReplOriginId;
}

static void
dec_begin(LogicalDecodingContext *ctx, ReorderBufferTXN *txn)
{
	DecoderData *data = ctx->output_plugin_private;

	MemoryContextReset(data->txn_context);
	data->actor.actor = NULL;
	data->actor.context = NULL;
	data->actor.source = NULL;
}

static void
dec_commit(LogicalDecodingContext *ctx, ReorderBufferTXN *txn, XLogRecPtr commit_lsn)
{
}

static void
dec_message(LogicalDecodingContext *ctx, ReorderBufferTXN *txn, XLogRecPtr lsn, bool transactional,
			const char *prefix, Size size, const char *message)
{
	DecoderData *data = ctx->output_plugin_private;
	MemoryContext old;
	ErrorSaveContext escontext = {T_ErrorSaveContext};
	Datum		d;
	char	   *text;

	/* Only a transactional message is bound to the changes of its transaction. */
	if (!transactional || strcmp(prefix, "auditstream.actor") != 0)
		return;
	old = MemoryContextSwitchTo(data->txn_context);
	text = pnstrdup(message, size);
	if (size > 512 || !DirectInputFunctionCallSafe(jsonb_in, text, InvalidOid, -1, (Node *) &escontext, &d))
		set_invalid(&data->actor);
	else
		actor_from_payload(DatumGetJsonbP(d), "message", &data->actor);
	MemoryContextSwitchTo(old);
}

static void
append_head(StringInfo out, ReorderBufferTXN *txn, XLogRecPtr lsn, Relation rel, const char *op)
{
	FullTransactionId fxid = FullTransactionIdFromAllowableAt(ReadNextFullTransactionId(), txn->xid);

	appendStringInfo(out, "{\"lsn\":\"%X/%08X\",\"xact_id\":" UINT64_FORMAT ",\"occurred_at\":",
					 LSN_FORMAT_ARGS(lsn), U64FromFullTransactionId(fxid));
	escape_json(out, timestamptz_to_str(txn->commit_time));
	appendStringInfoString(out, ",\"schema_name\":");
	escape_json(out, get_namespace_name(RelationGetNamespace(rel)));
	appendStringInfoString(out, ",\"table_name\":");
	escape_json(out, RelationGetRelationName(rel));
	appendStringInfo(out, ",\"table_oid\":%u,\"op\":\"%s\"", RelationGetRelid(rel), op);
}

static void
append_actor(StringInfo out, DecoderData *data)
{
	if (data->actor.actor != NULL)
	{
		appendStringInfoString(out, ",\"actor\":");
		append_jsonb(out, data->actor.actor);
	}
	if (data->actor.context != NULL)
	{
		appendStringInfoString(out, ",\"context\":");
		append_jsonb(out, data->actor.context);
	}
	if (data->actor.source != NULL)
	{
		appendStringInfoString(out, ",\"actor_source\":");
		escape_json(out, data->actor.source);
	}
}

static void
dec_change(LogicalDecodingContext *ctx, ReorderBufferTXN *txn, Relation rel, ReorderBufferChange *change)
{
	DecoderData *data = ctx->output_plugin_private;
	RelInfo    *ri = relinfo_get(data, rel);
	TupleDesc	desc = RelationGetDescr(rel);
	HeapTuple	oldt = NULL,
				newt = NULL;
	Jsonb	   *before = NULL,
			   *after = NULL;
	const char *op;
	MemoryContext old;
	StringInfoData missing;
	StringInfoData changed;

	if (!ri->included)
		return;
	switch (change->action)
	{
		case REORDER_BUFFER_CHANGE_INSERT:
			op = "INSERT";
			newt = change->data.tp.newtuple;
			break;
		case REORDER_BUFFER_CHANGE_UPDATE:
			op = "UPDATE";
			oldt = change->data.tp.oldtuple;
			newt = change->data.tp.newtuple;
			break;
		case REORDER_BUFFER_CHANGE_DELETE:
			op = "DELETE";
			oldt = change->data.tp.oldtuple;
			break;
		default:
			return;
	}
	old = MemoryContextSwitchTo(data->context);
	initStringInfo(&missing);
	if (oldt != NULL)
		before = row_image(ri, desc, oldt, NULL, &missing);
	if (newt != NULL)
		after = row_image(ri, desc, newt, oldt, &missing);
	initStringInfo(&changed);
	if (before != NULL && after != NULL)
	{
		append_changed(&changed, before, after);
		if (strcmp(changed.data, "[]") == 0)
		{
			MemoryContextSwitchTo(old);
			MemoryContextReset(data->context);
			return;
		}
	}
	else
		appendStringInfoString(&changed, "null");

	OutputPluginPrepareWrite(ctx, true);
	append_head(ctx->out, txn, change->lsn, rel, op);
	appendStringInfoString(ctx->out, ",\"record_id\":");
	append_record_id(ctx->out, ri, desc, after != NULL ? after : before);
	appendStringInfoString(ctx->out, ",\"before\":");
	if (before != NULL)
		append_jsonb(ctx->out, before);
	else
		appendStringInfoString(ctx->out, "null");
	appendStringInfoString(ctx->out, ",\"after\":");
	if (after != NULL)
		append_jsonb(ctx->out, after);
	else
		appendStringInfoString(ctx->out, "null");
	appendStringInfoString(ctx->out, ",\"changed\":");
	appendStringInfoString(ctx->out, changed.data);
	if (missing.len > 0)
		appendStringInfo(ctx->out, ",\"unchanged_toast\":[%s]", missing.data);
	append_actor(ctx->out, data);
	appendStringInfoChar(ctx->out, '}');
	OutputPluginWrite(ctx, true);

	MemoryContextSwitchTo(old);
	MemoryContextReset(data->context);
}

static void
dec_truncate(LogicalDecodingContext *ctx, ReorderBufferTXN *txn, int nrelations, Relation relations[],
			 ReorderBufferChange *change)
{
	DecoderData *data = ctx->output_plugin_private;

	for (int i = 0; i < nrelations; i++)
	{
		if (!relinfo_get(data, relations[i])->included)
			continue;
		OutputPluginPrepareWrite(ctx, true);
		append_head(ctx->out, txn, change->lsn, relations[i], "TRUNCATE");
		appendStringInfoString(ctx->out, ",\"record_id\":null,\"before\":null,\"after\":null,\"changed\":null");
		append_actor(ctx->out, data);
		appendStringInfoChar(ctx->out, '}');
		OutputPluginWrite(ctx, true);
	}
}

void
_PG_output_plugin_init(OutputPluginCallbacks *cb)
{
	cb->startup_cb = dec_startup;
	cb->begin_cb = dec_begin;
	cb->change_cb = dec_change;
	cb->truncate_cb = dec_truncate;
	cb->commit_cb = dec_commit;
	cb->message_cb = dec_message;
	cb->filter_by_origin_cb = dec_filter_origin;
	cb->shutdown_cb = dec_shutdown;
}
