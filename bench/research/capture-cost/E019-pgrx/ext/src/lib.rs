//! E019: E007's empty trigger and E010's `rx_capture_msg()` written in Rust with pgrx, to compare Rust
//! inside PostgreSQL with the C of `auditstream_research` (E007-native/ext). Not for production.
//!
//! - `rs_empty()`: a C-ABI V1 function guarded by `#[pg_guard]` that checks it is called as a trigger and
//!   returns, like `rx_empty()`.
//! - `rs_trigger_empty()`: the same through pgrx's `#[pg_trigger]` (its `PgTrigger` wrapper).
//! - `rs_capture_msg()`: `rx_capture_msg()` line for line: the same PostgreSQL functions called in the
//!   same order (row images through `datum_to_jsonb`, jsonb comparison, the actor from `set_config`, the
//!   comment or the JWT claims, `LogLogicalMessage`), with the glue in Rust.
#![allow(clippy::missing_safety_doc)]
use pgrx::pg_sys;
use pgrx::prelude::*;
use std::ffi::{c_char, c_int, CStr};
use std::ptr;

::pgrx::pg_module_magic!(name, version);

pgrx::extension_sql!(
    r#"
CREATE FUNCTION rs_empty() RETURNS trigger AS 'MODULE_PATHNAME', 'rs_empty' LANGUAGE C;
CREATE FUNCTION rs_capture_msg() RETURNS trigger AS 'MODULE_PATHNAME', 'rs_capture_msg' LANGUAGE C;
"#,
    name = "raw_functions",
);

// Declared by hand: utils/jsonfuncs.h and utils/timestamp.h are not in pgrx's bindings.
extern "C-unwind" {
    fn json_categorize_type(typoid: pg_sys::Oid, is_jsonb: bool, tcategory: *mut u32, outfuncoid: *mut pg_sys::Oid);
    fn datum_to_jsonb(val: pg_sys::Datum, tcategory: u32, outfuncoid: pg_sys::Oid) -> pg_sys::Datum;
    fn timestamptz_to_str(t: pg_sys::TimestampTz) -> *const c_char;
    fn GetCurrentTimestamp() -> pg_sys::TimestampTz;
}

// The fmgr functions passed as function pointers, as C does: pgrx 0.20 wraps pg_sys's in Rust-ABI
// functions, so the C symbols are declared here.
extern "C-unwind" {
    fn jsonb_in(fcinfo: pg_sys::FunctionCallInfo) -> pg_sys::Datum;
    fn jsonb_delete(fcinfo: pg_sys::FunctionCallInfo) -> pg_sys::Datum;
    fn binary_decode(fcinfo: pg_sys::FunctionCallInfo) -> pg_sys::Datum;
    fn gen_random_uuid(fcinfo: pg_sys::FunctionCallInfo) -> pg_sys::Datum;
    fn uuid_out(fcinfo: pg_sys::FunctionCallInfo) -> pg_sys::Datum;
}

macro_rules! cstr {
    ($s:literal) => {
        concat!($s, "\0").as_ptr() as *const c_char
    };
}

fn v1() -> &'static pg_sys::Pg_finfo_record {
    const V1: pg_sys::Pg_finfo_record = pg_sys::Pg_finfo_record { api_version: 1 };
    &V1
}

#[no_mangle]
pub extern "C" fn pg_finfo_rs_empty() -> &'static pg_sys::Pg_finfo_record {
    v1()
}

#[no_mangle]
pub extern "C" fn pg_finfo_rs_capture_msg() -> &'static pg_sys::Pg_finfo_record {
    v1()
}

unsafe fn trigger_data(fcinfo: pg_sys::FunctionCallInfo) -> *mut pg_sys::TriggerData {
    let ctx = (*fcinfo).context;
    if ctx.is_null() || (*ctx).type_ != pg_sys::NodeTag::T_TriggerData {
        error!("must be called as a trigger");
    }
    ctx as *mut pg_sys::TriggerData
}

#[pg_guard]
#[no_mangle]
pub unsafe extern "C-unwind" fn rs_empty(fcinfo: pg_sys::FunctionCallInfo) -> pg_sys::Datum {
    let _ = trigger_data(fcinfo);
    pg_sys::Datum::from(0usize)
}

#[pg_trigger]
fn rs_trigger_empty<'a>(
    _trigger: &'a pgrx::PgTrigger<'a>,
) -> Result<Option<PgHeapTuple<'a, AllocatedByPostgres>>, PgHeapTupleError> {
    Ok(None)
}

