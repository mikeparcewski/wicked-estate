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
        .env_remove("WICKED_STORE_URL")
        .env_remove("WICKED_RUNTIME");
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
    let Ok(url) = std::env::var("TEST_POSTGRES_URL") else {
        eprintln!("team_runtime_pg_cli: TEST_POSTGRES_URL not set — skipping");
        return;
    };
    let secret = password(&url).to_string();
    let host = url.split_once('@').unwrap().1.to_string();
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path();
    std::fs::write(
        dir.join("fixture.ts"),
        "export function caller() { return callee(); }\n\
         export function callee() { return 1; }\n",
    )
    .unwrap();
    let team = [
        ("WICKED_RUNTIME", "team"),
        ("WICKED_STORE_URL", url.as_str()),
    ];
    let cases: [Case; 6] = [
        // The URL as an explicit --db, under the local profile.
        (&["index", ".", "--db", &url], &[]),
        (&["stats", "--json", "--db", &url], &[]),
        (&["stats", "--db", &url], &[]),
        // The URL through the team profile.
        (&["index", "."], &team),
        (&["stats"], &team),
        (&["traverse", "caller"], &team),
    ];
    for (args, env) in cases {
        let out = run(dir, args, env);
        let (stdout, stderr) = (
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        let shown = args.iter().take(2).copied().collect::<Vec<_>>();
        // A failure message must not print the password either.
        assert!(
            out.status.success(),
            "{shown:?} failed: {}",
            stderr.replace(&secret, "<redacted>")
        );
        for (name, text) in [("stdout", &stdout), ("stderr", &stderr)] {
            assert!(
                !text.contains(&secret),
                "{shown:?}: the store password reached {name}"
            );
            assert!(
                !text.contains(&host),
                "{shown:?}: the store URL reached {name}"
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
}
