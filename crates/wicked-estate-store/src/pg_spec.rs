//! Team Postgres: which schema a store lives in (estate team mode, operator rulings D-2/D-3).
//!
//! One team database holds one schema per store kind (graph, memory, knowledge, xedge) and per
//! repo. Every Postgres open names its schema; nothing defaults one. A store spec carries it as a
//! `schema` query parameter (`postgres://…/db?schema=estate_memory`), which [`split_pg_spec`]
//! takes off before the URL reaches the driver. [`PgSchema::for_store`] is the naming rule every
//! caller derives a schema from. Plain Rust, no driver: it builds without the `postgres` feature,
//! so a build that cannot open Postgres still names and compares team stores the same way.

use sha1::{Digest as _, Sha1};
use wicked_estate_core::{Error, Result};

/// The kinds of store an estate process keeps. Each kind gets its own schema, so their tables
/// (every kind has a `nodes` table) never mix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PgStoreKind {
    Graph,
    Memory,
    Knowledge,
    Xedge,
}

impl PgStoreKind {
    pub fn as_str(self) -> &'static str {
        match self {
            PgStoreKind::Graph => "graph",
            PgStoreKind::Memory => "memory",
            PgStoreKind::Knowledge => "knowledge",
            PgStoreKind::Xedge => "xedge",
        }
    }
}

/// Postgres truncates a longer identifier silently (NAMEDATALEN - 1), which could merge two
/// stores' schemas; a longer name is refused instead.
const MAX_SCHEMA_LEN: usize = 63;

/// How many hex digits of the repo key's SHA-1 a repo schema carries.
const REPO_HASH_LEN: usize = 8;

const RULE: &str = "a schema name is 1-63 bytes of [a-z0-9_], starts with a letter or `_`, and \
                    does not start with `pg_`";

/// A validated Postgres schema name for one estate store.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PgSchema(String);

impl PgSchema {
    /// Validate an explicit schema name. Lowercase only, so the name means the same quoted or not.
    /// The name is not echoed in the error: a mistyped spec can put anything here.
    pub fn parse(name: &str) -> Result<Self> {
        let ok = !name.is_empty()
            && name.len() <= MAX_SCHEMA_LEN
            && name.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
            && name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
            && !name.starts_with("pg_");
        if ok {
            Ok(Self(name.to_string()))
        } else {
            Err(Error::Invalid(format!(
                "invalid Postgres schema name: {RULE}"
            )))
        }
    }

    /// The naming rule (D-2/D-3). Without a repo: `estate_<kind>`. With a repo key (trimmed of
    /// whitespace first): `estate_<kind>__<slug>_<hash>`. `<hash>` is the first 8 hex digits of
    /// the SHA-1 of the trimmed key's UTF-8 bytes, so two keys with the same slug never share a
    /// schema. `<slug>` keeps the key's ASCII letters and digits, lowercased; every run of other
    /// characters (non-ASCII included) becomes one `_`; it is cut so the name fits 63 bytes, then
    /// leading and trailing `_` are removed. An empty slug gives `estate_<kind>__<hash>`. A graph is always per repo, so a graph needs a repo key. Callers pass a canonical
    /// key (for example `github.com/owner/name`): a different spelling of the same repo is a
    /// different schema.
    pub fn for_store(kind: PgStoreKind, repo: Option<&str>) -> Result<Self> {
        let base = format!("estate_{}", kind.as_str());
        let Some(repo) = repo else {
            if kind == PgStoreKind::Graph {
                return Err(Error::Invalid(
                    "a team graph schema is per repo: pass the repo key (one schema per store \
                     and repo, D-3)"
                        .into(),
                ));
            }
            return Self::parse(&base);
        };
        let repo = repo.trim();
        if repo.is_empty() {
            return Err(Error::Invalid(
                "the repo key of a team store is empty".into(),
            ));
        }
        let hash = format!("{:x}", Sha1::digest(repo.as_bytes()));
        let hash = &hash[..REPO_HASH_LEN];
        let mut slug = String::new();
        for c in repo.chars() {
            if c.is_ascii_alphanumeric() {
                slug.push(c.to_ascii_lowercase());
            } else if !slug.ends_with('_') {
                slug.push('_');
            }
        }
        // `base__` + slug + `_` + hash fits in MAX_SCHEMA_LEN; the slug is ASCII, so a byte cut
        // is a char cut.
        let room = MAX_SCHEMA_LEN - base.len() - 2 - 1 - REPO_HASH_LEN;
        slug.truncate(room);
        let slug = slug.trim_matches('_');
        if slug.is_empty() {
            Self::parse(&format!("{base}__{hash}"))
        } else {
            Self::parse(&format!("{base}__{slug}_{hash}"))
        }
    }