// ---- jsonb helpers, as in auditstream_research.c ----

unsafe fn string_value(s: *const c_char, len: usize) -> pg_sys::JsonbValue {
    let mut v: pg_sys::JsonbValue = std::mem::zeroed();
    v.type_ = pg_sys::jbvType::jbvString;
    v.val.string.val = s as *mut c_char;
    v.val.string.len = len as c_int;
    v
}

unsafe fn key_of(c: *mut pg_sys::JsonbContainer, key: &CStr) -> *mut pg_sys::JsonbValue {
    let mut k = string_value(key.as_ptr(), key.to_bytes().len());
    pg_sys::findJsonbValueFromContainer(c, pg_sys::JB_FOBJECT, &mut k)
}

unsafe fn nonempty_string(v: *mut pg_sys::JsonbValue) -> bool {
    !v.is_null() && (*v).type_ == pg_sys::jbvType::jbvString && (*v).val.string.len > 0
}

unsafe fn container_is_object(c: *mut pg_sys::JsonbContainer) -> bool {
    ((*c).header & pg_sys::JB_FOBJECT) != 0
}

unsafe fn is_object(v: *mut pg_sys::JsonbValue) -> bool {
    !v.is_null() && (*v).type_ == pg_sys::jbvType::jbvBinary && container_is_object((*v).val.binary.data)
}

unsafe fn optional_string(c: *mut pg_sys::JsonbContainer, key: &CStr) -> bool {
    let v = key_of(c, key);
    v.is_null() || nonempty_string(v)
}

unsafe fn valid_type_and_id(c: *mut pg_sys::JsonbContainer) -> bool {
    const TYPES: [&[u8]; 5] = [b"user", b"api_key", b"ai_agent", b"service", b"system"];
    let t = key_of(c, c"type");
    if t.is_null() || (*t).type_ != pg_sys::jbvType::jbvString || !nonempty_string(key_of(c, c"id")) {
        return false;
    }
    let s = std::slice::from_raw_parts((*t).val.string.val as *const u8, (*t).val.string.len as usize);
    TYPES.iter().any(|x| *x == s)
}

unsafe fn parse_jsonb_soft(s: *const c_char) -> *mut pg_sys::Jsonb {
    let mut escontext: pg_sys::ErrorSaveContext = std::mem::zeroed();
    escontext.type_ = pg_sys::NodeTag::T_ErrorSaveContext;
    let mut d = pg_sys::Datum::from(0usize);
    if !pg_sys::DirectInputFunctionCallSafe(
        Some(jsonb_in),
        s as *mut c_char,
        pg_sys::InvalidOid,
        -1,
        &mut escontext as *mut _ as *mut pg_sys::Node,
        &mut d,
    ) {
        return ptr::null_mut();
    }
    pg_sys::pg_detoast_datum(d.cast_mut_ptr()) as *mut pg_sys::Jsonb
}

struct Actor {
    actor: *mut pg_sys::Jsonb,
    context: *mut pg_sys::Jsonb,
    source: Option<&'static CStr>,
}

impl Actor {
    fn none() -> Self {
        Actor { actor: ptr::null_mut(), context: ptr::null_mut(), source: None }
    }
    fn set_invalid(&mut self) {
        self.actor = ptr::null_mut();
        self.context = ptr::null_mut();
        self.source = Some(c"invalid");
    }
}

unsafe fn root(jb: *mut pg_sys::Jsonb) -> *mut pg_sys::JsonbContainer {
    ptr::addr_of_mut!((*jb).root)
}

unsafe fn actor_from_payload(payload: *mut pg_sys::Jsonb, source: &'static CStr, a: &mut Actor) {
    let r = root(payload);
    a.set_invalid();
    if !container_is_object(r) || ((*r).header & pg_sys::JB_FSCALAR) != 0 || !valid_type_and_id(r) || !optional_string(r, c"tenant") {
        return;
    }
    let obo = key_of(r, c"onBehalfOf");
    if !obo.is_null() {
        if !is_object(obo) {
            return;
        }
        let o = (*obo).val.binary.data;
        if !valid_type_and_id(o) || !key_of(o, c"onBehalfOf").is_null() || !optional_string(o, c"tenant") {
            return;
        }
    }
    let ctx = key_of(r, c"context");
    if !ctx.is_null() {
        if !is_object(ctx) {
            return;
        }
        let c = (*ctx).val.binary.data;
        if !optional_string(c, c"requestId") || !optional_string(c, c"source") || !optional_string(c, c"ip") || !optional_string(c, c"userAgent") {
            return;
        }
        a.context = pg_sys::JsonbValueToJsonb(ctx);
        a.actor = pg_sys::DirectFunctionCall2Coll(
            Some(jsonb_delete),
            pg_sys::InvalidOid,
            pg_sys::Datum::from(payload),
            pg_sys::Datum::from(pg_sys::cstring_to_text(cstr!("context"))),
        )
        .cast_mut_ptr();
    } else {
        a.actor = payload;
    }
    a.source = Some(source);
}

