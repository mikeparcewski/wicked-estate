//! MCP dispatch for the 9 `memory.*` tools.

use super::knowledge::fetch_epochs;
use serde_json::{Value, json};
use wicked_estate_core::GraphRead;
use wicked_estate_memory_core::{
    CaptureRequest, Facets, MemoryApi, MemoryListItem, RecallQuery, Scope, Tier,
};

pub fn dispatch(
    tool: &str,
    id: &Value,
    params: &Value,
    store: &dyn GraphRead,
    memory: &mut dyn MemoryApi<Error = anyhow::Error>,
) -> Value {
    let args = params.get("arguments").cloned().unwrap_or(json!({}));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    match tool {
        "memory.capture" => dispatch_capture(id, &args, store, memory, now),
        "memory.recall" => dispatch_recall(id, &args, memory, now),
        "memory.reflect" => dispatch_reflect(id, &args, memory, now),
        "memory.erase" => dispatch_erase(id, &args, memory, now),
        "memory.retire" => dispatch_retirement(id, &args, memory, now, false),
        "memory.unretire" => dispatch_retirement(id, &args, memory, now, true),
        "memory.learn" => dispatch_learn(id, &args, store, memory, now),
        "memory.coverage" => dispatch_coverage(id, &args, memory),
        "memory.list" => dispatch_list(id, &args, memory),
        _ => json_rpc_error(id, -32602, "unknown memory tool"),
    }
}

fn json_rpc_error(id: &Value, code: i64, msg: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":msg}})
}

fn ok_resp(id: &Value, result: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":result})
}

fn mcp_result(id: &Value, content: Value) -> Value {
    ok_resp(
        id,
        json!({"content":[{"type":"text","text":content.to_string()}],"isError":false}),
    )
}

/// FAIL-LOUD facet-map parsing for the `facets` (capture) / `intent` (recall) args
/// (DES-MEM-FACETED-001 §4.5). Mirrors the `scope` validation exactly: omitted / null ⇒ empty
/// facets; a present value MUST be a JSON object, deserialized through `Facets`' validated serde
/// path (`TryFrom<BTreeMap>` ⇒ axis `^[a-z][a-z0-9_-]*$`, value non-empty). A malformed axis/value
/// or a present NON-object (array/string/number/bool) is invalid params (-32602), never silently
/// dropped — a bad facet silently mis-routes recall. `Ok(Facets)` on success, `Err(error_value)`
/// (a ready-to-return JSON-RPC error) otherwise.
fn parse_facets(id: &Value, args: &Value, key: &str) -> Result<Facets, Value> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(Facets::default()),
        Some(v @ Value::Object(_)) => serde_json::from_value::<Facets>(v.clone())
            .map_err(|e| json_rpc_error(id, -32602, &format!("invalid {key}: {e}"))),
        Some(other) => Err(json_rpc_error(
            id,
            -32602,
            &format!("invalid {key}: expected a JSON object of axis:value strings, got {other}"),
        )),
    }
}

/// The `scope` argument of a memory WRITE (`memory.capture`, `memory.learn`), validated fail-loud:
/// the engine's lenient `Scope::parse` silently discards malformed (colonless / empty-kind /
/// empty-id) segments, which re-routes the write to a DIFFERENT scope than the caller asked for —
/// typically root "" — where the caller's documented `memory.erase scope_prefix` can never find it
/// again. Reject at the wire instead. Omitted / null / empty scope stays valid (root is the
/// documented default; wicked producers serialize `Option::None` as JSON null). A present
/// NON-string scope (number/object/array/bool) is invalid params, not an implicit root write —
/// same misrouting failure mode. Answers the raw path and its parsed [`Scope`].
fn write_scope_arg<'a>(id: &Value, args: &'a Value) -> Result<(&'a str, Scope), Value> {
    let raw = match args.get("scope") {
        None | Some(Value::Null) => "",
        Some(Value::String(s)) => s.as_str(),
        Some(other) => {
            return Err(json_rpc_error(
                id,
                -32602,
                &format!("invalid scope: expected a string of kind:id segments, got {other}"),
            ));
        }
    };
    match Scope::parse_strict(raw) {
        Ok(scope) => Ok((raw, scope)),
        Err(e) => Err(json_rpc_error(id, -32602, &format!("invalid scope: {e}"))),
    }
}

