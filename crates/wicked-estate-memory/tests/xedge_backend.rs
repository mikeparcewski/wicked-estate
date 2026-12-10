//! Memory's about-edge writers on the xedge seam (C5): `capture` with `about_epochs` writes the
//! `about` rows, and `erase` / `erase_id` delete them, on SQLite (always) and on a live Postgres
//! overlay (with `--features postgres` and `TEST_POSTGRES_URL`; skips gracefully otherwise).

use std::collections::HashMap;
use std::sync::Arc;

use wicked_estate_memory::MemoryEngine;
use wicked_estate_memory_core::{CaptureRequest, MemoryApi};
use wicked_estate_overlay::{XedgeStore, XedgeWrite};

fn about_edges_follow_the_memory(xedge: Arc<dyn XedgeWrite>, tag: &str) {
    let mut eng = MemoryEngine::in_memory()
        .unwrap()
        .with_xedge_store(xedge.clone());
    let code = format!("code-{tag}");
    let capture = |eng: &mut MemoryEngine, scope: &str, content: &str| {
        let mut req = CaptureRequest::default();
        req.content = content.into();
        req.kind = "fact".into();
        req.tier = "semantic".into();
        req.scope = scope.into();
        req.now = 1;
        req.about = Some(vec![code.clone()]);
        req.about_epochs = Some(HashMap::from([(code.clone(), 7u64)]));
        MemoryApi::capture(eng, req).unwrap()
    };
    let a = capture(&mut eng, &format!("project:{tag}/a"), "first fact");
    let b = capture(&mut eng, &format!("project:{tag}/b"), "second fact");

    let r = xedge.reader();
    let mut sources: Vec<String> = r
        .in_edges("estate", &code, &["about"])
        .unwrap()
        .into_iter()
        .map(|e| {
            assert_eq!(e.target.epoch, 7, "the stamped epoch round-trips");
            e.source.stable_id
        })
        .collect();
    sources.sort();
    let mut want = vec![a.clone(), b.clone()];
    want.sort();
    assert_eq!(sources, want, "one about row per captured memory");

    assert_eq!(MemoryApi::erase_id(&mut eng, &a, 2).unwrap(), 1);
    assert!(
        r.out_edges("memory", &a, &[]).unwrap().is_empty(),
        "erase_id drops its rows"
    );
    assert_eq!(
        MemoryApi::erase(&mut eng, &format!("project:{tag}"), 2).unwrap(),
        1
    );
    assert!(
        r.in_edges("estate", &code, &[]).unwrap().is_empty(),
        "erase drops the rows of every erased memory"
    );
}

#[test]
fn sqlite_about_edges_follow_the_memory() {
    about_edges_follow_the_memory(Arc::new(XedgeStore::in_memory().unwrap()), "sqlite");
}

#[cfg(feature = "postgres")]
#[test]
fn postgres_about_edges_follow_the_memory() {
    let Ok(url) = std::env::var("TEST_POSTGRES_URL") else {
        eprintln!("xedge_backend: TEST_POSTGRES_URL not set — skipping");
        return;
    };
    let schema = wicked_estate_overlay::pg_shim::PgSchema::parse("estate_xedge_mtest").unwrap();
    let xedge = Arc::new(wicked_estate_overlay::PgXedgeStore::open(&url, &schema).unwrap());
    let tag = format!(
        "pg{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    about_edges_follow_the_memory(xedge, &tag);
}