/// The base64url text of the statement's trailing actor comment, as capture() finds it, or None.
unsafe fn comment_tag() -> Option<Vec<u8>> {
    let q = pg_sys::debug_query_string;
    if q.is_null() {
        return None;
    }
    if pg_sys::GetDatabaseEncoding() != pg_sys::pg_enc::PG_UTF8 as c_int {
        error!("rs_capture_msg covers UTF8 databases only");
    }
    let qb = CStr::from_ptr(q).to_bytes();
    let tag = b"auditstream='";
    let n = qb.len();
    let mut start = n;
    let mut chars = 0;
    while start > 0 && chars < 4096 {
        start -= 1;
        if (qb[start] & 0xC0) != 0x80 {
            chars += 1;
        }
    }
    let tail = &qb[start..];
    let mut end = tail.len();
    if end == 0 {
        return None;
    }
    let ws = b" \t\n\r\x0c\x0b;";
    if tail[end - 1] != b'/' {
        if !ws.contains(&tail[end - 1]) {
            return None;
        }
        while end > 0 && ws.contains(&tail[end - 1]) {
            end -= 1;
        }
    }
    let find = |hay: &[u8], needle: &[u8]| hay.windows(needle.len()).any(|w| w == needle);
    if end < 4 || tail[end - 1] != b'/' || tail[end - 2] != b'*' || !find(&tail[..end], tag) {
        return None;
    }
    // The last '/' before the closing star and slash opens the comment.
    let mut open = end as isize - 3;
    while open >= 0 && tail[open as usize] != b'/' {
        open -= 1;
    }
    if open < 0 || open as usize + 1 > end - 3 || tail[open as usize + 1] != b'*' {
        return None;
    }
    let open = open as usize;
    let before_star = if open > 0 { tail[open - 1] == b'*' } else { start > 0 && qb[start - 1] == b'*' };
    if before_star {
        return None;
    }
    let body = &tail[open + 2..end - 2];
    let blen = body.len();
    if blen >= 14 && body.starts_with(tag) && body[blen - 1] == b'\'' && !body[13..blen - 1].contains(&b'\'') {
        return Some(body[13..blen - 1].to_vec());
    }
    if find(body, tag) {
        error!("rs_capture_msg does not cover the comment form with several key='value' pairs");
    }
    None
}

