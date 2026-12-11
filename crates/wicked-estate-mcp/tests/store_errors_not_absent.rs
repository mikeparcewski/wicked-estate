//! wicked-estate#754: when the graph read that stamps a code endpoint's epoch fails, the write
//! that needed it fails with that store error. It never lands with the epoch silently missing.
//!
//! Driven through the unified dispatch against real engines on in-memory stores, with the code
//! graph wrapped in the store crate's fault-injecting `FaultyStore` (no Postgres needed).

use std::sync::Arc;

use serde_json::{Value, json};
use wicked_estate_core::{
    GraphWrite, Language, Location, Node, NodeKind, RetrievalTool, Span, SymbolId,
};
use wicked_estate_knowledge::{KnowledgeApi, KnowledgeEngine};
use wicked_estate_mcp::{DomainHandles, McpContext, handle_request_unified};
use wicked_estate_memory::MemoryEngine;
use wicked_estate_memory_core::{MemoryApi, ProposalState};
use wicked_estate_overlay::XedgeStore;
use wicked_estate_store::SqliteStore;
use wicked_estate_store::testing::{Fault, FaultyStore};

const CODE: &str = "rust::support::Ticket";

struct Rig {
    graph: FaultyStore<SqliteStore>,
    fault: Arc<Fault>,
    mem: MemoryEngine,
    know: KnowledgeEngine,
    xedge: Arc<XedgeStore>,
}

fn rig() -> Rig {
    let (mut graph, fault) = FaultyStore::new(SqliteStore::in_memory().unwrap());
    graph
        .inner
        .upsert_nodes(&[Node::new(
            SymbolId(CODE.into()),
            NodeKind::Struct,
            "Ticket",
            Language::new("rust"),
            Location::new("src/ticket.rs", Span::ZERO),
        )])
        .unwrap();
    let xedge = Arc::new(XedgeStore::in_memory().unwrap());
    Rig {
        graph,
        fault,
        mem: MemoryEngine::in_memory()
            .unwrap()
            .with_xedge_store(xedge.clone()),
        know: wicked_estate_knowledge::testing::engine()
            .unwrap()
            .with_xedge_store(xedge.clone()),
        xedge,
    }
}

impl Rig {
    fn call(&mut self, tool: &str, args: Value) -> Value {
        let req = json!({
            "jsonrpc": "2.0", "id": 7, "method": "tools/call",
            "params": { "name": tool, "arguments": args }
        });
        let mut handles = DomainHandles {
            memory: &mut self.mem as &mut dyn MemoryApi<Error = anyhow::Error>,
            knowledge: &mut self.know as &mut dyn KnowledgeApi,
        };
        handle_request_unified(
            &self.graph,
            &req,
            &McpContext::default(),
            Some(&mut handles),
            None::<&dyn RetrievalTool>,
        )
    }

    fn ok(&mut self, tool: &str, args: Value) -> Value {
        let resp = self.call(tool, args);
        assert_eq!(
            resp["result"]["isError"], false,
            "{tool} must succeed: {resp}"
        );
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        serde_json::from_str(text).unwrap()
    }

    /// Call `tool` with the graph's `symbol_epoch` failing, and return the failure's text: a
    /// JSON-RPC error's message or a tool result's `isError` text. Panics on a success.
    fn failed(&mut self, tool: &str, args: Value) -> String {
        self.fault.fail("symbol_epoch", 0);
        let resp = self.call(tool, args);
        assert!(self.fault.fired() > 0, "{tool}: the epoch was read");
        if let Some(msg) = resp["error"]["message"].as_str() {
            return msg.to_string();
        }
        assert_eq!(resp["result"]["isError"], true, "{tool} must fail: {resp}");
        resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_string()
    }
}

fn want() -> String {
    Fault::error("symbol_epoch").to_string()
}

/// NEGATIVE CONTROL: the epoch read's error was skipped, and the capture landed with no epoch
/// for its `about` symbol.
#[test]
fn a_capture_whose_epoch_read_fails_is_the_store_error() {
    let mut r = rig();
    let msg = r.failed(
        "memory.capture",
        json!({"content": "tickets are owned by support", "about": [CODE]}),
    );
    assert!(msg.contains(&want()), "{msg}");
    let listed = r.ok("memory.list", json!({}));
    assert_eq!(listed["items"], json!([]), "nothing landed: {listed}");
}

/// NEGATIVE CONTROL: the learned fact landed with no epoch for its symbol.
#[test]
fn a_learn_whose_epoch_read_fails_is_the_store_error() {
    let mut r = rig();
    let msg = r.failed(
        "memory.learn",
        json!({"content": "tickets are owned by support", "symbols": [CODE]}),
    );
    assert!(msg.contains(&want()), "{msg}");
    let listed = r.ok("memory.list", json!({}));
    assert_eq!(listed["items"], json!([]), "nothing landed: {listed}");
}

/// NEGATIVE CONTROL: the cross-edge landed with no epoch for its code end.
#[test]
fn a_relate_code_whose_epoch_read_fails_is_the_store_error() {
    let mut r = rig();
    let kid = r.ok(
        "knowledge.write",
        json!({"content": "a ticket is a Ticket", "source": "notes"}),
    )["node_id"]
        .as_str()
        .unwrap()
        .to_string();
    let before = r.xedge.len().unwrap();
    let msg = r.failed(
        "knowledge.relate_code",
        json!({"knowledge_id": kid, "code_ids": [CODE]}),
    );
    assert!(msg.contains(&want()), "{msg}");
    assert_eq!(r.xedge.len().unwrap(), before, "no cross-edge landed");
}

/// NEGATIVE CONTROL: the approval landed and counted the code end as "unverified" (the graph
/// does not hold it) when the graph's read had in fact failed.
#[test]
fn an_approval_whose_epoch_read_fails_is_the_store_error() {
    let mut r = rig();
    let pid = r.ok(
        "proposal.submit",
        json!({"kind_type": "knowledge", "payload": {
            "content": "a ticket is a Ticket",
            "source": "data-shapes:support",
            "class": "concept",
            "relate_code": [{"rel": "describes", "code_id": CODE, "repo": "support-app"}],
        }}),
    )["id"]
        .as_str()
        .unwrap()
        .to_string();
    let msg = r.failed("proposal.approve", json!({"id": pid}));
    assert!(msg.contains(&want()), "{msg}");
    assert_eq!(
        r.mem
            .list_proposals(Some("knowledge"), Some(ProposalState::Pending))
            .unwrap()
            .len(),
        1,
        "the proposal stays pending"
    );
    assert_eq!(r.xedge.typed_len().unwrap(), 0, "nothing written");
}