    pub fn name(&self) -> &str {
        &self.0
    }

    /// The name as a quoted SQL identifier. Validation already keeps `"` out; it is doubled
    /// anyway, so quoting never depends on the validation.
    pub fn quoted(&self) -> String {
        format!("\"{}\"", self.0.replace('"', "\"\""))
    }
}

impl std::fmt::Display for PgSchema {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn is_pg_url(spec: &str) -> bool {
    spec.starts_with("postgres://") || spec.starts_with("postgresql://")
}

/// Percent-decode a URL part; in a query (`plus`), `+` is a space too. A malformed escape is
/// kept as written, as the URL parser keeps it.
fn decode(s: &str, plus: bool) -> String {
    let hex = |c: Option<&u8>| c.and_then(|c| (*c as char).to_digit(16));
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            if let (Some(h), Some(l)) = (hex(b.get(i + 1)), hex(b.get(i + 2))) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(if plus && b[i] == b'+' { b' ' } else { b[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The `key=value` parts of a URL query, raw, each with its decoded key and value (as the
/// driver's URL parser decodes them).
fn query_pairs(query: &str) -> Vec<(&str, String, String)> {
    query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (p, decode(k, true), decode(v, true))
        })
        .collect()
}

/// Split a Postgres store spec into the URL the driver connects to and the store's schema.
/// A spec without exactly one `schema` parameter (a bare `schema` key counts) is refused; no
/// schema is ever assumed. Keys and values are percent-decoded as the driver decodes them, and a
/// `#` fragment is refused: a URL has no query parameters after one. Errors never repeat the
/// spec, which can carry a password.
pub fn split_pg_spec(spec: &str) -> Result<(String, PgSchema)> {
    if !is_pg_url(spec) {
        return Err(Error::Invalid("not a postgres:// store spec".into()));
    }
    if spec.contains('#') {
        return Err(Error::Invalid(
            "a Postgres store spec cannot carry a `#` fragment (percent-encode a `#` in a \
             password as %23)"
                .into(),
        ));
    }
    let (base, query) = spec.split_once('?').unwrap_or((spec, ""));
    let pairs = query_pairs(query);
    let schemas: Vec<&str> = pairs
        .iter()
        .filter(|(_, k, _)| k == "schema")
        .map(|(_, _, v)| v.as_str())
        .collect();
    let schema = match schemas.as_slice() {
        [one] => PgSchema::parse(one)?,
        [] => {
            return Err(Error::Invalid(
                "a Postgres store spec must name its schema: append ?schema=<name> to the URL \
                 (one team database holds one schema per store and repo; the naming rule is \
                 estate_<kind> or estate_<kind>__<repo>_<hash>)"
                    .into(),
            ));
        }
        _ => {
            return Err(Error::Invalid(
                "a Postgres store spec names its schema more than once".into(),
            ));
        }
    };
    let rest: Vec<&str> = pairs
        .iter()
        .filter(|(_, k, _)| k != "schema")
        .map(|(raw, _, _)| *raw)
        .collect();
    let url = if rest.is_empty() {
        base.to_string()
    } else {
        format!("{base}?{}", rest.join("&"))
    };
    Ok((url, schema))
}

/// True when a Postgres URL already carries a `schema` parameter (decoded as the driver decodes
/// keys). The store opens take the schema as an argument, so a URL that also names one is
/// ambiguous and refused.
#[cfg(any(feature = "postgres", test))]
pub(crate) fn url_names_schema(url: &str) -> bool {
    url.split_once('?').is_some_and(|(_, q)| {
        query_pairs(q.split('#').next().unwrap_or(""))
            .iter()
            .any(|(_, k, _)| k == "schema")
    })
}

/// What makes two store specs the same store, for the MCP server's startup collision guard.
/// A Postgres spec is the same store as another on the same host, port, database AND schema,
/// whoever connects (user and password are dropped); two schemas in one database are two
/// stores. The `host`, `hostaddr`, `port`, `dbname` and `user` query parameters override the
/// URL's own parts, as in the driver, and parts are percent-decoded. An omitted part takes only
/// these defaults: host `PGHOST` or `localhost`, port `PGPORT` or 5432, user `PGUSER` or empty,
/// database `PGDATABASE` or that user. The driver has more defaults that this key does not apply:
/// `PGHOSTADDR`, the OS user name when `PGUSER` is unset, and a Unix-socket host. So a spec that
/// spells one of those values out and a spec that leaves it to the driver get different keys,
/// and the guard does not see them as one store. Any other spec is a file, named as the store
/// factory reads it (`sqlite://<path>` or a bare path): its canonical path, or the path as given
/// when it has none. The key is an identity, not display text: print it through
/// [`crate::display_spec`] (a spec the parser cannot read can keep a credential in its key).
pub fn store_key(spec: &str) -> String {
    if !is_pg_url(spec) {
        let path = match crate::StoreBackend::parse(spec) {
            crate::StoreBackend::Sqlite { path } => path,
            _ => spec.to_string(),
        };
        return std::fs::canonicalize(&path)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or(path);
    }
    let after = spec.split_once("://").map_or("", |(_, r)| r);
    let after = after.split('#').next().unwrap_or("");
    let (before_query, query) = after.split_once('?').unwrap_or((after, ""));
    let (authority, path) = before_query.split_once('/').unwrap_or((before_query, ""));
    let (userinfo, hostport) = authority.rsplit_once('@').unwrap_or(("", authority));
    let mut user = decode(userinfo.split(':').next().unwrap_or(""), false);
    // `[::1]:5433` keeps its brackets; the port is what follows the last `:` after them.
    let (host, port) = match hostport.rfind(':') {
        Some(i) if !hostport[i..].contains(']') => (&hostport[..i], &hostport[i + 1..]),
        _ => (hostport, ""),
    };
    let (mut host, mut port) = (decode(host, false), port.to_string());
    let mut db = decode(path, false);
    let mut schema = String::new();
    for (_, k, v) in query_pairs(query) {
        match k.as_str() {
            "host" | "hostaddr" => host = v,
            "port" => port = v,
            "dbname" => db = v,
            "user" => user = v,
            "schema" if schema.is_empty() => schema = v,
            _ => {}
        }
    }
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    if host.is_empty() {
        host = env("PGHOST").unwrap_or_else(|| "localhost".into());
    }
    if port.is_empty() {
        port = env("PGPORT").unwrap_or_else(|| "5432".into());
    }
    if user.is_empty() {
        user = env("PGUSER").unwrap_or_default();
    }
    if db.is_empty() {
        db = env("PGDATABASE").unwrap_or(user);
    }
    format!(
        "postgres://{}:{port}/{db}?schema={schema}",
        host.to_ascii_lowercase()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_names_are_validated() {
        for ok in [
            "estate_memory",
            "_x",
            "a",
            "estate_graph__wicked_estate_1a2b3c4d",
        ] {
            assert_eq!(PgSchema::parse(ok).unwrap().name(), ok);
        }
        let long = "a".repeat(64);
        for bad in [
            "",
            "Estate",
            "1abc",
            "a-b",
            "a b",
            "x\";drop schema public;--",
            "pg_temp",
            "sch\u{e9}ma",
            long.as_str(),
        ] {
            let err = PgSchema::parse(bad).unwrap_err().to_string();
            assert!(err.contains("schema name"), "{bad:?}: {err}");
            if bad.len() > 3 {
                assert!(!err.contains(bad), "the error echoes the name: {err}");
            }
        }
        assert!(PgSchema::parse(&"a".repeat(63)).is_ok());
    }

    #[test]
    fn the_naming_rule() {
        use PgStoreKind::*;
        assert_eq!(
            PgSchema::for_store(Memory, None).unwrap().name(),
            "estate_memory"
        );
        assert_eq!(
            PgSchema::for_store(Knowledge, None).unwrap().name(),
            "estate_knowledge"
        );
        assert_eq!(
            PgSchema::for_store(Xedge, None).unwrap().name(),
            "estate_xedge"
        );
        let err = PgSchema::for_store(Graph, None).unwrap_err().to_string();
        assert!(err.contains("per repo"), "{err}");
        assert!(PgSchema::for_store(Graph, Some("  ")).is_err());

        let g = PgSchema::for_store(Graph, Some("github.com/Owner/Wicked-Estate")).unwrap();
        let hash = format!(
            "{:x}",
            Sha1::digest("github.com/Owner/Wicked-Estate".as_bytes())
        );
        assert_eq!(
            g.name(),
            format!(
                "estate_graph__github_com_owner_wicked_estate_{}",
                &hash[..8]
            )
        );
        // Deterministic, and the key is trimmed before it is hashed.
        assert_eq!(
            PgSchema::for_store(Graph, Some(" github.com/Owner/Wicked-Estate\n")).unwrap(),
            g
        );
        // Same slug, different keys: different schemas.
        let a = PgSchema::for_store(Graph, Some("org/a-b")).unwrap();
        let b = PgSchema::for_store(Graph, Some("org/a_b")).unwrap();
        assert_ne!(a, b);
        assert!(a.name().starts_with("estate_graph__org_a_b_"), "{a}");
        // Every kind takes a repo key.
        assert!(
            PgSchema::for_store(Memory, Some("org/a"))
                .unwrap()
                .name()
                .starts_with("estate_memory__org_a_")
        );
        // A long key fits in 63 bytes and keeps its hash.
        let long = format!("github.com/org/{}", "x".repeat(300));
        let l = PgSchema::for_store(Knowledge, Some(&long)).unwrap();
        assert!(l.name().len() <= 63, "{}", l.name().len());
        let lh = format!("{:x}", Sha1::digest(long.as_bytes()));
        assert!(l.name().ends_with(&format!("_{}", &lh[..8])), "{l}");
        // A key with no ASCII letters or digits still gets a schema, from its hash alone.
        let u = PgSchema::for_store(Graph, Some("日本")).unwrap();
        assert!(
            u.name().starts_with("estate_graph__") && u.name().len() == 22,
            "{u}"
        );
    }

    #[test]
    fn quoting() {
        assert_eq!(
            PgSchema::parse("estate_memory").unwrap().quoted(),
            "\"estate_memory\""
        );
    }

    #[test]
    fn a_spec_is_split_into_url_and_schema() {
        let (url, s) = split_pg_spec("postgres://u:p@h:5433/db?schema=estate_memory").unwrap();
        assert_eq!(url, "postgres://u:p@h:5433/db");
        assert_eq!(s.name(), "estate_memory");
        let (url, s) =
            split_pg_spec("postgresql://h/db?sslmode=require&schema=x1&application_name=a")
                .unwrap();
        assert_eq!(url, "postgresql://h/db?sslmode=require&application_name=a");
        assert_eq!(s.name(), "x1");

        let secret = "postgres://u:hunter2-not-real@db.internal/estate"; // ggignore: made-up test value
        for bad in [
            secret.to_string(),
            format!("{secret}?sslmode=require"),
            format!("{secret}?schema=a&schema=b"),
            format!("{secret}?schema=Bad-Name"),
            format!("{secret}?schema="),
        ] {
            let err = split_pg_spec(&bad).unwrap_err().to_string();
            assert!(
                !err.contains("hunter2") && !err.contains("db.internal"),
                "{err}"
            );
        }
        assert!(
            split_pg_spec(secret)
                .unwrap_err()
                .to_string()
                .contains("?schema=")
        );
        assert!(split_pg_spec("/tmp/graph.db").is_err());
        // Keys and values are decoded as the driver decodes them.
        let (url, s) = split_pg_spec("postgres://h/db?%73chema=%65state_memory&a=1").unwrap();
        assert_eq!(
            (url.as_str(), s.name()),
            ("postgres://h/db?a=1", "estate_memory")
        );
        // A bare `schema` key counts: two schema parameters.
        assert!(
            split_pg_spec("postgres://h/db?schema=s&schema")
                .unwrap_err()
                .to_string()
                .contains("more than once")
        );
        // A URL has no query after a fragment.
        assert!(split_pg_spec("postgres://h/db#?schema=s").is_err());
        assert!(split_pg_spec("postgres://h/db?schema=s#x").is_err());
        assert!(url_names_schema("postgres://h/db?%73chema=x"));
        assert!(url_names_schema("postgres://h/db?a=1&schema=x"));
        assert!(!url_names_schema("postgres://h/db?a=1"));
        assert!(!url_names_schema("postgres://h/db"));
    }

    #[test]
    fn store_keys_compare_url_and_schema() {
        let k = store_key;
        // Same database and schema, different users: one store.
        assert_eq!(
            k("postgres://a:pw1@DB.example:5432/estate?schema=estate_memory"),
            k("postgresql://b@db.example/estate?sslmode=require&schema=estate_memory")
        );
        // Same database, different schemas: two stores.
        assert_ne!(
            k("postgres://h/estate?schema=estate_memory"),
            k("postgres://h/estate?schema=estate_knowledge")
        );
        // Different port or database: two stores.
        assert_ne!(
            k("postgres://h:5433/estate?schema=s"),
            k("postgres://h/estate?schema=s")
        );
        assert_ne!(k("postgres://h/a?schema=s"), k("postgres://h/b?schema=s"));
        assert_eq!(
            k("postgres://[::1]:5433/d?schema=s"),
            "postgres://[::1]:5433/d?schema=s"
        );
        assert_eq!(
            k("postgres://[::1]/d?schema=s"),
            "postgres://[::1]:5432/d?schema=s"
        );
        // No credential survives into the key.
        assert!(!k("postgres://u:hunter2@h/d?schema=s").contains("hunter2"));
        // A file is its canonical path.
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("m.db");
        std::fs::write(&f, b"").unwrap();
        let dotted = dir.path().join(".").join("m.db");
        assert_eq!(k(&f.to_string_lossy()), k(&dotted.to_string_lossy()));
        assert_eq!(k("missing/x.db"), "missing/x.db");
        // `sqlite://<path>` names the same file as the bare path.
        assert_eq!(
            k(&format!("sqlite://{}", f.to_string_lossy())),
            k(&f.to_string_lossy())
        );
        // Query overrides and decoding, as the driver applies them.
        assert_eq!(
            k("postgres://h/a?dbname=b&schema=s"),
            k("postgres://h/b?schema=s")
        );
        assert_ne!(
            k("postgres://h/a?dbname=b&schema=s"),
            k("postgres://h/a?dbname=c&schema=s")
        );
        assert_eq!(
            k("postgres://h/%65state?schema=s"),
            k("postgres://h/estate?schema=s")
        );
        assert_eq!(
            k("postgres://x/d?host=H&port=6000&schema=s"),
            k("postgres://h:6000/d?schema=s")
        );
        assert_eq!(k("postgres://h/d?%73chema=s"), k("postgres://h/d?schema=s"));
        // Omitted parts take the defaults `store_key` applies (host `PGHOST` or localhost, port
        // `PGPORT` or 5432, database `PGDATABASE` or the user), not all of the driver's: no
        // `PGHOSTADDR`, OS user name or Unix-socket default.
        if std::env::var_os("PGHOST").is_none() && std::env::var_os("PGDATABASE").is_none() {
            assert_eq!(
                k("postgres://alice@/?schema=s"),
                k("postgres://alice@localhost:5432/alice?schema=s")
            );
        }
    }
}