unsafe fn resolve_actor(a: &mut Actor) {
    *a = Actor::none();
    let raw = pg_sys::GetConfigOption(cstr!("auditstream.actor"), true, false);
    if !raw.is_null() && *raw != 0 {
        if CStr::from_ptr(raw).to_bytes().len() > 512 {
            a.set_invalid();
            return;
        }
        let payload = parse_jsonb_soft(raw);
        if payload.is_null() {
            a.set_invalid();
            return;
        }
        actor_from_payload(payload, c"set_config", a);
        return;
    }
    if let Some(b64) = comment_tag() {
        let len = b64.len();
        if len < 1 || len > 683 || len % 4 == 1 {
            a.set_invalid();
            return;
        }
        let mut padded: Vec<u8> = Vec::with_capacity(len + 4);
        for &ch in &b64 {
            if !(ch.is_ascii_alphanumeric() || ch == b'_' || ch == b'-') {
                a.set_invalid();
                return;
            }
            padded.push(match ch {
                b'-' => b'+',
                b'_' => b'/',
                c => c,
            });
        }
        for _ in 0..(4 - len % 4) % 4 {
            padded.push(b'=');
        }
        padded.push(0);
        let decoded: *mut pg_sys::varlena = pg_sys::pg_detoast_datum_packed(
            pg_sys::DirectFunctionCall2Coll(
                Some(binary_decode),
                pg_sys::InvalidOid,
                pg_sys::Datum::from(pg_sys::cstring_to_text(padded.as_ptr() as *const c_char)),
                pg_sys::Datum::from(pg_sys::cstring_to_text(cstr!("base64"))),
            )
            .cast_mut_ptr(),
        );
        let bytes = pgrx::varlena_to_byte_slice(decoded);
        let dlen = bytes.len();
        let data = bytes.as_ptr() as *const c_char;
        if dlen > 512 || !pg_sys::pg_verify_mbstr(pg_sys::pg_enc::PG_UTF8 as c_int, data, dlen as c_int, true) {
            a.set_invalid();
            return;
        }
        let text = pg_sys::pnstrdup(data, dlen);
        let payload = parse_jsonb_soft(text);
        if payload.is_null() {
            a.set_invalid();
            return;
        }
        actor_from_payload(payload, c"comment", a);
        return;
    }
    let raw = pg_sys::GetConfigOption(cstr!("request.jwt.claims"), true, false);
    if !raw.is_null() && *raw != 0 {
        let claims = parse_jsonb_soft(raw);
        if claims.is_null() || !container_is_object(root(claims)) || ((*root(claims)).header & pg_sys::JB_FSCALAR) != 0 {
            a.set_invalid();
            return;
        }
        let sub = key_of(root(claims), c"sub");
        if !sub.is_null() && (*sub).type_ != pg_sys::jbvType::jbvNull {
            if (*sub).type_ != pg_sys::jbvType::jbvString || (*sub).val.string.len == 0 {
                a.set_invalid();
                return;
            }
            let quoted = pg_sys::makeStringInfo();
            pg_sys::escape_json_with_len(quoted, (*sub).val.string.val, (*sub).val.string.len);
            if 21 + (*quoted).len > 512 {
                a.set_invalid();
                return;
            }
            let mut st: pg_sys::JsonbInState = std::mem::zeroed();
            let mut k = string_value(cstr!("type"), 4);
            let mut v = string_value(cstr!("user"), 4);
            pg_sys::pushJsonbValue(&mut st, pg_sys::JsonbIteratorToken::WJB_BEGIN_OBJECT, ptr::null_mut());
            pg_sys::pushJsonbValue(&mut st, pg_sys::JsonbIteratorToken::WJB_KEY, &mut k);
            pg_sys::pushJsonbValue(&mut st, pg_sys::JsonbIteratorToken::WJB_VALUE, &mut v);
            let mut k2 = string_value(cstr!("id"), 2);
            pg_sys::pushJsonbValue(&mut st, pg_sys::JsonbIteratorToken::WJB_KEY, &mut k2);
            pg_sys::pushJsonbValue(&mut st, pg_sys::JsonbIteratorToken::WJB_VALUE, sub);
            pg_sys::pushJsonbValue(&mut st, pg_sys::JsonbIteratorToken::WJB_END_OBJECT, ptr::null_mut());
            a.actor = pg_sys::JsonbValueToJsonb(st.result);
            a.source = Some(c"jwt");
        }
    }
}

/// The key column named by the first trigger argument, '["<column>"]'.
unsafe fn single_key(arg: *const c_char) -> *mut pg_sys::JsonbValue {
    let jb = parse_jsonb_soft(arg);
    if jb.is_null() {
        error!("rs_capture_msg covers a key of one column only, given as '[\"<column>\"]'");
    }
    let r = root(jb);
    let count = (*r).header & pg_sys::JB_CMASK;
    let is_array = ((*r).header & pg_sys::JB_FARRAY) != 0 && ((*r).header & pg_sys::JB_FSCALAR) == 0;
    let v = if is_array && count == 1 { pg_sys::getIthJsonbValueFromContainer(r, 0) } else { ptr::null_mut() };
    if v.is_null() || (*v).type_ != pg_sys::jbvType::jbvString {
        error!("rs_capture_msg covers a key of one column only, given as '[\"<column>\"]'");
    }
    v
}

unsafe fn row_jsonb(td: *mut pg_sys::TriggerData, tuple: pg_sys::HeapTuple) -> *mut pg_sys::Jsonb {
    let rel = (*td).tg_relation;
    let mut cat: u32 = 0;
    let mut outfunc = pg_sys::InvalidOid;
    json_categorize_type((*(*rel).rd_rel).reltype, true, &mut cat, &mut outfunc);
    let d = datum_to_jsonb(pg_sys::heap_copy_tuple_as_datum(tuple, (*rel).rd_att), cat, outfunc);
    pg_sys::pg_detoast_datum(d.cast_mut_ptr()) as *mut pg_sys::Jsonb
}