fn dispatch_capture(
    id: &Value,
    args: &Value,
    store: &dyn GraphRead,
    memory: &mut dyn MemoryApi<Error = anyhow::Error>,
    now: i64,
) -> Value {
    let content = match args.get("content").and_then(|v| v.as_str()) {
        Some(c) => c.to_string(),
        None => return json_rpc_error(id, -32602, "content required"),
    };
    let scope = match write_scope_arg(id, args) {
        Ok((raw, _)) => raw,
        Err(e) => return e,
    };
    let about: Option<Vec<String>> = args.get("about").and_then(|v| v.as_array()).map(|a| {
        a.iter()
            .filter_map(|x| x.as_str().map(str::to_owned))
            .collect()
    });
    // A failed epoch read is a server-side failure, like a failed capture (#754).
    let about_epochs = match about.as_ref().map(|a| fetch_epochs(store, a)).transpose() {
        Ok(epochs) => epochs,
        Err(e) => return json_rpc_error(id, -32603, &e.to_string()),
    };
    // Agent-declared facets (DES-MEM-FACETED-001 §4.5): validated fail-loud at the wire, same rule
    // as `scope`. Omitted/null ⇒ empty facets (legacy, unfaceted capture).
    let facets = match parse_facets(id, args, "facets") {
        Ok(f) => f,
        Err(e) => return e,
    };
    let mut req = CaptureRequest::default();
    req.content = content;
    req.kind = args
        .get("kind")
        .and_then(|v| v.as_str())
        .unwrap_or("episode")
        .to_string();
    req.tier = args
        .get("tier")
        .and_then(|v| v.as_str())
        .unwrap_or("episodic")
        .to_string();
    req.scope = scope.to_string();
    req.now = now;
    req.about = about;
    req.about_epochs = about_epochs;
    req.facets = facets;
    match memory.capture(req) {
        Ok(memory_id) => mcp_result(id, json!({"memory_id": memory_id})),
        Err(e) => json_rpc_error(id, -32603, &e.to_string()),
    }
}

fn dispatch_recall(
    id: &Value,
    args: &Value,
    memory: &dyn MemoryApi<Error = anyhow::Error>,
    now: i64,
) -> Value {
    let query = match args.get("query").and_then(|v| v.as_str()) {
        Some(q) => q.to_string(),
        None => return json_rpc_error(id, -32602, "query required"),
    };
    let scope = args
        .get("scope")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    // Optional subtree filter. Present (even "") ⇒ candidates are memories whose scope is WITHIN
    // the prefix subtree (the same path_in_prefix predicate memory.erase/memory.coverage use),
    // REPLACING the ancestor-visible inheritance filter from `scope`. "" = root subtree = every
    // memory. Omitted/null ⇒ existing inheritance behavior, exactly. A present NON-string value
    // is invalid params (same fail-loud rule as memory.capture's scope) — silently ignoring it
    // would answer from the WRONG visibility set.
    let scope_prefix: Option<String> = match args.get("scope_prefix") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(other) => {
            return json_rpc_error(
                id,
                -32602,
                &format!("invalid scope_prefix: expected a string scope-path prefix, got {other}"),
            );
        }
    };
    let seeds: Vec<String> = args
        .get("seeds")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let token_budget = args
        .get("token_budget")
        .and_then(|v| v.as_u64())
        .unwrap_or(2000) as usize;
    // Session intent tuple (DES-MEM-FACETED-001 §4.5): validated fail-loud at the wire, same rule as
    // `scope`/`scope_prefix`. Omitted/null ⇒ empty intent (only unfaceted memories surface).
    let intent = match parse_facets(id, args, "intent") {
        Ok(f) => f,
        Err(e) => return e,
    };
    // `RecallQuery` is `#[non_exhaustive]` (DES-MEM-FACETED-001 §4.4): build via the constructor +
    // field assignment, never a struct literal.
    let mut rq = RecallQuery::new(query, scope, token_budget, now);
    rq.scope_prefix = scope_prefix;
    rq.seeds = seeds;
    rq.intent = intent;
    match memory.recall(&rq) {
        Ok(items) => {
            let wire: Vec<Value> = items
                .into_iter()
                .map(|item| {
                    json!({
                        "memory_id": item.id,
                        "scope":     item.scope,
                        "content":   item.content,
                        "tier":      item.tier,
                        "score":     item.score,
                        "kind":      item.kind,
                        "created_at": item.created_at,
                    })
                })
                .collect();
            mcp_result(id, json!({"items": wire}))
        }
        Err(e) => json_rpc_error(id, -32603, &e.to_string()),
    }
}

