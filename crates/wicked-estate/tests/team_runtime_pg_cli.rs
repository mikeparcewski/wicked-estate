//! wicked-estate#725: a Postgres store URL never reaches the CLI's output.
//!
//! A `postgres://` spec carries the user and password. Before, `index` printed it whole
//! ("indexed . (postgres://user:password@host/db) → …"), so a team run put the store password on
//! stdout. Every place the CLI prints a store spec now shows only its scheme. Needs a live
//! Postgres (`TEST_POSTGRES_URL`, as the store crate's conformance tests) and a
//! `--features postgres` build; it skips otherwise. The CI postgres job runs it.

#![cfg(feature = "postgres")]

use std::path::Path;
use std::process::{Command, Output};

fn run(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_wicked-estate"));
    cmd.current_dir(dir)
        .args(args)
        .env(
            "WICKED_ESTATE_EMIT_PROGRAM",
            "wicked-bus-absent-team-pg-cli",
        )
        .env("WICKED_ESTATE_EMIT_DEADLETTER", dir.join("emit.ndjson"))
        .env("GIT_CEILING_DIRECTORIES", dir.parent().unwrap())
        .env_remove("WICKED_OTEL_ENDPOINT")
        .env_remove("WICKED_OTEL_HEADERS")
        .env_remove("WICKED_ESTATE_DB")
        .env_remove("WICKED_STORE_URL");
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.output().expect("spawn wicked-estate")
}

/// One command line and the environment it runs with.
type Case<'a> = (&'a [&'a str], &'a [(&'a str, &'a str)]);

/// The password in a `postgres://user:password@host/db` URL.
fn password(url: &str) -> &str {
    let rest = url.split_once("://").expect("a URL").1;
    let userinfo = rest.split_once('@').expect("a URL with credentials").0;
    userinfo.split_once(':').expect("a URL with a password").1
}