unsafe fn jsonb_values_equal(a: *mut pg_sys::JsonbValue, b: *mut pg_sys::JsonbValue) -> bool {
    pg_sys::compareJsonbContainers(root(pg_sys::JsonbValueToJsonb(a)), root(pg_sys::JsonbValueToJsonb(b))) == 0
}

/// The keys of after whose value differs from before, in the order of after, as text[].
unsafe fn changed_keys(before: *mut pg_sys::Jsonb, after: *mut pg_sys::Jsonb) -> pg_sys::Datum {
    let mut it = pg_sys::JsonbIteratorInit(root(after));
    let mut k: pg_sys::JsonbValue = std::mem::zeroed();
    let mut v: pg_sys::JsonbValue = std::mem::zeroed();
    let count = ((*root(after)).header & pg_sys::JB_CMASK).max(1) as usize;
    let keys = pg_sys::palloc(std::mem::size_of::<pg_sys::Datum>() * count) as *mut pg_sys::Datum;
    let mut n = 0usize;
    loop {
        let tok = pg_sys::JsonbIteratorNext(&mut it, &mut k, true);
        if tok == pg_sys::JsonbIteratorToken::WJB_DONE {
            break;
        }
        if tok != pg_sys::JsonbIteratorToken::WJB_KEY {
            continue;
        }
        let _ = pg_sys::JsonbIteratorNext(&mut it, &mut v, true);
        let b = pg_sys::findJsonbValueFromContainer(root(before), pg_sys::JB_FOBJECT, &mut k);
        if b.is_null() || !jsonb_values_equal(b, &mut v) {
            *keys.add(n) = pg_sys::Datum::from(pg_sys::cstring_to_text_with_len(k.val.string.val, k.val.string.len));
            n += 1;
        }
    }
    if n == 0 {
        return pg_sys::Datum::from(pg_sys::construct_empty_array(pg_sys::TEXTOID));
    }
    pg_sys::Datum::from(pg_sys::construct_array(keys, n as c_int, pg_sys::TEXTOID, -1, false, pg_sys::TYPALIGN_INT as c_char))
}

unsafe fn record_id_of(after: *mut pg_sys::Jsonb, key: *mut pg_sys::JsonbValue) -> *mut pg_sys::Jsonb {
    let mut st: pg_sys::JsonbInState = std::mem::zeroed();
    let mut nullv: pg_sys::JsonbValue = std::mem::zeroed();
    nullv.type_ = pg_sys::jbvType::jbvNull;
    let mut v = pg_sys::findJsonbValueFromContainer(root(after), pg_sys::JB_FOBJECT, key);
    if v.is_null() {
        v = &mut nullv;
    }
    pg_sys::pushJsonbValue(&mut st, pg_sys::JsonbIteratorToken::WJB_BEGIN_OBJECT, ptr::null_mut());
    pg_sys::pushJsonbValue(&mut st, pg_sys::JsonbIteratorToken::WJB_KEY, key);
    pg_sys::pushJsonbValue(&mut st, pg_sys::JsonbIteratorToken::WJB_VALUE, v);
    pg_sys::pushJsonbValue(&mut st, pg_sys::JsonbIteratorToken::WJB_END_OBJECT, ptr::null_mut());
    pg_sys::JsonbValueToJsonb(st.result)
}

unsafe fn append_jsonb(buf: pg_sys::StringInfo, jb: *mut pg_sys::Jsonb) {
    let _ = pg_sys::JsonbToCString(buf, root(jb), (pgrx::varlena_to_byte_slice(jb as *const pg_sys::varlena).len() + 4) as c_int);
}

unsafe fn append(buf: pg_sys::StringInfo, s: *const c_char) {
    pg_sys::appendStringInfoString(buf, s);
}

