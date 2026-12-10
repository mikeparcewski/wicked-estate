//! Operator ruling D-5: `wicked-estate team provision --extensions pg_trgm` installs pg_trgm in
//! the team Postgres, and `stats` reports the text search mode the store detected when it opened:
//! `tsvector` (no extension) before, `tsvector+pg_trgm` after. Needs a `--features postgres`
//! build and `TEST_POSTGRES_PROVISION_URL`: a superuser URL of a FRESH database (the CI postgres
//! job creates one), since the test installs an extension in it. Skips otherwise.

#![cfg(feature = "postgres")]

use std::path::Path;
use std::process::{Command, Output};

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_wicked-estate"))
        .current_dir(dir)
        .args(args)
        .env(
            "WICKED_ESTATE_EMIT_PROGRAM",
            "wicked-bus-absent-team-provision",
        )
        .env("WICKED_ESTATE_EMIT_DEADLETTER", dir.join("emit.ndjson"))
        .env("GIT_CEILING_DIRECTORIES", dir.parent().unwrap())
        .env_remove("WICKED_OTEL_ENDPOINT")
        .env_remove("WICKED_OTEL_HEADERS")
        .env_remove("WICKED_ESTATE_DB")
        .env_remove("WICKED_STORE_URL")
        .env_remove("WICKED_RUNTIME")
        .output()
        .expect("spawn wicked-estate")
}

fn ok(out: &Output, what: &str) -> String {
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success(),
        "{what}: {:?}\nstdout: {stdout}\nstderr: {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    stdout
}

fn stats_mode(dir: &Path, url: &str) -> (String, serde_json::Value) {
    let text = ok(&run(dir, &["stats", "--db", url]), "stats");
    let json = ok(&run(dir, &["stats", "--json", "--db", url]), "stats --json");
    let doc: serde_json::Value = serde_json::from_str(&json).expect("stats --json");
    (text, doc["search_mode"].clone())
}

#[test]
fn provision_installs_pg_trgm_and_stats_reports_the_mode() {
    let Ok(bare) = std::env::var("TEST_POSTGRES_PROVISION_URL") else {
        eprintln!("team_provision_pg_cli: TEST_POSTGRES_PROVISION_URL not set — skipping");
        return;
    };
    // A store spec names its schema; the extension itself is per database.
    let sep = if bare.contains('?') { '&' } else { '?' };
    let url = format!("{bare}{sep}schema=estate_provision_cli");
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path();
    std::fs::write(
        dir.join("fixture.ts"),
        "export function promptSubmit() { return 1; }\n",
    )
    .unwrap();
    ok(&run(dir, &["index", ".", "--db", &url]), "index");

    let password = url
        .split_once("://")
        .and_then(|(_, r)| r.split_once('@'))
        .and_then(|(u, _)| u.split_once(':'))
        .map(|(_, p)| format!(":{p}@"))
        .expect("a URL with a password");
    let (text, mode) = stats_mode(dir, &url);
    assert!(text.contains("search mode: tsvector\n"), "{text}");
    assert_eq!(mode, "tsvector");

    // Only listed extensions; nothing is installed for a refused one.
    let out = run(
        dir,
        &[
            "team",
            "provision",
            "--extensions",
            "pgvector",
            "--db",
            &url,
        ],
    );
    assert!(!out.status.success());
    assert!(!String::from_utf8_lossy(&out.stderr).contains(&password));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("supported: pg_trgm"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // A local store is refused.
    let out = run(
        dir,
        &[
            "team",
            "provision",
            "--extensions",
            "pg_trgm",
            "--db",
            "local.db",
        ],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("needs a postgres:// store"));

    let out = ok(
        &run(
            dir,
            &[
                "team",
                "provision",
                "--extensions",
                "pg_trgm",
                "--json",
                "--db",
                &url,
            ],
        ),
        "provision",
    );
    let doc: serde_json::Value = serde_json::from_str(&out).expect("provision --json");
    assert_eq!(doc["provisioned"][0]["extension"], "pg_trgm");
    assert_eq!(doc["provisioned"][0]["already_installed"], false);
    assert!(!out.contains(&password), "the store URL reached stdout");

    let again = ok(
        &run(
            dir,
            &["team", "provision", "--extensions", "pg_trgm", "--db", &url],
        ),
        "provision again",
    );
    assert!(
        again.contains("pg_trgm was already installed in schema"),
        "{again}"
    );

    let (text, mode) = stats_mode(dir, &url);
    assert!(text.contains("search mode: tsvector+pg_trgm\n"), "{text}");
    assert_eq!(mode, "tsvector+pg_trgm");
}
