//! wicked-estate#725: the CLI selects its store by the same rule as the MCP server.
//!
//! The team store is `WICKED_STORE_URL` when it names Postgres; estate reads no `WICKED_RUNTIME`
//! (operator ruling D-6: that is wicked-crew's auth setting). A local `--db` or `WICKED_ESTATE_DB`
//! outranks the team store: the command serves that local store and warns on stderr. A team store
//! URL that is used must name its schema, or the command fails before any connection. Covers the
//! three places a command reads `--db`: the shared parser (`stats`, `index`), a
//! RetrievalTool-backed command (`traverse`) and the self-parsing `supports`.

use std::path::Path;
use std::process::{Command, Output};

// ggignore: made-up test credentials; the CLI must never print them.
const TEAM_URL: &str =
    "postgres://wicked:t3am-s3cret@pg.invalid:5432/estate?schema=estate_graph__t_1a2b3c4d";
const BARE_URL: &str = "postgres://wicked:t3am-s3cret@pg.invalid:5432/estate";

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
    assert!(!stderr(&out).contains("WARNING"), "{}", stderr(&out));
    scratch
}

const COMMANDS: &[&[&str]] = &[
    &["stats", "--db", "graph.db"],
    &["traverse", "caller", "--db", "graph.db"],
    &["supports", "owners", "--db", "graph.db"],
];

/// The commands without `--db`, for a store named in the environment.
fn bare<'a>(args: &[&'a str]) -> Vec<&'a str> {
    args.iter()
        .copied()
        .filter(|a| !["--db", "graph.db"].contains(a))
        .collect()
}

/// A local store served under a team store: success, one warning naming where it came from,
/// and no part of the team URL on either stream.
fn assert_served_with_a_warning(out: &Output, args: &[&str], source: &str) {
    let err = stderr(out);
    assert!(out.status.success(), "{args:?} failed: {err}");
    assert!(err.contains("NOT the shared team store"), "{args:?}: {err}");
    assert!(
        err.contains(source) && err.contains("'graph.db'"),
        "{args:?}: {err}"
    );
    assert_eq!(
        err.matches("[wicked-estate] WARNING:").count(),
        1,
        "{args:?}: {err}"
    );
    for text in [String::from_utf8_lossy(&out.stdout), err.as_str().into()] {
        assert!(
            !text.contains("t3am-s3cret"),
            "{args:?}: credential printed"
        );
        assert!(!text.contains("pg.invalid"), "{args:?}: store URL printed");
    }
}

#[test]
fn an_explicit_db_under_a_team_store_url_is_served_with_a_warning() {
    // No WICKED_RUNTIME: the team store URL alone makes the local store worth a warning.
    let scratch = indexed();
    for args in COMMANDS {
        let out = run(scratch.path(), args, &[("WICKED_STORE_URL", TEAM_URL)]);
        assert_served_with_a_warning(&out, args, "--db");
    }
}

#[test]
fn a_local_wicked_estate_db_under_a_team_store_url_is_served_with_a_warning() {
    let scratch = indexed();
    for args in COMMANDS {
        let args = bare(args);
        let out = run(
            scratch.path(),
            &args,
            &[
                ("WICKED_ESTATE_DB", "graph.db"),
                ("WICKED_STORE_URL", TEAM_URL),
            ],
        );
        assert_served_with_a_warning(&out, &args, "WICKED_ESTATE_DB");
    }
}

#[test]
fn wicked_runtime_selects_no_store() {
    // crew sets WICKED_RUNTIME=team for its own auth mode; estate ignores it, whatever it holds,
    // with or without --db: no error, no warning, no mention.
    let scratch = indexed();
    for value in ["team", "local", "prod", TEAM_URL] {
        for args in COMMANDS {
            for (args, env) in [
                (args.to_vec(), vec![("WICKED_RUNTIME", value)]),
                (
                    bare(args),
                    vec![("WICKED_RUNTIME", value), ("WICKED_ESTATE_DB", "graph.db")],
                ),
            ] {
                let out = run(scratch.path(), &args, &env);
                let err = stderr(&out);
                assert!(out.status.success(), "{args:?} {value:?}: {err}");
                assert!(!err.contains("WARNING"), "{args:?} {value:?}: {err}");
                assert!(!err.contains("WICKED_RUNTIME"), "{args:?}: {err}");
                assert!(!err.contains("t3am-s3cret"), "{args:?}: credential printed");
            }
        }
    }
}