/// rx_capture_msg() in Rust: the event of capture() for a row-level UPDATE, written to the WAL as a
/// transactional logical message with prefix 'auditstream'.
#[pg_guard]
#[no_mangle]
pub unsafe extern "C-unwind" fn rs_capture_msg(fcinfo: pg_sys::FunctionCallInfo) -> pg_sys::Datum {
    let td = trigger_data(fcinfo);
    let ev = (*td).tg_event;
    let tg = (*td).tg_trigger;
    if (ev & pg_sys::TRIGGER_EVENT_TIMINGMASK) != pg_sys::TRIGGER_EVENT_AFTER
        || (ev & pg_sys::TRIGGER_EVENT_ROW) == 0
        || (ev & pg_sys::TRIGGER_EVENT_OPMASK) != pg_sys::TRIGGER_EVENT_UPDATE
    {
        error!("rs_capture_msg covers AFTER UPDATE FOR EACH ROW triggers only");
    }
    if (*tg).tgnargs != 2 || CStr::from_ptr(*(*tg).tgargs.add(1)).to_bytes() != b"[]" {
        error!("rs_capture_msg covers two trigger arguments, without excluded columns");
    }
    let key = single_key(*(*tg).tgargs);
    let before = row_jsonb(td, (*td).tg_trigtuple);
    let after = row_jsonb(td, (*td).tg_newtuple);
    if pg_sys::compareJsonbContainers(root(after), root(before)) == 0 {
        return pg_sys::Datum::from(0usize);
    }
    let mut a = Actor::none();
    resolve_actor(&mut a);
    let record_id = record_id_of(after, key);
    let changed = changed_keys(before, after);

    let rel = (*td).tg_relation;
    let buf = pg_sys::makeStringInfo();
    append(buf, cstr!("{\"event_id\":\""));
    let uuid = pg_sys::DirectFunctionCall1Coll(Some(gen_random_uuid), pg_sys::InvalidOid, pg_sys::Datum::from(0usize));
    append(buf, pg_sys::DirectFunctionCall1Coll(Some(uuid_out), pg_sys::InvalidOid, uuid).cast_mut_ptr());
    append(buf, cstr!("\",\"occurred_at\":"));
    pg_sys::escape_json(buf, timestamptz_to_str(GetCurrentTimestamp()));
    let xid = format!(",\"xact_id\":{},\"schema_name\":\0", pg_sys::GetTopFullTransactionId().value);
    append(buf, xid.as_ptr() as *const c_char);
    pg_sys::escape_json(buf, pg_sys::get_namespace_name((*(*rel).rd_rel).relnamespace));
    append(buf, cstr!(",\"table_name\":"));
    pg_sys::escape_json(buf, (*(*rel).rd_rel).relname.data.as_ptr());
    let oid = format!(",\"table_oid\":{},\"op\":\"UPDATE\",\"record_id\":\0", (*rel).rd_id.to_u32());
    append(buf, oid.as_ptr() as *const c_char);
    append_jsonb(buf, record_id);
    append(buf, cstr!(",\"before\":"));
    append_jsonb(buf, before);
    append(buf, cstr!(",\"after\":"));
    append_jsonb(buf, after);
    append(buf, cstr!(",\"changed\":["));
    let arr = pg_sys::pg_detoast_datum(changed.cast_mut_ptr()) as *mut pg_sys::ArrayType;
    let mut elems: *mut pg_sys::Datum = ptr::null_mut();
    let mut nulls: *mut bool = ptr::null_mut();
    let mut nelems: c_int = 0;
    pg_sys::deconstruct_array(arr, pg_sys::TEXTOID, -1, false, pg_sys::TYPALIGN_INT as c_char, &mut elems, &mut nulls, &mut nelems);
    for i in 0..nelems as usize {
        if i > 0 {
            pg_sys::appendStringInfoChar(buf, b',' as c_char);
        }
        pg_sys::escape_json(buf, pg_sys::text_to_cstring((*elems.add(i)).cast_mut_ptr()));
    }
    pg_sys::appendStringInfoChar(buf, b']' as c_char);
    if !a.actor.is_null() {
        append(buf, cstr!(",\"actor\":"));
        append_jsonb(buf, a.actor);
    }
    if !a.context.is_null() {
        append(buf, cstr!(",\"context\":"));
        append_jsonb(buf, a.context);
    }
    if let Some(s) = a.source {
        append(buf, cstr!(",\"actor_source\":"));
        pg_sys::escape_json(buf, s.as_ptr());
    }
    append(buf, cstr!(",\"db_user\":"));
    pg_sys::escape_json(buf, pg_sys::GetUserNameFromId(pg_sys::GetSessionUserId(), false));
    pg_sys::appendStringInfoChar(buf, b'}' as c_char);
    pg_sys::LogLogicalMessage(cstr!("auditstream"), (*buf).data, (*buf).len as usize, true, false);
    pg_sys::Datum::from(0usize)
}