#[test]
fn a_postgres_store_url_is_never_printed() {
    let Ok(bare) = std::env::var("TEST_POSTGRES_URL") else {
        eprintln!("team_runtime_pg_cli: TEST_POSTGRES_URL not set — skipping");
        return;
    };
    // A store spec names its schema (one team database, one schema per store and repo). One per
    // run, so a schema an earlier run indexed (another temp dir) is never this run's.
    let sep = if bare.contains('?') { '&' } else { '?' };
    let schema = format!("estate_team_cli_{}", std::process::id());
    let url = format!("{bare}{sep}schema={schema}");
    let secret = password(&bare).to_string();
    let host = bare.split_once('@').unwrap().1.to_string();
    // A short password (CI's is `wicked`) also occurs in ordinary output (`wicked-estate`), so
    // only its URL form `:password@` is checked then; a long one is checked bare.
    let leak = if secret.len() >= 12 {
        secret.clone()
    } else {
        format!(":{secret}@")
    };
    // The same credentials against a port nothing listens on: the connect error is printed.
    let (userinfo, _) = bare.rsplit_once('@').unwrap();
    let refused = format!("{userinfo}@127.0.0.1:1/estate_test?schema={schema}");
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path();
    std::fs::write(
        dir.join("fixture.ts"),
        "export function caller() { return callee(); }\n\
         export function callee() { return 1; }\n",
    )
    .unwrap();
    // The team store is WICKED_STORE_URL alone: no WICKED_RUNTIME (D-6).
    let team = [("WICKED_STORE_URL", url.as_str())];
    let team_bare = [("WICKED_STORE_URL", bare.as_str())];
    // crew/garden's hand-off: the same URL in WICKED_STORE_URL and WICKED_ESTATE_DB (padded here,
    // as a templated env can be). It is the team store: served, with no warning.
    let padded = format!(" {url}\n");
    let crew_pin = [
        ("WICKED_STORE_URL", url.as_str()),
        ("WICKED_ESTATE_DB", padded.as_str()),
    ];
    let cases: [Case; 11] = [
        // The URL as an explicit --db.
        (&["index", ".", "--db", &url], &[]),
        (&["stats", "--json", "--db", &url], &[]),
        (&["stats", "--db", &url], &[]),
        // The URL as the team store.
        (&["index", "."], &team),
        (&["stats"], &team),
        (&["traverse", "caller"], &team),
        // crew/garden's identical Postgres pin.
        (&["stats"], &crew_pin),
        (&["traverse", "caller"], &crew_pin),
        // A store that refuses the connection: the command fails, the error names no URL.
        (&["stats", "--db", &refused], &[]),
        // A URL that names no schema: refused before any connection, the error names no URL.
        (&["stats", "--db", &bare], &[]),
        (&["stats"], &team_bare),
    ];
    for (args, env) in cases {
        let out = run(dir, args, env);
        let (stdout, stderr) = (
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        let shown = args.iter().take(2).copied().collect::<Vec<_>>();
        // A failure message must not print the password either.
        let no_schema = args.contains(&bare.as_str()) || env == team_bare.as_slice();
        let expect_ok = !args.contains(&refused.as_str()) && !no_schema;
        assert_eq!(
            out.status.success(),
            expect_ok,
            "{shown:?}: {}",
            stderr.replace(&secret, "<redacted>")
        );
        for (name, text) in [("stdout", &stdout), ("stderr", &stderr)] {
            assert!(
                !text.contains(&leak),
                "{shown:?}: the store password reached {name}"
            );
            assert!(
                !text.contains(&host),
                "{shown:?}: the store URL reached {name}"
            );
        }
        if env == team.as_slice() || env == crew_pin.as_slice() {
            assert!(
                !stderr.contains("WARNING"),
                "{shown:?}: the team store was warned about: {}",
                stderr.replace(&secret, "<redacted>")
            );
        }
        if no_schema {
            assert!(
                stderr.contains("?schema="),
                "{shown:?}: the refusal does not name the rule: {}",
                stderr.replace(&secret, "<redacted>")
            );
        }
        if args[0] == "index" {
            assert!(
                stdout.contains("postgres://…"),
                "{shown:?}: {}",
                stdout.replace(&secret, "<redacted>")
            );
        }
    }
    // The team store runs never fell back to the local default graph.
    assert!(
        !dir.join(".wicked-estate").exists(),
        "a team store run wrote the local default graph"
    );
    // Bus events that could not be delivered land in the dead-letter file: no URL there either.
    let events = std::fs::read_to_string(dir.join("emit.ndjson")).unwrap_or_default();
    assert!(
        !events.contains(&leak),
        "the store password reached a bus event"
    );
    assert!(!events.contains(&host), "the store URL reached a bus event");
}

/// #405 on Postgres: a graph holding text written before secret redaction is refused by the CLI's
/// read commands, as the MCP server refuses it, since a Postgres graph cannot withhold that text on
/// read. The graph is made pending the way an older build left one: its redaction epoch is older
/// than this build's.
#[test]
fn a_postgres_graph_pending_redaction_is_refused_by_read_commands() {
    let Ok(bare) = std::env::var("TEST_POSTGRES_URL") else {
        eprintln!("team_runtime_pg_cli: TEST_POSTGRES_URL not set — skipping");
        return;
    };
    let sep = if bare.contains('?') { '&' } else { '?' };
    let schema = format!("estate_team_cli_pending_{}", std::process::id());
    let url = format!("{bare}{sep}schema={schema}");
    let leak = format!(":{}@", password(&bare));
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path();
    std::fs::write(
        dir.join("fixture.ts"),
        "export function caller() { return callee(); }\n\
         export function callee() { return 1; }\n",
    )
    .unwrap();
    let index = run(dir, &["index", ".", "--db", &url], &[]);
    assert!(index.status.success(), "index failed");
    let source = |dir: &Path| run(dir, &["source", "caller", "--db", &url], &[]);
    let served = source(dir);
    assert!(
        served.status.success() && String::from_utf8_lossy(&served.stdout).contains("callee()"),
        "fixture: a current graph serves its source"
    );

    let mut store = wicked_estate_store::PostgresStore::open(
        &bare,
        &wicked_estate_store::PgSchema::parse(&schema).unwrap(),
    )
    .expect("open the indexed schema");
    store
        .meta_set(wicked_estate_core::redact::REDACTION_EPOCH_KEY, "1")
        .expect("age the redaction epoch");
    drop(store);

    for args in [
        &["source", "caller", "--db", &url][..],
        &["query", "caller", "--db", &url][..],
        &["export", "--db", &url][..],
    ] {
        let out = run(dir, args, &[]);
        let (stdout, stderr) = (
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        assert!(
            !out.status.success(),
            "{:?} served a graph pending redaction",
            args[0]
        );
        assert!(
            stderr.contains("before secret redaction") && stderr.contains("refuses it"),
            "{:?}: {}",
            args[0],
            stderr.replace(&leak, "<redacted>")
        );
        assert!(
            !stdout.contains("callee()"),
            "{:?}: text was printed",
            args[0]
        );
        assert!(
            !stdout.contains(&leak) && !stderr.contains(&leak),
            "{:?}: the store password was printed",
            args[0]
        );
    }
}
