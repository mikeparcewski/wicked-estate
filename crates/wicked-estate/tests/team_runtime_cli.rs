//! wicked-estate#725: the CLI resolves its store by the same rule as the MCP server.
//!
//! An explicit `--db` outranks `WICKED_RUNTIME=team`: the command serves that local store and
//! warns on stderr. Before, the CLI resolved the profile before it read `--db`, so team without a
//! store URL failed every command, even one naming its store, while the MCP served it silently.
//! Covers the three places a command reads `--db`: the shared parser (`stats`, `index`), a
//! RetrievalTool-backed command (`traverse`) and the self-parsing `supports`.

use std::path::Path;
use std::process::{Command, Output};

// ggignore: a made-up test credential; the CLI must never print it.
const TEAM_URL: &str = "postgres://wicked:t3am-s3cret@pg.invalid:5432/estate";

fn run(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_wicked-estate"));
    cmd.current_dir(dir)
        .args(args)
        .env("WICKED_ESTATE_EMIT_PROGRAM", "wicked-bus-absent-team-cli")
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

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// A scratch repo indexed into `graph.db` under the local profile.
fn indexed() -> tempfile::TempDir {
    let scratch = tempfile::tempdir().unwrap();
    std::fs::write(
        scratch.path().join("fixture.ts"),
        "export function caller() { return callee(); }\n\
         export function callee() { return 1; }\n",
    )
    .unwrap();
    let out = run(scratch.path(), &["index", ".", "--db", "graph.db"], &[]);
    assert!(out.status.success(), "index failed: {}", stderr(&out));
    assert!(!stderr(&out).contains("WICKED_RUNTIME"), "{}", stderr(&out));
    scratch
}

const COMMANDS: &[&[&str]] = &[
    &["stats", "--db", "graph.db"],
    &["traverse", "caller", "--db", "graph.db"],
    &["supports", "owners", "--db", "graph.db"],
];

#[test]
fn an_explicit_db_under_team_without_a_store_url_is_served_with_a_warning() {
    let scratch = indexed();
    for args in COMMANDS {
        let out = run(scratch.path(), args, &[("WICKED_RUNTIME", "team")]);
        let err = stderr(&out);
        assert!(out.status.success(), "{args:?} failed: {err}");
        assert!(
            err.contains("WARNING") && err.contains("'graph.db'"),
            "{args:?}: {err}"
        );
        assert!(err.contains("no team store to serve"), "{args:?}: {err}");
        assert_eq!(
            err.matches("[wicked-estate] WARNING:").count(),
            1,
            "{args:?}: {err}"
        );
    }
}

#[test]
fn an_explicit_db_under_team_with_a_store_url_is_served_with_a_warning() {
    let scratch = indexed();
    for args in COMMANDS {
        let out = run(
            scratch.path(),
            args,
            &[("WICKED_RUNTIME", "team"), ("WICKED_STORE_URL", TEAM_URL)],
        );
        let err = stderr(&out);
        assert!(out.status.success(), "{args:?} failed: {err}");
        assert!(err.contains("NOT the shared team store"), "{args:?}: {err}");
        assert_eq!(
            err.matches("[wicked-estate] WARNING:").count(),
            1,
            "{args:?}: {err}"
        );
        assert!(
            !err.contains("t3am-s3cret"),
            "{args:?}: credential on stderr"
        );
        assert!(!err.contains("pg.invalid"), "{args:?}: store URL on stderr");
    }
}

#[test]
fn without_an_explicit_db_a_broken_team_profile_still_fails_loud() {
    let scratch = indexed();
    for args in [
        &["stats"][..],
        &["traverse", "caller"],
        &["supports", "owners"],
    ] {
        let out = run(scratch.path(), args, &[("WICKED_RUNTIME", "team")]);
        assert!(!out.status.success(), "{args:?} ran under team with no URL");
        assert!(
            stderr(&out).contains("WICKED_STORE_URL"),
            "{args:?}: {}",
            stderr(&out)
        );
    }
}

#[test]
fn an_unrecognized_profile_without_an_explicit_db_still_fails_loud() {
    let scratch = indexed();
    for args in COMMANDS {
        let bare: Vec<&str> = args
            .iter()
            .copied()
            .filter(|a| !["--db", "graph.db"].contains(a))
            .collect();
        let out = run(scratch.path(), &bare, &[("WICKED_RUNTIME", "prod")]);
        assert!(
            !out.status.success(),
            "{bare:?} ran under WICKED_RUNTIME=prod"
        );
        assert!(
            stderr(&out).contains("'prod'"),
            "{bare:?}: {}",
            stderr(&out)
        );
        // With an explicit store the value is reported, not fatal: the MCP server honored --db
        // under any profile value before #725, and the CLI now applies the same rule.
        let out = run(scratch.path(), args, &[("WICKED_RUNTIME", "prod")]);
        let err = stderr(&out);
        assert!(out.status.success(), "{args:?}: {err}");
        assert!(err.contains("'prod'"), "{args:?}: {err}");
        assert_eq!(
            err.matches("[wicked-estate] WARNING:").count(),
            1,
            "{args:?}: {err}"
        );
    }
}

#[test]
fn help_never_needs_a_working_profile() {
    // Help opens no store, so a broken profile must not stand between a caller and it: crew's
    // team-auth daemons run with WICKED_RUNTIME=team and no WICKED_STORE_URL.
    let scratch = indexed();
    for env in [
        &[("WICKED_RUNTIME", "team")][..],
        &[("WICKED_RUNTIME", "prod")],
    ] {
        for args in [
            &["help"][..],
            &["stats", "--help"],
            &["stats", "--db", "graph.db", "--help"],
            &["traverse", "--help"],
            &["supports", "--help"],
        ] {
            let out = run(scratch.path(), args, env);
            let err = stderr(&out);
            assert!(out.status.success(), "{args:?} {env:?}: {err}");
            assert!(!err.contains("WICKED_RUNTIME"), "{args:?} {env:?}: {err}");
            assert!(!out.stdout.is_empty(), "{args:?} {env:?}: no help printed");
        }
    }
}

#[test]
fn a_credential_bearing_spec_or_profile_value_is_never_printed() {
    let scratch = indexed();
    let secret = "t3am-s3cret";
    let cases: &[Case] = &[
        // A non-postgres team URL is refused without echoing it.
        (
            &["stats"],
            &[
                ("WICKED_RUNTIME", "team"),
                ("WICKED_STORE_URL", "mysql://u:t3am-s3cret@h/d"),
            ],
        ),
        // A URL pasted into WICKED_RUNTIME, with and without --db.
        (&["stats"], &[("WICKED_RUNTIME", TEAM_URL)]),
        (
            &["stats", "--db", "graph.db"],
            &[("WICKED_RUNTIME", TEAM_URL)],
        ),
        // A postgres --db this build cannot open (no `postgres` feature), and other schemes.
        (&["index", ".", "--db", TEAM_URL], &[]),
        (&["stats", "--db", TEAM_URL], &[]),
        // A URL in a SQLite slot: SQLite's open error names the spec it was handed.
        (&["index", ".", "--db", "mysql://u:t3am-s3cret@h/d"], &[]),
        (&["stats", "--db", "mysql://u:t3am-s3cret@h/d"], &[]),
        (
            &["stats", "--db", "surrealdb://u:t3am-s3cret@h/d"],
            &[("WICKED_RUNTIME", "team"), ("WICKED_STORE_URL", TEAM_URL)],
        ),
        // SQLite drops `sqlite://` and names the rest in its open error.
        (&["stats", "--db", "sqlite://u:t3am-s3cret@h/d"], &[]),
        (&["index", ".", "--db", "file://u:t3am-s3cret@h/d"], &[]),
        // A flag value echoed back in a usage error.
        (
            &["supports", "owners", "--db=mysql://u:t3am-s3cret@h/d"],
            &[],
        ),
        (
            &[
                "cross-graph",
                "x",
                "--dbs",
                "graph.db,,mysql://u:t3am-s3cret@h/d",
            ],
            &[],
        ),
        (&["stats", "-x=mysql://u:t3am-s3cret@h/d"], &[]),
    ];
    for &(args, env) in cases {
        let out = run(scratch.path(), args, env);
        for text in [
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        ] {
            assert!(
                !text.contains(secret),
                "{:?}: a credential was printed",
                args[0]
            );
            assert!(
                !text.contains("pg.invalid"),
                "{:?}: a store URL was printed",
                args[0]
            );
        }
    }
    // Bus events that could not be delivered land in the dead-letter file: no spec there either.
    if let Ok(events) = std::fs::read_to_string(scratch.path().join("emit.ndjson")) {
        assert!(!events.contains(secret), "a credential reached a bus event");
        assert!(
            !events.contains("pg.invalid"),
            "a store URL reached a bus event"
        );
    }
}