fn dispatch_reflect(
    id: &Value,
    args: &Value,
    memory: &mut dyn MemoryApi<Error = anyhow::Error>,
    now: i64,
) -> Value {
    let scope = args.get("scope").and_then(|v| v.as_str()).unwrap_or("");
    match memory.reflect(scope, now) {
        Ok(result) => mcp_result(id, serde_json::to_value(&result).unwrap_or(json!({}))),
        Err(e) => json_rpc_error(id, -32603, &e.to_string()),
    }
}

fn dispatch_erase(
    id: &Value,
    args: &Value,
    memory: &mut dyn MemoryApi<Error = anyhow::Error>,
    now: i64,
) -> Value {
    // Exactly one target: `id` erases one memory, `scope_prefix` erases a subtree. Both or neither
    // is invalid params, never a guess: an erase that picks the wider reading loses data.
    let nonempty = |key: &str| {
        args.get(key)
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
    };
    let result = match (nonempty("id"), nonempty("scope_prefix")) {
        (Some(mem_id), None) => memory.erase_id(mem_id, now),
        (None, Some(prefix)) => memory.erase(prefix, now),
        _ => {
            return json_rpc_error(
                id,
                -32602,
                "erase needs exactly one of `id` or `scope_prefix` (non-empty string)",
            );
        }
    };
    match result {
        Ok(n) => mcp_result(id, json!({"deleted_count": n})),
        Err(e) => json_rpc_error(id, -32603, &e.to_string()),
    }
}

fn dispatch_retirement(
    id: &Value,
    args: &Value,
    memory: &mut dyn MemoryApi<Error = anyhow::Error>,
    now: i64,
    restore: bool,
) -> Value {
    let tool = if restore {
        "memory.unretire"
    } else {
        "memory.retire"
    };
    let Some(memory_id) = args
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return json_rpc_error(
            id,
            -32602,
            &format!("{tool}: id must be a non-empty string"),
        );
    };
    let result = if restore {
        memory.unretire(memory_id, now)
    } else {
        memory.retire(memory_id, now)
    };
    match result {
        Ok(Some(count)) => mcp_result(
            id,
            if restore {
                json!({"restored_count": count})
            } else {
                json!({"retired_count": count})
            },
        ),
        Ok(None) => json_rpc_error(
            id,
            -32601,
            &format!("{tool} not available: memory implementer does not support retirement"),
        ),
        Err(e) => json_rpc_error(id, -32603, &e.to_string()),
    }
}

fn dispatch_learn(
    id: &Value,
    args: &Value,
    store: &dyn GraphRead,
    memory: &mut dyn MemoryApi<Error = anyhow::Error>,
    now: i64,
) -> Value {
    // MCP wire name is "content" (frozen golden HC-007); MemoryApi trait name is "fact"
    let fact = match args.get("content").and_then(|v| v.as_str()) {
        Some(f) => f.to_string(),
        None => return json_rpc_error(id, -32602, "content required"),
    };
    let symbols: Vec<String> = args
        .get("symbols")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    // estate#619: `scope` and `tier` are honoured or refused, never dropped. Scope follows
    // `memory.capture`'s fail-loud rule ([`write_scope_arg`]). Tier is the schema's enum;
    // omitted / null = semantic, what `learn` always stored.
    let scope = match write_scope_arg(id, args) {
        Ok((_, scope)) => scope,
        Err(e) => return e,
    };
    let tier = match args.get("tier") {
        None | Some(Value::Null) => Tier::Semantic,
        Some(Value::String(t)) if t == "semantic" => Tier::Semantic,
        Some(Value::String(t)) if t == "procedural" => Tier::Procedural,
        Some(other) => {
            return json_rpc_error(
                id,
                -32602,
                &format!("invalid tier: expected \"semantic\" or \"procedural\", got {other}"),
            );
        }
    };
    // A failed epoch read is a server-side failure, like a failed learn (#754).
    let symbol_epochs = match fetch_epochs(store, &symbols) {
        Ok(epochs) => epochs,
        Err(e) => return json_rpc_error(id, -32603, &e.to_string()),
    };
    match memory.learn_at(&fact, &symbols, &symbol_epochs, &scope, tier, now) {
        Ok(Some(memory_id)) => mcp_result(id, json!({"memory_id": memory_id})),
        // The parameters were valid; this store cannot honour them, so a server-side refusal.
        Ok(None) => json_rpc_error(
            id,
            -32603,
            &format!(
                "this memory store cannot learn at scope {:?} with tier {}",
                scope.as_path(),
                tier.as_str()
            ),
        ),
        Err(e) => json_rpc_error(id, -32603, &e.to_string()),
    }
}