#[test]
fn a_store_url_that_does_not_name_postgres_is_inert() {
    let scratch = indexed();
    for url in ["mysql://u:t3am-s3cret@h/d", "sqlite://other.db", "other.db"] {
        for args in COMMANDS {
            let out = run(scratch.path(), args, &[("WICKED_STORE_URL", url)]);
            let err = stderr(&out);
            assert!(out.status.success(), "{args:?} {url}: {err}");
            assert!(!err.contains("WARNING"), "{args:?} {url}: {err}");
            assert!(!err.contains("t3am-s3cret"), "{args:?}: credential printed");
        }
    }
}

#[test]
fn a_team_store_url_that_cannot_be_used_fails_before_connecting() {
    // No --db, no WICKED_ESTATE_DB: the team store is the store, so a URL without a schema, or
    // with an uppercase scheme, is refused naming the variable (never its value). The host does
    // not resolve, so a connection attempt would fail differently.
    let scratch = indexed();
    let upper = TEAM_URL.replacen("postgres", "POSTGRES", 1);
    for (url, why) in [(BARE_URL, "?schema=<name>"), (upper.as_str(), "lowercase")] {
        for args in [
            &["stats"][..],
            &["index", "."],
            &["traverse", "caller"],
            &["supports", "owners"],
        ] {
            let out = run(scratch.path(), args, &[("WICKED_STORE_URL", url)]);
            let err = stderr(&out);
            assert!(!out.status.success(), "{args:?} ran on {why}: {err}");
            assert!(
                err.contains("WICKED_STORE_URL") && err.contains(why),
                "{args:?}: {err}"
            );
            assert!(!err.contains("t3am-s3cret"), "{args:?}: credential printed");
            assert!(!err.contains("pg.invalid"), "{args:?}: store URL printed");
        }
    }
    assert!(
        !scratch.path().join(".wicked-estate").exists(),
        "a refused team store fell back to the local default graph"
    );
}

#[test]
fn help_never_needs_a_usable_team_store() {
    // Help opens no store, so a team store URL that cannot be used must not stand between a
    // caller and it.
    let scratch = indexed();
    for args in [
        &["help"][..],
        &["stats", "--help"],
        &["stats", "--db", "graph.db", "--help"],
        &["traverse", "--help"],
        &["supports", "--help"],
    ] {
        let out = run(scratch.path(), args, &[("WICKED_STORE_URL", BARE_URL)]);
        let err = stderr(&out);
        assert!(out.status.success(), "{args:?}: {err}");
        assert!(!err.contains("WICKED_STORE_URL"), "{args:?}: {err}");
        assert!(!out.stdout.is_empty(), "{args:?}: no help printed");
    }
}

#[test]
fn a_credential_bearing_spec_is_never_printed() {
    let scratch = indexed();
    let secret = "t3am-s3cret";
    let cases: &[Case] = &[
        // A team store URL that cannot be used is refused without echoing it.
        (&["stats"], &[("WICKED_STORE_URL", BARE_URL)]),
        // A team store URL this build may not open (no `postgres` feature) or cannot reach.
        (&["stats"], &[("WICKED_STORE_URL", TEAM_URL)]),
        // A postgres --db this build cannot open (no `postgres` feature), and other schemes.
        (&["index", ".", "--db", TEAM_URL], &[]),
        (&["stats", "--db", TEAM_URL], &[]),
        // A URL in a SQLite slot: SQLite's open error names the spec it was handed.
        (&["index", ".", "--db", "mysql://u:t3am-s3cret@h/d"], &[]),
        (&["stats", "--db", "mysql://u:t3am-s3cret@h/d"], &[]),
        (
            &["stats", "--db", "surrealdb://u:t3am-s3cret@h/d"],
            &[("WICKED_STORE_URL", TEAM_URL)],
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