fn dispatch_coverage(
    id: &Value,
    args: &Value,
    memory: &dyn MemoryApi<Error = anyhow::Error>,
) -> Value {
    let scope_prefix = args.get("scope_prefix").and_then(|v| v.as_str());
    match memory.coverage(scope_prefix) {
        Ok(cov) => mcp_result(id, serde_json::to_value(&cov).unwrap_or(json!({}))),
        Err(e) => json_rpc_error(id, -32603, &e.to_string()),
    }
}

/// `memory.list` — the management browse. Returns the in-scope active or retired set, each item
/// carrying `facets` (the recall wire omits them and excludes faceted memories under empty intent).
/// The per-item wire shape mirrors `memory.recall` (`memory_id`/`scope`/`content`/`tier`) plus
/// `facets` + `created_at`, so an existing recall-item consumer parses it unchanged.
///
/// Deliberately UNBOUNDED (no server-side cap/paging): it is a management inventory primitive
/// consumed by an operator surface (crew's `/api/v1/memory`, which filters the set), NOT a
/// `RetrievalTool` feeding an agent's context — so the R4 output cap (which protects agent context)
/// does not bind it, and capping would hide memories from the operator. Scope the browse with
/// `scope_prefix` when a subtree is enough; server-side paging is a future enhancement if a store
/// ever grows past operator scale.
fn dispatch_list(id: &Value, args: &Value, memory: &dyn MemoryApi<Error = anyhow::Error>) -> Value {
    let scope_prefix = args.get("scope_prefix").and_then(|v| v.as_str());
    let retired = match args.get("retired") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(retired)) => *retired,
        Some(_) => return json_rpc_error(id, -32602, "memory.list: retired must be a boolean"),
    };
    if let Some(admit_for) = args.get("admit_for").filter(|v| !v.is_null()) {
        if args.get("scope_prefix").is_some_and(|v| !v.is_null()) || retired {
            return json_rpc_error(
                id,
                -32602,
                "memory.list: admit_for cannot be combined with scope_prefix or retired:true",
            );
        }
        if !admit_for.is_object() {
            return json_rpc_error(id, -32602, "memory.list: admit_for must be an object");
        }
        let scope = match admit_for.get("scope") {
            None | Some(Value::Null) => "",
            Some(Value::String(scope)) => scope.as_str(),
            Some(_) => return json_rpc_error(id, -32602, "admit_for.scope must be a string"),
        };
        if let Err(error) = Scope::parse_strict(scope) {
            return json_rpc_error(id, -32602, &format!("invalid admit_for.scope: {error}"));
        }
        let intent = match parse_facets(id, admit_for, "intent") {
            Ok(intent) => intent,
            Err(error) => return error,
        };
        return match memory.list_admitted(scope, &intent) {
            Ok(Some(items)) => {
                let wire: Vec<Value> = items.into_iter().map(list_item).collect();
                mcp_result(id, json!({"items": wire}))
            }
            Ok(None) => json_rpc_error(
                id,
                -32601,
                "memory.list admit_for not available: admission is unsupported",
            ),
            Err(error) => json_rpc_error(id, -32603, &error.to_string()),
        };
    }
    if retired {
        return match memory.list_retired(scope_prefix) {
            Ok(Some(items)) => {
                let wire: Vec<Value> = items
                    .into_iter()
                    .map(|retired| {
                        let mut item = list_item(retired.item);
                        item["retired_at"] = json!(retired.retired_at);
                        item
                    })
                    .collect();
                mcp_result(id, json!({"items": wire}))
            }
            Ok(None) => json_rpc_error(
                id,
                -32601,
                "memory.list retired view not available: retirement is unsupported",
            ),
            Err(e) => json_rpc_error(id, -32603, &e.to_string()),
        };
    }
    match memory.list(scope_prefix) {
        Ok(items) => {
            let wire: Vec<Value> = items.into_iter().map(list_item).collect();
            mcp_result(id, json!({"items": wire}))
        }
        Err(e) => json_rpc_error(id, -32603, &e.to_string()),
    }
}

fn list_item(item: MemoryListItem) -> Value {
    json!({
        "memory_id":  item.id,
        "scope":      item.scope,
        "content":    item.content,
        "tier":       item.tier,
        "facets":     item.facets,
        "created_at": item.created_at,
    })
}
