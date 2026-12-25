//! codegraph import: for the hybrid languages (TS/JS, Java, Kotlin, C#, Scala, Swift, VB.NET,
//! C/C++, PHP) a pinned codegraph bundle produces extraction and resolution, and estate maps its
//! output onto estate's own ids (DES-estate-lang-fixes, Plan v2, PR-A).
//!
//! The flow inside one `index` run:
//! 1. [`prepare`] rewrites a redacted mirror of the switched files (the same text estate extracts
//!    from, `redact_source`), runs codegraph on the mirror, reads its database and decides a
//!    per-file [`Verdict`]. Unchanged files whose codegraph rows changed are returned so the
//!    caller re-extracts them: estate is the one sync owner.
//! 2. At resolution, the refs of files with an `Ok` verdict and a codegraph-owned kind
//!    ([`Prepared::owns`]) go to [`Prepared::resolve`] instead of estate's name resolvers.
//!    A ref binds the codegraph edge at the same site; codegraph-only edges are added; codegraph
//!    definitions estate lacks get estate-scheme ids.
//! 3. The caller stores [`Prepared::fingerprints_json`] under [`FINGERPRINTS_META`] after the
//!    run commits. A later run with codegraph off re-extracts every file listed there once, so
//!    estate's own resolvers rebuild their edges, and clears the key.
//!
//! Every file codegraph could not fully handle keeps estate's own pipeline and says so on stderr
//! (`CODEGRAPH-SKIPPED: <path> <reason>`). A failed first run keeps estate's pipeline for all
//! files (`CODEGRAPH-FALLBACK: <reason>`); once the store holds codegraph's facts, a failed run
//! stops the index (`CODEGRAPH-FAILED: <reason>`) and the last good graph stays.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use wicked_estate_core::refs::CODEGRAPH_REF_PREFIX;
use wicked_estate_core::symbol::{Descriptor, Suffix, Symbol};
use wicked_estate_core::{
    Confidence, Edge, EdgeKind, Language, Location, Node, NodeKind, ResolutionTier, Span, SymbolId,
    UnresolvedRef,
};

/// The only codegraph release estate runs.
pub const PINNED_VERSION: &str = "1.6.4";

/// sha256 of every file in the extracted 1.6.4 bundle, per platform ([`bundle_tree_digest`]).
/// A platform without an entry refuses to run codegraph (estate's own pipeline runs instead).
/// Computed from the release asset `codegraph-darwin-arm64.tar.gz` (sha256 `daa91427…18cc`, the
/// value in the release's SHA256SUMS, attestation verified). Other platforms are pinned by the
/// install change that fetches their bundles.
const PINNED_TREES: &[(&str, &str)] = &[(
    "darwin-arm64",
    "bd497096474efab32c6bb80093befe0beb1f3feafc0e0e61858fe6c72ad93e3b",
)];

/// Bumped when the fingerprint or verdict encoding changes, so a stored set never compares equal
/// across encodings.
const FINGERPRINT_VERSION: u32 = 1;

/// The default hybrid language list (codegraph language names).
pub const DEFAULT_LANGUAGES: &[&str] = &[
    "typescript",
    "javascript",
    "java",
    "kotlin",
    "csharp",
    "scala",
    "swift",
    "vbnet",
    "c",
    "cpp",
    "php",
];

/// Extension → codegraph language, for the languages estate can hand over. `tsx`/`jsx` belong to
/// `typescript`/`javascript` for the language switch.
fn language_of_ext(ext: &str) -> Option<&'static str> {
    Some(match ext {
        "ts" | "tsx" | "mts" | "cts" => "typescript",
        "js" | "jsx" | "mjs" | "cjs" => "javascript",
        "java" => "java",
        "kt" | "kts" => "kotlin",
        "cs" => "csharp",
        "scala" | "sc" => "scala",
        "swift" => "swift",
        "vb" => "vbnet",
        "c" | "h" => "c",
        "cpp" | "cc" | "cxx" | "hpp" | "hxx" => "cpp",
        "php" => "php",
        _ => return None,
    })
}

/// Project files codegraph's resolvers read (path aliases, package roots, namespaces). They are
/// mirrored (redacted) next to the sources so resolution sees the same configuration.
pub fn is_resolver_config(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    (lower.starts_with("tsconfig") && lower.ends_with(".json"))
        || matches!(
            lower.as_str(),
            "jsconfig.json"
                | "package.json"
                | "pnpm-workspace.yaml"
                | "lerna.json"
                | "composer.json"
                | "go.mod"
                | "build.gradle"
                | "build.gradle.kts"
                | "settings.gradle"
                | "settings.gradle.kts"
                | "pom.xml"
                | "compile_commands.json"
                | "package.swift"
        )
        || lower.ends_with(".csproj")
        || lower.ends_with(".vbproj")
        || lower.ends_with(".sln")
}

/// How a run uses codegraph.
#[derive(Debug, Clone)]
pub struct CodegraphConfig {
    /// The extracted bundle directory (holds `node` and `lib/`).
    pub bundle: PathBuf,
    /// Estate-owned working directory for this repo: the mirror, codegraph's database, the
    /// scratch home and the fingerprints.
    pub state_dir: PathBuf,
    /// Codegraph language names switched to codegraph; empty means [`DEFAULT_LANGUAGES`].
    pub languages: Vec<String>,
    /// Wall-clock limit for one codegraph run.
    pub timeout: Duration,
}

impl CodegraphConfig {
    fn switched(&self, ext: &str) -> bool {
        let Some(lang) = language_of_ext(ext) else {
            return false;
        };
        if self.languages.is_empty() {
            DEFAULT_LANGUAGES.contains(&lang)
        } else {
            self.languages.iter().any(|l| l == lang)
        }
    }

    /// Whether `rel` (any path form) has a switched language.
    pub fn switched_path(&self, rel: &str) -> bool {
        let ext = Path::new(rel)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        self.switched(&ext)
    }

    fn mirror_root(&self) -> PathBuf {
        self.state_dir.join("tree")
    }

    fn db_path(&self) -> PathBuf {
        self.mirror_root().join(".codegraph").join("codegraph.db")
    }
}

/// Store meta key (per repo label) holding the per-file fingerprints of the last codegraph run:
/// a JSON object, estate path → fingerprint. Present only while codegraph covers the repo.
pub const FINGERPRINTS_META: &str = "codegraph_fingerprints";

/// Parse the stored fingerprints; an unreadable value counts as none.
pub fn parse_fingerprints(stored: Option<&str>) -> BTreeMap<String, String> {
    stored
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default()
}

// ── bundle ──────────────────────────────────────────────────────────────────────────────────

fn platform_key() -> String {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        other => other,
    };
    format!("{os}-{arch}")
}

/// sha256 over every file of `dir`, sorted by relative path: for each file,
/// `<rel path>\0<sha256 of its bytes>\n` (a symlink contributes its target text instead).
pub fn bundle_tree_digest(dir: &Path) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    let mut files = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d)? {
            let entry = entry?;
            let ft = entry.file_type()?;
            if ft.is_dir() {
                stack.push(entry.path());
            } else {
                files.push(entry.path());
            }
        }
    }
    let mut rels: Vec<(String, PathBuf)> = files
        .into_iter()
        .map(|p| {
            let rel = p
                .strip_prefix(dir)
                .unwrap_or(&p)
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            (rel, p)
        })
        .collect();
    rels.sort();
    let mut outer = Sha256::new();
    for (rel, p) in rels {
        let meta = std::fs::symlink_metadata(&p)?;
        let mut inner = Sha256::new();
        if meta.file_type().is_symlink() {
            inner.update(std::fs::read_link(&p)?.to_string_lossy().as_bytes());
        } else {
            let mut f = std::fs::File::open(&p)?;
            let mut buf = vec![0u8; 1 << 20];
            loop {
                let n = f.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                inner.update(&buf[..n]);
            }
        }
        outer.update(rel.as_bytes());
        outer.update([0]);
        outer.update(hex(&inner.finalize()).as_bytes());
        outer.update(b"\n");
    }
    Ok(hex(&outer.finalize()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The cache key for the bundle's tree digest: a sha256 over every file's path, size, mtime,
/// ctime, inode and device. A content change moves the file's ctime, which user space cannot
/// set back (`touch -r` restores the mtime only), so an edit that keeps the size and the mtime
/// still misses the cache. `None` where the platform exposes no ctime: hash every run there.
#[cfg(unix)]
fn bundle_stamp(dir: &Path) -> std::io::Result<Option<String>> {
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::MetadataExt;
    let mut lines = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d)? {
            let entry = entry?;
            let meta = std::fs::symlink_metadata(entry.path())?;
            if meta.is_dir() {
                stack.push(entry.path());
                continue;
            }
            lines.push(format!(
                "{}\0{}|{}.{}|{}.{}|{}|{}",
                entry.path().display(),
                meta.len(),
                meta.mtime(),
                meta.mtime_nsec(),
                meta.ctime(),
                meta.ctime_nsec(),
                meta.ino(),
                meta.dev()
            ));
        }
    }
    lines.sort();
    let mut h = Sha256::new();
    for l in &lines {
        h.update(l.as_bytes());
        h.update(b"\n");
    }
    Ok(Some(hex(&h.finalize())))
}

#[cfg(not(unix))]
fn bundle_stamp(_dir: &Path) -> std::io::Result<Option<String>> {
    Ok(None)
}

/// Check the bundle is the pinned release for this platform. The tree digest is cached in the
/// state dir under [`bundle_stamp`]; any file added, removed or rewritten re-hashes the tree.
fn verify_bundle(cfg: &CodegraphConfig) -> std::result::Result<(), String> {
    let pkg = std::fs::read_to_string(cfg.bundle.join("lib").join("package.json"))
        .map_err(|e| format!("bundle has no readable lib/package.json ({e})"))?;
    let version = serde_json::from_str::<serde_json::Value>(&pkg)
        .ok()
        .and_then(|v| {
            v.get("version")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        })
        .unwrap_or_default();
    if version != PINNED_VERSION {
        return Err(format!(
            "bundle version {version:?} is not the pinned {PINNED_VERSION}"
        ));
    }
    let platform = platform_key();
    let Some((_, pinned)) = PINNED_TREES.iter().find(|(p, _)| *p == platform) else {
        return Err(format!("no pinned codegraph bundle digest for {platform}"));
    };
    let stamp = bundle_stamp(&cfg.bundle).map_err(|e| format!("cannot read the bundle ({e})"))?;
    let cache = cfg.state_dir.join("bundle-verified");
    let cache_line = stamp.map(|stamp| format!("{stamp}|{pinned}"));
    if let Some(line) = &cache_line {
        if std::fs::read_to_string(&cache).ok().as_deref() == Some(line.as_str()) {
            return Ok(());
        }
    }
    let digest =
        bundle_tree_digest(&cfg.bundle).map_err(|e| format!("cannot hash the bundle ({e})"))?;
    if digest != *pinned {
        return Err(format!(
            "bundle tree digest {digest} does not match the pinned {PINNED_VERSION} digest for {platform}"
        ));
    }
    if let Some(line) = cache_line {
        let _ = std::fs::write(&cache, line);
    }
    Ok(())
}

// ── mirror ──────────────────────────────────────────────────────────────────────────────────

/// One file the caller can hand to the mirror: the label-free repo path, the estate digest, and
/// a way to read its redacted text.
pub struct MirrorFile {
    pub raw: String,
    pub digest: String,
}

/// Bring the mirror in line with `files` (switched sources) and `configs` (resolver config
/// files). A source is rewritten only when its digest changed; a config when its text did.
/// Files no longer listed are removed. `read` returns the redacted text, `None` when the file
/// cannot be read or no longer has the digest the caller classified (it is left out of the
/// mirror). Returns the sources left out: they keep estate's pipeline this run.
fn sync_mirror(
    cfg: &CodegraphConfig,
    files: &[MirrorFile],
    configs: &[String],
    read: &(dyn Fn(&str) -> Option<String> + Sync),
) -> std::io::Result<HashSet<String>> {
    let root = cfg.mirror_root();
    std::fs::create_dir_all(&root)?;
    let index_path = cfg.state_dir.join("mirror.json");
    let previous: BTreeMap<String, String> = std::fs::read_to_string(&index_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let mut next: BTreeMap<String, String> = BTreeMap::new();
    let mut not_mirrored = HashSet::new();
    for f in files {
        if !safe_rel(&f.raw) {
            continue;
        }
        let target = root.join(&f.raw);
        if previous.get(&f.raw) == Some(&f.digest) && target.is_file() {
            next.insert(f.raw.clone(), f.digest.clone());
            continue;
        }
        match read(&f.raw) {
            Some(text) => {
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(&target, text)?;
                next.insert(f.raw.clone(), f.digest.clone());
            }
            None => {
                let _ = std::fs::remove_file(&target);
                not_mirrored.insert(f.raw.clone());
            }
        }
    }
    for raw in configs {
        if !safe_rel(raw) {
            continue;
        }
        let target = root.join(raw);
        match read(raw) {
            Some(text) => {
                if std::fs::read_to_string(&target).ok().as_deref() != Some(text.as_str()) {
                    if let Some(parent) = target.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    std::fs::write(&target, &text)?;
                }
                next.insert(raw.clone(), String::from("config"));
            }
            None => {
                let _ = std::fs::remove_file(&target);
            }
        }
    }
    for raw in previous.keys() {
        if !next.contains_key(raw) && safe_rel(raw) {
            let _ = std::fs::remove_file(root.join(raw));
        }
    }
    std::fs::write(
        &index_path,
        serde_json::to_string(&next).unwrap_or_else(|_| "{}".into()),
    )?;
    Ok(not_mirrored)
}

/// A repo-relative path that stays inside the mirror and never touches codegraph's own dir.
fn safe_rel(raw: &str) -> bool {
    let p = Path::new(raw);
    !raw.is_empty()
        && p.is_relative()
        && p.components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
        && !raw.starts_with(".codegraph/")
}

// ── run ─────────────────────────────────────────────────────────────────────────────────────

/// Run codegraph on the mirror: `init` the first time, `sync` after. A clean environment (no
/// inherited variables, a scratch home, telemetry and update checks off) and a wall-clock limit.
fn run_codegraph(cfg: &CodegraphConfig) -> std::result::Result<(), String> {
    let node = if cfg!(windows) {
        cfg.bundle.join("node.exe")
    } else {
        cfg.bundle.join("node")
    };
    let js = cfg
        .bundle
        .join("lib")
        .join("dist")
        .join("bin")
        .join("codegraph.js");
    let home = cfg.state_dir.join("home");
    for sub in ["", ".config", ".cache", ".local/share", "tmp"] {
        std::fs::create_dir_all(home.join(sub)).map_err(|e| format!("scratch home: {e}"))?;
    }
    let mirror = cfg.mirror_root();
    let verb = if cfg.db_path().is_file() {
        "sync"
    } else {
        "init"
    };
    let mut cmd = std::process::Command::new(&node);
    cmd.arg("--liftoff-only")
        .arg("--disable-warning=ExperimentalWarning")
        .arg("--max-semi-space-size=16")
        .arg(&js)
        .arg(verb);
    if verb == "init" {
        cmd.arg("-y");
    } else {
        cmd.arg("-q");
    }
    cmd.arg(&mirror)
        .current_dir(&mirror)
        .env_clear()
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("TMPDIR", home.join("tmp"))
        .env("TEMP", home.join("tmp"))
        .env("TMP", home.join("tmp"))
        .env("CODEGRAPH_TELEMETRY", "0")
        .env("DO_NOT_TRACK", "1")
        .env("CODEGRAPH_NO_UPDATE_CHECK", "1")
        .env("CI", "1")
        // The mirror sits under the user's work tree by default (`.wicked-estate/`): codegraph's
        // `git` calls must not find the user's repo above it, and `init` must never offer to
        // install git hooks there.
        .env("GIT_CEILING_DIRECTORIES", &cfg.state_dir)
        .env("CODEGRAPH_FORCE_WATCH", "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    if let Some(path) = std::env::var_os("SystemRoot") {
        // Windows needs SystemRoot for its own DLL loading; it is not a secret.
        cmd.env("SystemRoot", path);
    }
    // Its own process group, so a timeout takes codegraph's `git` children down with it.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("cannot start codegraph ({e})"))?;
    let stderr = child.stderr.take();
    let tail = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(mut e) = stderr {
            let _ = e.read_to_string(&mut s);
        }
        s
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() >= cfg.timeout => {
                #[cfg(unix)]
                let _ = std::process::Command::new("kill")
                    .args(["-KILL", "--", &format!("-{}", child.id())])
                    .status();
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "codegraph {verb} timed out after {}s",
                    cfg.timeout.as_secs()
                ));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(format!("codegraph {verb}: {e}")),
        }
    };
    let err = tail.join().unwrap_or_default();
    if !status.success() {
        let last = err
            .lines()
            .last()
            .unwrap_or("")
            .chars()
            .take(200)
            .collect::<String>();
        return Err(format!("codegraph {verb} exited with {status}: {last}"));
    }
    Ok(())
}

// ── codegraph database ──────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub(crate) struct CgNode {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub qualified_name: String,
    pub file: String,
    pub start_line: u32,
    pub end_line: u32,
    pub start_col: u32,
    pub end_col: u32,
    pub signature: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct CgEdge {
    pub source: String,
    pub target: String,
    pub kind: String,
    pub line: Option<u32>,
    pub col: Option<u32>,
    pub confidence: Option<f64>,
    pub resolved_by: Option<String>,
    pub ref_name: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct CgUnresolved {
    pub from: String,
    pub name: String,
    pub kind: String,
    pub line: u32,
    pub col: u32,
    pub file: String,
}

/// What codegraph's database says, read once per run.
#[derive(Debug, Default)]
pub(crate) struct Snapshot {
    /// path → `errors` JSON (`None` when the column is NULL or `[]`).
    pub files: HashMap<String, Option<String>>,
    pub nodes: HashMap<String, CgNode>,
    pub edges: Vec<CgEdge>,
    pub unresolved: Vec<CgUnresolved>,
}

impl Snapshot {
    pub(crate) fn read(db: &Path) -> std::result::Result<Snapshot, String> {
        use rusqlite::{Connection, OpenFlags};
        let conn = Connection::open_with_flags(
            db,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|e| format!("cannot open the codegraph database ({e})"))?;
        Snapshot::from_conn(&conn).map_err(|e| format!("cannot read the codegraph database ({e})"))
    }

    pub(crate) fn from_conn(conn: &rusqlite::Connection) -> rusqlite::Result<Snapshot> {
        let mut snap = Snapshot::default();
        let mut st = conn.prepare("SELECT path, errors FROM files")?;
        for row in st.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
        })? {
            let (path, errors) = row?;
            let errors = errors.filter(|e| {
                serde_json::from_str::<serde_json::Value>(e)
                    .map(|v| v.as_array().is_none_or(|a| !a.is_empty()))
                    .unwrap_or(true)
            });
            snap.files.insert(path, errors);
        }
        let mut st = conn.prepare(
            "SELECT id, kind, name, qualified_name, file_path, start_line, end_line, \
             start_column, end_column, signature FROM nodes",
        )?;
        for row in st.query_map([], |r| {
            Ok(CgNode {
                id: r.get(0)?,
                kind: r.get(1)?,
                name: r.get(2)?,
                qualified_name: r.get(3)?,
                file: r.get(4)?,
                start_line: r.get::<_, i64>(5)?.max(0) as u32,
                end_line: r.get::<_, i64>(6)?.max(0) as u32,
                start_col: r.get::<_, i64>(7)?.max(0) as u32,
                end_col: r.get::<_, i64>(8)?.max(0) as u32,
                signature: r.get(9)?,
            })
        })? {
            let n = row?;
            snap.nodes.insert(n.id.clone(), n);
        }
        let mut st = conn.prepare("SELECT source, target, kind, metadata, line, col FROM edges")?;
        for row in st.query_map([], |r| {
            let meta: Option<String> = r.get(3)?;
            let meta = meta
                .and_then(|m| serde_json::from_str::<serde_json::Value>(&m).ok())
                .unwrap_or(serde_json::Value::Null);
            Ok(CgEdge {
                source: r.get(0)?,
                target: r.get(1)?,
                kind: r.get(2)?,
                line: r.get::<_, Option<i64>>(4)?.map(|v| v.max(0) as u32),
                col: r.get::<_, Option<i64>>(5)?.map(|v| v.max(0) as u32),
                confidence: meta.get("confidence").and_then(|v| v.as_f64()),
                resolved_by: meta
                    .get("resolvedBy")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                ref_name: meta
                    .get("refName")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
            })
        })? {
            snap.edges.push(row?);
        }
        let mut st = conn.prepare(
            "SELECT from_node_id, reference_name, reference_kind, line, col, file_path \
             FROM unresolved_refs",
        )?;
        for row in st.query_map([], |r| {
            Ok(CgUnresolved {
                from: r.get(0)?,
                name: r.get(1)?,
                kind: r.get(2)?,
                line: r.get::<_, i64>(3)?.max(0) as u32,
                col: r.get::<_, i64>(4)?.max(0) as u32,
                file: r.get(5)?,
            })
        })? {
            snap.unresolved.push(row?);
        }
        Ok(snap)
    }

    /// Per-file fingerprint of everything codegraph says about the file's outgoing facts:
    /// its error state, the edges sourced in it and its unresolved rows. A target is named by
    /// file, qualified name, kind and its place in source order among the definitions sharing
    /// those (overloads, estate#652), never by line, so an edit above a target does not move it.
    fn fingerprints(&self) -> BTreeMap<String, String> {
        let mut twins: HashMap<(&str, &str, &str), Vec<&CgNode>> = HashMap::new();
        for n in self.nodes.values() {
            twins
                .entry((n.file.as_str(), n.qualified_name.as_str(), n.kind.as_str()))
                .or_default()
                .push(n);
        }
        let mut ordinal: HashMap<&str, usize> = HashMap::new();
        for group in twins.values_mut() {
            group.sort_by(|a, b| {
                (a.start_line, a.start_col, &a.id).cmp(&(b.start_line, b.start_col, &b.id))
            });
            for (i, n) in group.iter().enumerate() {
                ordinal.insert(n.id.as_str(), i);
            }
        }
        let mut rows: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (path, errors) in &self.files {
            rows.entry(path.clone())
                .or_default()
                .push(format!("E|{}", errors.as_deref().unwrap_or("")));
        }
        for e in &self.edges {
            let (Some(s), Some(t)) = (self.nodes.get(&e.source), self.nodes.get(&e.target)) else {
                continue;
            };
            rows.entry(s.file.clone()).or_default().push(format!(
                "R|{}|{}|{}|{:?}|{:?}|{}|{}|{}|{}|{:?}|{:?}",
                s.qualified_name,
                s.kind,
                e.kind,
                e.line,
                e.col,
                t.file,
                t.qualified_name,
                t.kind,
                ordinal.get(t.id.as_str()).copied().unwrap_or(0),
                e.confidence.map(|c| (c * 1000.0).round() as i64),
                e.resolved_by,
            ));
        }
        for u in &self.unresolved {
            rows.entry(u.file.clone())
                .or_default()
                .push(format!("U|{}|{}|{}|{}", u.name, u.kind, u.line, u.col));
        }
        rows.into_iter()
            .map(|(path, mut lines)| {
                lines.sort();
                let digest = xxhash_rust::xxh3::xxh3_128(lines.join("\n").as_bytes());
                (path, format!("{FINGERPRINT_VERSION}:{digest:032x}"))
            })
            .collect()
    }
}

// ── verdicts ────────────────────────────────────────────────────────────────────────────────

/// Whether a switched file takes codegraph's facts or keeps estate's own pipeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Ok,
    Skipped(String),
}

/// The error code codegraph recorded for a file (`size_exceeded`, `parse_error`, ...), or
/// `errors` when the JSON carries none.
fn error_reason(errors: &str) -> String {
    serde_json::from_str::<serde_json::Value>(errors)
        .ok()
        .and_then(|v| {
            v.as_array()?
                .iter()
                .find_map(|e| e.get("code").and_then(|c| c.as_str()).map(str::to_string))
        })
        .unwrap_or_else(|| "errors".to_string())
}

fn file_verdict(snap: &Snapshot, raw: &str) -> Verdict {
    match snap.files.get(raw) {
        None => Verdict::Skipped("absent".into()),
        Some(Some(errors)) => Verdict::Skipped(error_reason(errors)),
        Some(None) => Verdict::Ok,
    }
}

// estate#595: the recorded-SQL hook is for test builds. An optimized build with the feature (a
// source install with `--all-features`, a stray `--features`) would take codegraph's facts from
// whatever SQL the environment names, so it does not compile.
#[cfg(all(feature = "codegraph-fixture", not(debug_assertions)))]
compile_error!(
    "the codegraph-fixture feature is for test builds only (estate#595): it lets recorded SQL \
     stand in for codegraph, so a build without debug assertions refuses it"
);

#[cfg(any(test, feature = "codegraph-fixture"))]
thread_local! {
    /// SQL that builds the codegraph database a test run reads instead of running codegraph;
    /// `"FAIL"` makes the run fail.
    pub(crate) static TEST_DATABASE_SQL: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
type MirrorHook = Box<dyn FnMut(&str)>;

#[cfg(test)]
thread_local! {
    /// Called with `"before-mirror"` and `"after-mirror"` around a recorded run's mirror sync,
    /// so a test can change a file the way a save during `watch` does (estate#657).
    pub(crate) static TEST_MIRROR_HOOK: std::cell::RefCell<Option<MirrorHook>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn mirror_hook(at: &str) {
    TEST_MIRROR_HOOK.with(|h| {
        if let Some(hook) = h.borrow_mut().as_mut() {
            hook(at);
        }
    });
}

/// A test build (`--features codegraph-fixture`, never a release) reads the codegraph database
/// from the recorded SQL this names instead of running codegraph, so consumers' CI can write a
/// `--codegraph` store through the real `index` route (estate#595).
#[cfg(feature = "codegraph-fixture")]
pub const RECORDED_SQL_ENV: &str = "WICKED_ESTATE_CODEGRAPH_RECORDED";

/// The recorded SQL standing in for this run: a test's, else (feature builds) the file
/// [`RECORDED_SQL_ENV`] names.
#[cfg(any(test, feature = "codegraph-fixture"))]
fn recorded_sql() -> std::result::Result<Option<String>, String> {
    if let Some(sql) = TEST_DATABASE_SQL.with(|t| t.borrow().clone()) {
        return Ok(Some(sql));
    }
    #[cfg(feature = "codegraph-fixture")]
    if let Some(path) = std::env::var_os(RECORDED_SQL_ENV) {
        return std::fs::read_to_string(&path)
            .map(Some)
            .map_err(|e| format!("{RECORDED_SQL_ENV}={}: {e}", Path::new(&path).display()));
    }
    Ok(None)
}

#[cfg(test)]
thread_local! {
    /// The last run's `not imported` count on this thread, for tests.
    pub(crate) static LAST_DROPPED: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

// ── prepare ─────────────────────────────────────────────────────────────────────────────────

/// The run's codegraph state, from [`prepare`] to the stored fingerprints.
pub struct Prepared {
    /// `<label>/` under a repo label, else empty: estate paths are `prefix + raw`.
    prefix: String,
    snap: Snapshot,
    /// Estate path → verdict, for every switched file in the work set.
    verdicts: HashMap<String, Verdict>,
    fingerprints: BTreeMap<String, String>,
    /// Codegraph edges a ref bound this run (by index into `snap.edges`).
    consumed: Mutex<HashSet<usize>>,
    /// Per-file facts the merge step dropped, reported once per run.
    pub dropped_edges: Mutex<usize>,
    /// Facts not imported for refs that went on to the fall-through, by site, until it settles
    /// them ([`Prepared::settle_dropped`]).
    pending_dropped: Mutex<HashMap<DroppedKey, usize>>,
}

/// Inputs from the caller for [`prepare`].
pub struct PrepareInput<'a> {
    /// The indexed root. The state dir may sit under it only below a directory both walks always
    /// skip (the default `.wicked-estate/graph.db.codegraph`); elsewhere the mirror's copies
    /// would be indexed as sources.
    pub root: &'a Path,
    pub prefix: &'a str,
    /// Every switched file in this run's work set.
    pub files: Vec<MirrorFile>,
    /// Label-free paths of resolver config files under the root.
    pub configs: Vec<String>,
    /// Label-free path → redacted text.
    pub read: &'a (dyn Fn(&str) -> Option<String> + Sync),
    /// Estate paths of files whose digest is unchanged this run.
    pub unchanged: Vec<String>,
    /// The fingerprints the last run recorded ([`FINGERPRINTS_META`]).
    pub stored: BTreeMap<String, String>,
}

/// Refuse a state dir the walker would index: under `root` with no [`crate::SKIPPED_ENTRY_NAMES`]
/// directory on the way. Those names are dropped by `filter_entry` in both walks, whatever the
/// ignore files say; a plain dot directory is not enough (an `.ignore` whitelist re-opens it).
fn state_dir_outside_sources(state_dir: &Path, root: &Path) -> std::result::Result<(), String> {
    let (Ok(state), Ok(root)) = (dunce::canonicalize(state_dir), dunce::canonicalize(root)) else {
        return Ok(());
    };
    let Ok(rel) = state.strip_prefix(&root) else {
        return Ok(());
    };
    let skipped = rel
        .components()
        .any(|c| crate::SKIPPED_ENTRY_NAMES.contains(&c.as_os_str().to_string_lossy().as_ref()));
    if skipped {
        Ok(())
    } else {
        Err(format!(
            "the codegraph state dir {} is inside the indexed root, where its mirror would be indexed; keep the graph file outside the repo or under .wicked-estate/",
            rel.display()
        ))
    }
}

/// Refuse a symlink on the state dir's path that the checkout can carry: one whose own directory
/// lies inside the indexed root. The default state dir is `<root>/.wicked-estate/graph.db.codegraph`,
/// so a linked `.wicked-estate` would take every state write out of the state dir. Locations are
/// compared canonically, so another spelling of the root or of the state dir (a symlinked alias
/// of the repo) is checked the same; links outside the root (`/tmp` on macOS) are the host's.
fn no_symlink_on_state_path(state_dir: &Path, root: &Path) -> std::result::Result<(), String> {
    let Ok(root) = dunce::canonicalize(root) else {
        return Ok(());
    };
    let mut path = PathBuf::new();
    for c in state_dir.components() {
        path.push(c);
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            break; // the rest of the path does not exist yet
        };
        if !meta.file_type().is_symlink() {
            continue;
        }
        let in_checkout = path
            .parent()
            .and_then(|p| dunce::canonicalize(p).ok())
            .is_some_and(|p| p.starts_with(&root));
        if in_checkout {
            return Err(format!(
                "the codegraph state dir's path holds a symlink at {}; refusing to write through it",
                path.display()
            ));
        }
    }
    Ok(())
}

/// Refuse a symlink anywhere inside the state dir. estate writes only regular files and
/// directories there (and codegraph's own runs leave none), so a link was planted, for example a
/// tracked `tree/src` that would take the mirror's writes into the repo's own sources. A
/// directory the check cannot list refuses too: what it hides could be a link.
fn no_symlink_in_state_dir(state_dir: &Path) -> std::result::Result<(), String> {
    let unchecked = |path: &Path, e: std::io::Error| {
        format!(
            "the codegraph state dir cannot be checked for symlinks at {}: {e}",
            path.display()
        )
    };
    let mut stack = vec![state_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).map_err(|e| unchecked(&dir, e))? {
            let entry = entry.map_err(|e| unchecked(&dir, e))?;
            // `DirEntry::file_type` does not follow a symlink.
            let kind = entry.file_type().map_err(|e| unchecked(&entry.path(), e))?;
            if kind.is_symlink() {
                return Err(format!(
                    "the codegraph state dir holds a symlink at {}; refusing to write through it",
                    entry.path().display()
                ));
            }
            if kind.is_dir() {
                stack.push(entry.path());
            }
        }
    }
    Ok(())
}

/// Run codegraph and decide the per-file verdicts. Returns the prepared state and the unchanged
/// files to re-extract (their codegraph facts or verdict changed since the last run), or the
/// reason codegraph cannot be used this run.
pub fn prepare(
    cfg: &CodegraphConfig,
    input: PrepareInput<'_>,
) -> std::result::Result<(Prepared, Vec<String>), String> {
    // Absolute paths: codegraph runs with the mirror as its working directory, so a relative
    // bundle or mirror path would resolve against the wrong directory.
    let absolute = |p: &Path| std::path::absolute(p).map_err(|e| format!("{}: {e}", p.display()));
    let cfg = &CodegraphConfig {
        bundle: absolute(&cfg.bundle)?,
        state_dir: absolute(&cfg.state_dir)?,
        ..cfg.clone()
    };
    // Nothing is created or written before the path is known to hold no symlink (round-1 F10).
    no_symlink_on_state_path(&cfg.state_dir, input.root)?;
    std::fs::create_dir_all(&cfg.state_dir).map_err(|e| format!("state dir: {e}"))?;
    state_dir_outside_sources(&cfg.state_dir, input.root)?;
    no_symlink_in_state_dir(&cfg.state_dir)?;
    // The mirror and the scratch home are never one `git add -A` away from a commit.
    std::fs::write(cfg.state_dir.join(".gitignore"), "*\n")
        .map_err(|e| format!("state dir: {e}"))?;
    #[cfg(any(test, feature = "codegraph-fixture"))]
    if let Some(sql) = recorded_sql()? {
        // Tests stand a recorded codegraph database (real bundle output, see
        // tests/fixtures/codegraph) in for the run; the mirror is still written. The marker is
        // what scripts/smoke-binary.py looks for in shipped binaries: it must never be in one.
        eprintln!(
            "CODEGRAPH-FIXTURE: codegraph's facts come from recorded SQL, not a codegraph run \
             (a test build)"
        );
        #[cfg(test)]
        mirror_hook("before-mirror");
        let not_mirrored = sync_mirror(cfg, &input.files, &input.configs, input.read)
            .map_err(|e| format!("mirror: {e}"))?;
        #[cfg(test)]
        mirror_hook("after-mirror");
        if sql == "FAIL" {
            return Err("codegraph sync exited with exit status: 1: (test)".into());
        }
        let conn = rusqlite::Connection::open_in_memory().map_err(|e| e.to_string())?;
        conn.execute_batch(&sql).map_err(|e| e.to_string())?;
        let snap = Snapshot::from_conn(&conn).map_err(|e| e.to_string())?;
        return Ok(Prepared::new(
            input.prefix,
            snap,
            &input.files,
            &not_mirrored,
            &input.unchanged,
            &input.stored,
        ));
    }
    verify_bundle(cfg)?;
    let not_mirrored = sync_mirror(cfg, &input.files, &input.configs, input.read)
        .map_err(|e| format!("mirror: {e}"))?;
    run_codegraph(cfg)?;
    let snap = Snapshot::read(&cfg.db_path())?;
    Ok(Prepared::new(
        input.prefix,
        snap,
        &input.files,
        &not_mirrored,
        &input.unchanged,
        &input.stored,
    ))
}

/// Whether this run's fingerprint for an unchanged file matches the stored one. A fallback made
/// at mapping time (`no-defs`, `ambiguous-def`) is decided again on every run from the same
/// facts, so `ok` with the same facts matches it; anything else must be equal (#659 round 1).
fn same_as_stored(fp: &str, stored: Option<&String>) -> bool {
    let Some(stored) = stored else {
        return false;
    };
    if stored == fp {
        return true;
    }
    let mapping_fallback = ["skipped:no-defs|", "skipped:ambiguous-def|"]
        .iter()
        .find_map(|p| stored.strip_prefix(p));
    matches!((mapping_fallback, fp.strip_prefix("ok|")), (Some(a), Some(b)) if a == b)
}

impl Prepared {
    pub(crate) fn new(
        prefix: &str,
        snap: Snapshot,
        files: &[MirrorFile],
        not_mirrored: &HashSet<String>,
        unchanged: &[String],
        stored: &BTreeMap<String, String>,
    ) -> (Prepared, Vec<String>) {
        let mut verdicts = HashMap::new();
        for f in files {
            let verdict = if not_mirrored.contains(&f.raw) {
                Verdict::Skipped("not-mirrored".into())
            } else {
                file_verdict(&snap, &f.raw)
            };
            verdicts.insert(format!("{prefix}{}", f.raw), verdict);
        }
        let current = snap.fingerprints();
        let mut fingerprints = BTreeMap::new();
        for (path, verdict) in &verdicts {
            let raw = &path[prefix.len()..];
            let fp = format!(
                "{}|{}",
                match verdict {
                    Verdict::Ok => "ok".to_string(),
                    Verdict::Skipped(r) => format!("skipped:{r}"),
                },
                current.get(raw).map(String::as_str).unwrap_or("-")
            );
            fingerprints.insert(path.clone(), fp);
        }
        // An unchanged file is re-extracted when its codegraph facts or verdict moved, and when
        // no earlier run recorded it (codegraph was just switched on for it).
        let forced = unchanged
            .iter()
            .filter(|p| {
                fingerprints
                    .get(*p)
                    .is_some_and(|fp| !same_as_stored(fp, stored.get(*p)))
            })
            .cloned()
            .collect();
        (
            Prepared {
                prefix: prefix.to_string(),
                snap,
                verdicts,
                fingerprints,
                consumed: Mutex::new(HashSet::new()),
                dropped_edges: Mutex::new(0),
                pending_dropped: Mutex::new(HashMap::new()),
            },
            forced,
        )
    }

    /// The verdict of an estate path, `None` for a file codegraph does not cover.
    pub fn verdict(&self, path: &str) -> Option<&Verdict> {
        self.verdicts.get(path)
    }

    /// Hand a file codegraph answered back to estate's pipeline for this run (its bytes changed
    /// after the mirror read them, estate#657). Its fingerprint records the fallback, so the next
    /// run re-extracts it. Returns whether the file was codegraph's.
    pub fn fall_back(&mut self, path: &str, reason: &str) -> bool {
        let Some(verdict) = self.verdicts.get_mut(path) else {
            return false;
        };
        if !matches!(verdict, Verdict::Ok) {
            return false;
        }
        *verdict = Verdict::Skipped(reason.to_string());
        if let Some(fp) = self.fingerprints.get_mut(path) {
            let facts = fp
                .split_once('|')
                .map_or("-", |(_, facts)| facts)
                .to_string();
            *fp = format!("skipped:{reason}|{facts}");
        }
        true
    }

    /// This run's fingerprints for [`FINGERPRINTS_META`]. Store them only after the run's
    /// writes committed: a failed run must compare against the last good one.
    pub fn fingerprints_json(&self) -> String {
        serde_json::to_string(&self.fingerprints).unwrap_or_else(|_| "{}".into())
    }

    /// One `CODEGRAPH-SKIPPED` line per switched file that keeps estate's pipeline.
    pub fn skipped_lines(&self) -> Vec<String> {
        let mut lines: Vec<String> = self
            .verdicts
            .iter()
            .filter_map(|(p, v)| match v {
                Verdict::Skipped(r) => Some(format!("CODEGRAPH-SKIPPED: {p} {r}")),
                Verdict::Ok => None,
            })
            .collect();
        lines.sort();
        lines
    }
}

// ── merge ───────────────────────────────────────────────────────────────────────────────────

/// Edge kinds codegraph is authoritative for in a switched file. Other kinds (rules, value flow,
/// framework edges) keep estate's own resolvers.
fn codegraph_owned(kind: &EdgeKind) -> bool {
    matches!(
        kind,
        EdgeKind::Calls
            | EdgeKind::Imports
            | EdgeKind::References
            | EdgeKind::Instantiates
            | EdgeKind::Implements
            | EdgeKind::Extends
            | EdgeKind::Overrides
            | EdgeKind::HasType
            | EdgeKind::Returns
    )
}

fn map_edge_kind(kind: &str) -> Option<EdgeKind> {
    Some(match kind {
        "calls" => EdgeKind::Calls,
        "imports" => EdgeKind::Imports,
        "references" => EdgeKind::References,
        "instantiates" => EdgeKind::Instantiates,
        "implements" => EdgeKind::Implements,
        "extends" => EdgeKind::Extends,
        "overrides" => EdgeKind::Overrides,
        "returns" => EdgeKind::Returns,
        "type_of" => EdgeKind::HasType,
        "decorates" | "navigates" | "exports" => EdgeKind::Other(kind.to_string()),
        // `contains` is structural: estate's own extraction owns it.
        _ => return None,
    })
}

/// Coarse kind class for matching a codegraph definition to an estate node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum KindClass {
    Callable,
    Type,
    Value,
    File,
}

fn cg_class(kind: &str) -> Option<KindClass> {
    Some(match kind {
        "function" | "method" => KindClass::Callable,
        "class" | "struct" | "interface" | "trait" | "protocol" | "enum" | "type_alias"
        | "namespace" | "module" | "union" => KindClass::Type,
        "property" | "field" | "variable" | "constant" | "enum_member" => KindClass::Value,
        "file" => KindClass::File,
        // parameter / import / export / component / route: estate's own nodes cover them.
        _ => return None,
    })
}

fn estate_class(kind: &NodeKind) -> Option<KindClass> {
    Some(match kind {
        NodeKind::Function | NodeKind::Method | NodeKind::Constructor => KindClass::Callable,
        NodeKind::Class
        | NodeKind::Struct
        | NodeKind::Enum
        | NodeKind::Interface
        | NodeKind::Trait
        | NodeKind::TypeAlias
        | NodeKind::Namespace
        | NodeKind::Module => KindClass::Type,
        NodeKind::Field | NodeKind::Constant | NodeKind::Variable => KindClass::Value,
        NodeKind::File => KindClass::File,
        _ => return None,
    })
}

fn map_node_kind(kind: &str) -> Option<NodeKind> {
    Some(match kind {
        "function" => NodeKind::Function,
        "method" => NodeKind::Method,
        "class" => NodeKind::Class,
        "struct" | "union" => NodeKind::Struct,
        "interface" | "protocol" => NodeKind::Interface,
        "trait" => NodeKind::Trait,
        "enum" => NodeKind::Enum,
        "type_alias" => NodeKind::TypeAlias,
        "namespace" => NodeKind::Namespace,
        "module" => NodeKind::Module,
        "property" | "field" => NodeKind::Field,
        "variable" => NodeKind::Variable,
        "constant" | "enum_member" => NodeKind::Constant,
        _ => return None,
    })
}

/// The name a ref was written with, for site matching: estate's routing prefixes removed and
/// the last member or path segment kept (`this.repo.save` → `save`, `@lib/util` → `util`). Both
/// sides of a match pass through it, so it only has to be consistent.
fn name_tail(raw: &str) -> String {
    let raw = raw
        .strip_prefix(wicked_estate_core::refs::LOCAL_BINDING_PREFIX)
        .map(|r| r.split(':').next().unwrap_or(r))
        .or_else(|| {
            raw.strip_prefix(wicked_estate_core::refs::IMPORT_ALIAS_PREFIX)
                .map(|r| r.split(':').next().unwrap_or(r))
        })
        .unwrap_or(raw);
    // An import spec keeps its quotes in estate (`'./util'`, `"@lib/util"`, `<stdio.h>`) and
    // loses them in codegraph's refName.
    let raw = raw.trim_matches(|c: char| matches!(c, '\'' | '"' | '`' | '<' | '>'));
    let raw = raw.trim_end_matches("()");
    let tail = raw
        .rsplit(['.', ':', '\\', '>', '/'])
        .find(|s| !s.is_empty())
        .unwrap_or(raw);
    tail.trim_end_matches("()").to_string()
}

/// A file's text with its line starts, to turn codegraph's positions into byte offsets.
struct SourceLines {
    text: String,
    starts: Vec<usize>,
}

impl SourceLines {
    fn new(text: String) -> Self {
        let mut starts = vec![0];
        starts.extend(text.match_indices('\n').map(|(i, _)| i + 1));
        SourceLines { text, starts }
    }

    /// The byte offset of codegraph's (1-based line, 0-based column). Codegraph parses with
    /// web-tree-sitter (its bundle's package.json pins `web-tree-sitter` ^0.25.3), which reads
    /// a JS string as UTF-16, so a column counts UTF-16 code units; on ASCII text that is the
    /// byte column. A column past the line's end stops at the end of the line (before `\r\n`).
    /// `None` for a line the text does not have.
    fn byte_at(&self, line: u32, col: u32) -> Option<usize> {
        let start = *self.starts.get((line as usize).checked_sub(1)?)?;
        let rest = &self.text[start..];
        let line_text = rest.split('\n').next().unwrap_or(rest);
        let line_text = line_text.strip_suffix('\r').unwrap_or(line_text);
        let mut units = 0u32;
        for (i, c) in line_text.char_indices() {
            if units >= col {
                return Some(start + i);
            }
            units += c.len_utf16() as u32;
        }
        Some(start + line_text.len())
    }

    /// Codegraph's (1-based line, UTF-16 column) as a byte column in that line, estate's unit.
    fn byte_col(&self, line: u32, col: u32) -> Option<u32> {
        let start = *self.starts.get((line as usize).checked_sub(1)?)?;
        Some((self.byte_at(line, col)? - start) as u32)
    }
}

/// Codegraph's (1-based line, UTF-16 column) in `path` as estate's byte column, from the file's
/// stored text (estate#653). The column as given when the text is unavailable: on ASCII text
/// the two units agree.
fn byte_col(
    sources: &mut HashMap<String, Option<SourceLines>>,
    text: &dyn Fn(&str) -> Option<String>,
    path: &str,
    line: u32,
    col: u32,
) -> u32 {
    sources
        .entry(path.to_string())
        .or_insert_with(|| text(path).map(SourceLines::new))
        .as_ref()
        .and_then(|s| s.byte_col(line, col))
        .unwrap_or(col)
}

/// Codegraph's columns as byte columns for [`Prepared::resolve`], holding one file's text at a
/// time (the callers visit files in order), so converting every site of a large run never holds
/// the whole source population in memory (estate#653, #659 round 1).
struct ByteCols<'a> {
    text: &'a dyn Fn(&str) -> Option<String>,
    file: Option<(String, Option<SourceLines>)>,
}

impl<'a> ByteCols<'a> {
    fn new(text: &'a dyn Fn(&str) -> Option<String>) -> Self {
        ByteCols { text, file: None }
    }

    fn source(&mut self, path: &str) -> Option<&SourceLines> {
        if self.file.as_ref().is_none_or(|(p, _)| p != path) {
            self.file = Some((path.to_string(), (self.text)(path).map(SourceLines::new)));
        }
        self.file.as_ref().and_then(|(_, src)| src.as_ref())
    }

    /// Codegraph's (1-based line, UTF-16 column) in `path` as a byte column; the column as given
    /// when the text is unavailable (on ASCII text the two agree).
    fn col(&mut self, path: &str, line: u32, col: u32) -> u32 {
        self.source(path)
            .and_then(|src| src.byte_col(line, col))
            .unwrap_or(col)
    }
}

/// Codegraph id → estate id for the definitions of the switched `Ok` files, plus the estate
/// nodes minted for codegraph definitions estate's extraction lacks.
#[derive(Default)]
pub(crate) struct IdMap {
    pub ids: HashMap<String, SymbolId>,
    pub minted: Vec<Node>,
    pub minted_edges: Vec<Edge>,
    /// Estate paths that keep estate's pipeline after all, with the reason: `ambiguous-def`
    /// (a definition matched more than one node) or `no-defs` (codegraph found no definition
    /// where estate found some).
    pub ambiguous: BTreeMap<String, &'static str>,
}

impl Prepared {
    /// Every node [`Self::id_map`] will mint in `mint_in`, before the mapping runs: the mapping
    /// itself on the files' own nodes, so the prediction and the minting cannot disagree (#668
    /// round 1). The homonym pass reads it (estate#660). A definition's matches are within its
    /// own file, so the files' nodes are enough; the dropped-edge count this dry run adds is put
    /// back.
    pub(crate) fn minted_names(
        &self,
        nodes: &[&Node],
        mint_in: &HashSet<String>,
        text: &dyn Fn(&str) -> Option<String>,
        unavailable: &HashSet<SymbolId>,
    ) -> Vec<Node> {
        let drops = *self.dropped_edges.lock().unwrap_or_else(|e| e.into_inner());
        let ids = self.id_map(nodes, mint_in, text, unavailable);
        *self.dropped_edges.lock().unwrap_or_else(|e| e.into_inner()) = drops;
        ids.minted
    }

    /// Map codegraph definitions onto estate nodes. `nodes` is the post-write population (the
    /// resolution index); `mint_in` names the files extracted this run, the only ones whose
    /// unmatched definitions get new nodes (an unchanged file's were minted when it changed).
    /// `text` returns a file's stored source (estate path), from which a minted node's byte span
    /// is computed, so `symbol_source` returns its body (estate#590).
    pub(crate) fn id_map(
        &self,
        nodes: &[&Node],
        mint_in: &HashSet<String>,
        text: &dyn Fn(&str) -> Option<String>,
        unavailable: &HashSet<SymbolId>,
    ) -> IdMap {
        let mut map = IdMap::default();
        let mut sources: HashMap<String, Option<SourceLines>> = HashMap::new();
        // Estate candidates per (file, name, class).
        let mut estate: HashMap<(&str, &str, KindClass), Vec<&Node>> = HashMap::new();
        let mut files_lang: HashMap<&str, &Language> = HashMap::new();
        // Claims can outlive a removed node; never give its ID to a new definition.
        let mut taken: HashSet<&SymbolId> = unavailable.iter().collect();
        for n in nodes {
            if !matches!(self.verdicts.get(&n.location.file), Some(Verdict::Ok)) {
                continue;
            }
            taken.insert(&n.symbol);
            if n.kind == NodeKind::File {
                files_lang.insert(n.location.file.as_str(), &n.language);
            }
            if let Some(class) = estate_class(&n.kind) {
                estate
                    .entry((n.location.file.as_str(), n.name.as_str(), class))
                    .or_default()
                    .push(n);
            }
        }
        // Codegraph definitions per (file, name, class), with their containing definition.
        let mut parent: HashMap<&str, &str> = HashMap::new();
        for e in &self.snap.edges {
            if e.kind == "contains" {
                parent.insert(e.target.as_str(), e.source.as_str());
            }
        }
        let mut cg: HashMap<(String, &str, KindClass), Vec<&CgNode>> = HashMap::new();
        for n in self.snap.nodes.values() {
            let path = format!("{}{}", self.prefix, n.file);
            if !matches!(self.verdicts.get(&path), Some(Verdict::Ok)) {
                continue;
            }
            if let Some(class) = cg_class(&n.kind) {
                cg.entry((path, n.name.as_str(), class))
                    .or_default()
                    .push(n);
            }
        }
        // Source order within each group: `snap.nodes` is a HashMap, and the first of two
        // same-line twins takes estate's node or the bare minted id (round-1 F5).
        for defs in cg.values_mut() {
            defs.sort_by(|a, b| {
                (a.start_line, a.start_col, a.end_line, a.end_col, &a.id).cmp(&(
                    b.start_line,
                    b.start_col,
                    b.end_line,
                    b.end_col,
                    &b.id,
                ))
            });
        }
        // A file codegraph read without one definition, where estate's extraction has some, is
        // a silent miss (a grammar gap, a truncated parse): estate keeps it.
        let mut estate_defs: HashMap<&str, usize> = HashMap::new();
        for ((file, _, class), nodes) in &estate {
            if *class != KindClass::File {
                *estate_defs.entry(file).or_default() += nodes.len();
            }
        }
        let mut cg_defs: HashMap<&str, usize> = HashMap::new();
        for ((file, _, class), nodes) in &cg {
            if *class != KindClass::File {
                *cg_defs.entry(file.as_str()).or_default() += nodes.len();
            }
        }
        for (file, n) in &estate_defs {
            if *n > 0 && cg_defs.get(file).copied().unwrap_or(0) == 0 {
                map.ambiguous.insert((*file).to_string(), "no-defs");
            }
        }
        let owner_of = |n: &CgNode| -> Option<String> {
            let p = self.snap.nodes.get(*parent.get(n.id.as_str())?)?;
            (cg_class(&p.kind) == Some(KindClass::Type)).then(|| p.name.clone())
        };
        let mut unmatched: Vec<(&CgNode, String)> = Vec::new();
        let mut keys: Vec<_> = cg.keys().cloned().collect();
        keys.sort();
        for key in keys {
            let defs = &cg[&key];
            let (path, name, class) = (&key.0, key.1, key.2);
            if class == KindClass::File {
                for d in defs {
                    map.ids
                        .insert(d.id.clone(), Symbol::file(path.clone()).id());
                }
                continue;
            }
            let cands: Vec<&Node> = estate
                .get(&(path.as_str(), name, class))
                .cloned()
                .unwrap_or_default();
            // Pair each codegraph def with the estate nodes on its start line, then break ties
            // by owner, then by column. Anything still not one-to-one is ambiguous.
            let mut used: HashSet<&SymbolId> = HashSet::new();
            for d in defs {
                let line0 = d.start_line.saturating_sub(1);
                let mut on_line: Vec<&Node> = cands
                    .iter()
                    .copied()
                    .filter(|n| n.location.span.start_line == line0 && !used.contains(&n.symbol))
                    .collect();
                if on_line.len() > 1 {
                    if let Some(owner) = owner_of(d) {
                        on_line
                            .retain(|n| estate_owner(&n.symbol).as_deref() == Some(owner.as_str()));
                    }
                }
                if on_line.len() > 1 {
                    let col = byte_col(&mut sources, text, path, d.start_line, d.start_col);
                    on_line.retain(|n| n.location.span.start_col == col);
                }
                if on_line.is_empty() {
                    // Fall back to span overlap (an annotation line may start one span and not
                    // the other); must still be unique.
                    let overlap: Vec<&Node> = cands
                        .iter()
                        .copied()
                        .filter(|n| {
                            !used.contains(&n.symbol)
                                && n.location.span.start_line <= d.end_line.saturating_sub(1)
                                && line0 <= n.location.span.end_line
                        })
                        .collect();
                    match overlap.as_slice() {
                        [one] => on_line.push(one),
                        [] => {}
                        _ => {
                            map.ambiguous.insert(path.clone(), "ambiguous-def");
                            continue;
                        }
                    }
                }
                match on_line.as_slice() {
                    [one] => {
                        used.insert(&one.symbol);
                        map.ids.insert(d.id.clone(), one.symbol.clone());
                    }
                    [] => unmatched.push((d, path.clone())),
                    _ => {
                        map.ambiguous.insert(path.clone(), "ambiguous-def");
                    }
                }
            }
        }
        // Files where estate's own extraction has a namespace or module node: elsewhere a
        // namespace is no container in estate's ids (estate#591).
        let estate_namespaces: HashSet<&str> = nodes
            .iter()
            .filter(|n| {
                matches!(n.kind, NodeKind::Namespace | NodeKind::Module)
                    && n.metadata.get("origin").and_then(|v| v.as_str()) != Some("codegraph")
            })
            .map(|n| n.location.file.as_str())
            .collect();
        // Mint estate-scheme ids for codegraph-only definitions in files extracted this run.
        // Outer definitions first, so a nested one can hang under a minted owner.
        // Outer before inner on one line too: start, then the wider span (round-1 F6).
        unmatched.sort_by(|(a, pa), (b, pb)| {
            (
                pa,
                a.start_line,
                a.start_col,
                std::cmp::Reverse((a.end_line, a.end_col)),
                &a.id,
            )
                .cmp(&(
                    pb,
                    b.start_line,
                    b.start_col,
                    std::cmp::Reverse((b.end_line, b.end_col)),
                    &b.id,
                ))
        });
        let mut mint_source = ByteCols::new(text);
        for (d, path) in unmatched {
            if is_package_declaration(d, &path, &mut mint_source) {
                // `package p;` holds the file's imports in codegraph; estate's File node does.
                map.ids
                    .insert(d.id.clone(), Symbol::file(path.clone()).id());
                continue;
            }
            if !mint_in.contains(&path) || map.ambiguous.contains_key(&path) {
                continue;
            }
            if !has_identifier_name(&d.name) {
                continue;
            }
            // Only module- and type-level definitions: estate keeps function bodies flat
            // (ADR-002, `enclosing_chain`), so a helper nested in a callback gets no id of its
            // own. Minting one would need a position ordinal, which moves under edits.
            let declared_at_top = match parent
                .get(d.id.as_str())
                .and_then(|p| self.snap.nodes.get(*p))
            {
                None => true,
                Some(p) => p.kind == "file" || cg_class(&p.kind) == Some(KindClass::Type),
            };
            if !declared_at_top {
                continue;
            }
            let Some(kind) = map_node_kind(&d.kind) else {
                continue;
            };
            let Some(lang) = files_lang.get(path.as_str()) else {
                continue;
            };
            // Chain: the codegraph `contains` ancestors that are types, innermost first, cut at
            // the first non-type (estate's enclosing_chain rule). File-level namespaces
            // (`package p;`) are not containers in codegraph's `contains` from the file.
            let mut chain = Vec::new();
            let mut cur = parent.get(d.id.as_str()).copied();
            while let Some(pid) = cur {
                let Some(p) = self.snap.nodes.get(pid) else {
                    break;
                };
                if cg_class(&p.kind) != Some(KindClass::Type) {
                    break;
                }
                if is_package_declaration(p, &path, &mut mint_source) {
                    break;
                }
                cur = parent.get(pid).copied();
                if matches!(p.kind.as_str(), "namespace" | "module")
                    && !estate_namespaces.contains(path.as_str())
                {
                    // A block namespace in a file where estate's extraction captures none (C#:
                    // csharp.scm has no namespace pattern) is not in estate's id chain, so a
                    // minted id skips it as estate's own ids do. Where estate captures them
                    // (TS, C++, PHP, VB.NET, Scala) the namespace stays a container.
                    continue;
                }
                chain.push(Descriptor::new(p.name.clone(), Suffix::Type));
            }
            chain.reverse();
            let suffix = match cg_class(&d.kind) {
                Some(KindClass::Callable) => Suffix::Method,
                Some(KindClass::Type) => Suffix::Type,
                _ => Suffix::Term,
            };
            let module = module_path(&path);
            let scheme = format!("ts-{}", lang.as_str());
            // A taken id gets the overload ordinal (`f(+1).`), which only a method renders; a
            // taken type or term id is not minted at all (it would overwrite estate's node).
            let mut ordinal = 0u32;
            let id = loop {
                let mut descriptors = vec![Descriptor::new(module.clone(), Suffix::Namespace)];
                descriptors.extend(chain.iter().cloned());
                descriptors.push(Descriptor {
                    name: d.name.clone(),
                    suffix,
                    disambiguator: (ordinal > 0).then(|| format!("+{ordinal}")),
                });
                let id = Symbol::global(scheme.clone(), None, descriptors).id();
                if !taken.contains(&id) && !map.minted.iter().any(|m| m.symbol == id) {
                    break Some(id);
                }
                if suffix != Suffix::Method || ordinal >= 64 {
                    break None;
                }
                ordinal += 1;
            };
            let Some(id) = id else {
                *self.dropped_edges.lock().unwrap_or_else(|e| e.into_inner()) += 1;
                continue;
            };
            // The byte span from codegraph's positions in the stored text (the bytes codegraph
            // read: the mirror is the redacted source, same length and line breaks). A file
            // whose text is unavailable keeps the zero span (no source, as before).
            let bytes = mint_source.source(&path).and_then(|src| {
                let start = src.byte_at(d.start_line, d.start_col)?;
                let end = src.byte_at(d.end_line, d.end_col)?;
                (start < end).then_some((start, end))
            });
            let (start_byte, end_byte) = bytes.unwrap_or((0, 0));
            let span = Span {
                start_byte: start_byte as u32,
                end_byte: end_byte as u32,
                start_line: d.start_line.saturating_sub(1),
                start_col: mint_source.col(&path, d.start_line, d.start_col),
                end_line: d.end_line.saturating_sub(1),
                end_col: mint_source.col(&path, d.end_line, d.end_col),
            };
            let mut node = Node::new(
                id.clone(),
                kind,
                d.name.clone(),
                (*lang).clone(),
                Location::new(path.clone(), span),
            );
            node.signature = d.signature.clone();
            node.metadata.insert(
                "origin".into(),
                serde_json::Value::String("codegraph".into()),
            );
            let owner = parent
                .get(d.id.as_str())
                .and_then(|p| map.ids.get(*p).cloned())
                .unwrap_or_else(|| Symbol::file(path.clone()).id());
            map.minted_edges.push(
                Edge::new(
                    owner,
                    id.clone(),
                    EdgeKind::Contains,
                    ResolutionTier::Parsed,
                    "codegraph",
                )
                .with_location(Location::new(path.clone(), span)),
            );
            map.ids.insert(d.id.clone(), id);
            map.minted.push(node);
        }
        // An ambiguous file keeps estate's pipeline: drop its mappings and mints.
        if !map.ambiguous.is_empty() {
            let amb = &map.ambiguous;
            map.minted.retain(|n| !amb.contains_key(&n.location.file));
            map.minted_edges.retain(|e| {
                e.location
                    .as_ref()
                    .is_none_or(|l| !amb.contains_key(&l.file))
            });
        }
        map
    }

    /// Whether a ref is answered by codegraph: an `Ok` file, not made ambiguous by the id map,
    /// and a codegraph-owned kind.
    pub(crate) fn owns(&self, r: &UnresolvedRef, ids: &IdMap) -> bool {
        codegraph_owned(&r.kind)
            && matches!(self.verdicts.get(&r.location.file), Some(Verdict::Ok))
            && !ids.ambiguous.contains_key(&r.location.file)
    }

    /// Codegraph's site edges for the switched files, keyed for ref matching:
    /// (estate path, 0-based line, name tail) → indices into `snap.edges`.
    fn sites(&self) -> HashMap<(String, u32, String), Vec<usize>> {
        let mut sites: HashMap<(String, u32, String), Vec<usize>> = HashMap::new();
        for (i, e) in self.snap.edges.iter().enumerate() {
            let (Some(line), Some(_)) = (e.line, map_edge_kind(&e.kind)) else {
                continue;
            };
            let Some(src) = self.snap.nodes.get(&e.source) else {
                continue;
            };
            let name = e
                .ref_name
                .as_deref()
                .map(name_tail)
                .or_else(|| self.snap.nodes.get(&e.target).map(|t| t.name.clone()))
                .unwrap_or_default();
            sites
                .entry((
                    format!("{}{}", self.prefix, src.file),
                    line.saturating_sub(1),
                    name,
                ))
                .or_default()
                .push(i);
        }
        sites
    }

    /// Whether codegraph answers for the definitions of `path`: an `Ok` file the id map did not
    /// hand back to estate. Estate's resolvers bind into every other file.
    pub(crate) fn answers_file(&self, path: &str, ids: &IdMap) -> bool {
        matches!(self.verdicts.get(path), Some(Verdict::Ok)) && !ids.ambiguous.contains_key(path)
    }

    /// Answer `refs` (all owned by codegraph, from files extracted this run) and add the
    /// codegraph-only facts of those files. Returns the site edges (one per bound ref, plus
    /// codegraph-only edges), the estate refs codegraph bound nothing for (unchanged, for
    /// estate's resolvers to try against files codegraph does not answer for), and codegraph's
    /// own unresolved rows at sites no estate ref covered (with the `codegraph:` prefix).
    /// `text` returns a file's stored source: codegraph's UTF-16 columns are compared and
    /// stored as estate's byte columns (estate#653).
    pub(crate) fn resolve(
        &self,
        refs: &[UnresolvedRef],
        ids: &IdMap,
        extracted: &HashSet<String>,
        text: &dyn Fn(&str) -> Option<String>,
    ) -> (Vec<Edge>, Vec<UnresolvedRef>, Vec<UnresolvedRef>) {
        let sites = self.sites();
        let mut cols = ByteCols::new(text);
        let mut consumed = self.consumed.lock().unwrap_or_else(|e| e.into_inner());
        let mut edges = Vec::new();
        let mut unbound = Vec::new();
        let mut unresolved = Vec::new();
        let mut covered: HashSet<(String, u32, String)> = HashSet::new();
        let mut dropped = 0usize;
        let mut pending = self
            .pending_dropped
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut accounted: HashSet<usize> = HashSet::new();
        let key_of = |r: &UnresolvedRef| {
            (
                r.location.file.clone(),
                r.location.span.start_line,
                name_tail(&r.raw_name),
            )
        };
        // Estate refs sharing a (file, line, name) key. A key with one estate ref binds to every
        // codegraph site on it; a shared key binds each ref only to the site at its own column,
        // so `new A().run(); unknown.run()` never hands A.run to the second call.
        let mut per_key: HashMap<(String, u32, String), usize> = HashMap::new();
        for r in refs {
            *per_key.entry(key_of(r)).or_default() += 1;
        }
        for r in refs {
            let key = key_of(r);
            covered.insert(key.clone());
            // A site binds only a ref of a fitting kind: a call never takes a `references` or
            // `imports` site that shares its line and name.
            let mut hits: Vec<usize> = sites
                .get(&key)
                .map(|v| {
                    v.iter()
                        .copied()
                        .filter(|i| site_kind_fits(&r.kind, &self.snap.edges[*i].kind))
                        .collect()
                })
                .unwrap_or_default();
            // A column decides only between several sites, or between refs sharing the key; it is
            // compared in bytes, from the ref's file (the site's file: the key holds it).
            let shared = per_key.get(&key).copied().unwrap_or(0) > 1;
            if hits.len() > 1 || shared {
                let exact: Vec<usize> = hits
                    .iter()
                    .copied()
                    .filter(|i| {
                        let e = &self.snap.edges[*i];
                        e.line.zip(e.col).is_some_and(|(line, col)| {
                            cols.col(&r.location.file, line, col) == r.location.span.start_col
                        })
                    })
                    .collect();
                if !exact.is_empty() || shared {
                    hits = exact;
                }
            }
            let mut bound = false;
            let mut site_dropped = 0usize;
            for i in hits {
                let e = &self.snap.edges[i];
                let Some(target) = ids.ids.get(&e.target) else {
                    // Accounted here, through the fall-through: never again as a
                    // codegraph-only fact (round 1 codex P3).
                    accounted.insert(i);
                    site_dropped += 1;
                    continue;
                };
                if *target == r.from {
                    continue;
                }
                consumed.insert(i);
                edges.push(codegraph_edge(
                    r.from.clone(),
                    target.clone(),
                    r.kind.clone(),
                    e,
                    r.location.clone(),
                ));
                bound = true;
            }
            if bound {
                dropped += site_dropped;
            } else {
                // Counted once the fall-through settles the ref ([`Self::settle_dropped`]).
                if site_dropped > 0 {
                    *pending.entry(dropped_key(r)).or_default() += site_dropped;
                }
                unbound.push(r.clone());
            }
        }
        // Codegraph-only edges sourced in files extracted this run, one file at a time (their
        // columns are converted from the file's text).
        let mut order: Vec<usize> = (0..self.snap.edges.len()).collect();
        order.sort_by_key(|i| {
            self.snap
                .nodes
                .get(&self.snap.edges[*i].source)
                .map(|n| n.file.as_str())
        });
        for i in order {
            let e = &self.snap.edges[i];
            if consumed.contains(&i) || accounted.contains(&i) {
                continue;
            }
            let Some(kind) = map_edge_kind(&e.kind) else {
                continue;
            };
            let Some(src) = self.snap.nodes.get(&e.source) else {
                continue;
            };
            let path = format!("{}{}", self.prefix, src.file);
            if !extracted.contains(&path) || ids.ambiguous.contains_key(&path) {
                continue;
            }
            if !matches!(self.verdicts.get(&path), Some(Verdict::Ok)) {
                continue;
            }
            let (Some(source), Some(target)) = (ids.ids.get(&e.source), ids.ids.get(&e.target))
            else {
                dropped += 1;
                continue;
            };
            if source == target {
                continue;
            }
            let col = e
                .line
                .zip(e.col)
                .map_or(0, |(line, col)| cols.col(&path, line, col));
            let span = Span {
                start_byte: 0,
                end_byte: 0,
                start_line: e.line.unwrap_or(0).saturating_sub(1),
                start_col: col,
                end_line: e.line.unwrap_or(0).saturating_sub(1),
                end_col: col,
            };
            edges.push(codegraph_edge(
                source.clone(),
                target.clone(),
                kind,
                e,
                Location::new(path, span),
            ));
        }
        // Codegraph's unresolved rows at sites no estate ref covered.
        let mut order: Vec<&CgUnresolved> = self.snap.unresolved.iter().collect();
        order.sort_by(|a, b| a.file.cmp(&b.file));
        for u in order {
            let path = format!("{}{}", self.prefix, u.file);
            if !extracted.contains(&path) || ids.ambiguous.contains_key(&path) {
                continue;
            }
            let Some(kind) = map_edge_kind(&u.kind) else {
                continue;
            };
            let key = (path.clone(), u.line.saturating_sub(1), name_tail(&u.name));
            if covered.contains(&key) {
                continue;
            }
            let Some(from) = ids.ids.get(&u.from) else {
                continue;
            };
            covered.insert(key);
            let col = cols.col(&path, u.line, u.col);
            let span = Span {
                start_byte: 0,
                end_byte: 0,
                start_line: u.line.saturating_sub(1),
                start_col: col,
                end_line: u.line.saturating_sub(1),
                end_col: col,
            };
            unresolved.push(UnresolvedRef {
                from: from.clone(),
                raw_name: format!("{CODEGRAPH_REF_PREFIX}{}", u.name),
                kind,
                location: Location::new(path, span),
                hints: Default::default(),
            });
        }
        *self.dropped_edges.lock().unwrap_or_else(|e| e.into_inner()) += dropped;
        (edges, unbound, unresolved)
    }

    /// Count the facts [`Self::resolve`] could not import for refs the fall-through left
    /// unbound (`still`), and forget the rest: a ref estate's resolvers bound lost nothing.
    /// Called once after each [`Self::resolve`] (`resolve_with_codegraph`).
    pub(crate) fn settle_dropped(&self, still: &[UnresolvedRef]) {
        let mut pending = self
            .pending_dropped
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let counted = settle(&mut pending, still);
        *self.dropped_edges.lock().unwrap_or_else(|e| e.into_inner()) += counted;
    }
}

/// The site a ref was written at, as [`Prepared::settle_dropped`] matches it.
type DroppedKey = (String, String, EdgeKind, String, u32, u32, u32);

fn dropped_key(r: &UnresolvedRef) -> DroppedKey {
    (
        r.from.0.clone(),
        r.raw_name.clone(),
        r.kind.clone(),
        r.location.file.clone(),
        r.location.span.start_line,
        r.location.span.start_byte,
        r.location.span.end_byte,
    )
}

/// The pending drop counts of the refs in `still`, summed; `pending` is emptied.
fn settle(pending: &mut HashMap<DroppedKey, usize>, still: &[UnresolvedRef]) -> usize {
    let still: HashSet<DroppedKey> = still.iter().map(dropped_key).collect();
    pending
        .drain()
        .filter(|(k, _)| still.contains(k))
        .map(|(_, n)| n)
        .sum()
}

/// Park a ref no resolver bound: the `codegraph:` prefix keeps every estate resolver from
/// name-binding it later (`routed_elsewhere`). Only back-fill on a codegraph run takes such a row
/// back ([`unpark`], estate#596), and it resolves the row through the same fall-through, so a
/// pick in a file codegraph answers for is still dropped.
pub(crate) fn park(r: &UnresolvedRef) -> UnresolvedRef {
    let mut parked = r.clone();
    parked.raw_name = format!("{CODEGRAPH_REF_PREFIX}{}", r.raw_name);
    parked.hints = Default::default();
    parked
}

/// The estate ref a stored row parked through the fall-through ([`park`]), for back-fill to
/// resolve again (estate#596). `None` for any other row: a plain ref, and codegraph's own
/// unresolved rows at sites no estate ref covered ([`Prepared::resolve`]), which carry no byte
/// span and never go through the fall-through, so a full index leaves them parked too.
pub(crate) fn unpark(r: &UnresolvedRef) -> Option<UnresolvedRef> {
    let name = r.raw_name.strip_prefix(CODEGRAPH_REF_PREFIX)?;
    if r.location.span.end_byte == 0 {
        return None;
    }
    let mut unparked = r.clone();
    unparked.raw_name = name.to_string();
    Some(unparked)
}

/// Whether a codegraph site edge of kind `cg` can answer an estate ref of kind `estate`.
fn site_kind_fits(estate: &EdgeKind, cg: &str) -> bool {
    let call = matches!(cg, "calls" | "instantiates");
    match estate {
        EdgeKind::Calls | EdgeKind::Instantiates => call,
        EdgeKind::Imports => cg == "imports",
        // A heritage ref takes only a heritage site (either kind: languages differ on which
        // one a clause is), never a same-line reference to a field of that name.
        EdgeKind::Extends | EdgeKind::Implements => matches!(cg, "extends" | "implements"),
        _ => !call && cg != "imports",
    }
}

/// Estate names definitions with identifiers. Codegraph also reports anonymous classes
/// such as `<T$anon@84>` and annotation values such as `local.server.port`.
fn has_identifier_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_alphabetic() || c == '_' || c == '$')
        && chars.all(|c| c.is_alphanumeric() || c == '_' || c == '$')
}

/// A file-level package or namespace declaration contributes no enclosing descriptor.
/// A one-line block still contributes one when estate captures its namespace.
fn is_package_declaration(d: &CgNode, path: &str, source: &mut ByteCols<'_>) -> bool {
    if !matches!(d.kind.as_str(), "namespace" | "module") || d.start_line != d.end_line {
        return false;
    }
    let span = source.source(path).and_then(|src| {
        let start = src.byte_at(d.start_line, d.start_col)?;
        let end = src.byte_at(d.end_line, d.end_col)?;
        src.text.get(start..end)
    });
    // Use the closing brace of the recorded span so a brace in a package comment
    // or a quoted namespace name does not look like a block. Keep the one-line
    // heuristic when stored source is unavailable.
    span.is_none_or(|text| {
        !text
            .trim_end()
            .trim_end_matches(';')
            .trim_end()
            .ends_with('}')
    })
}

/// The last `#` (type) descriptor of an estate id: the owner type of a member.
fn estate_owner(id: &SymbolId) -> Option<String> {
    let s = id.0.as_str();
    let body = s.rsplit(' ').next()?;
    let mut parts: Vec<&str> = body.split('#').collect();
    parts.pop()?;
    let owner = parts.pop()?;
    Some(owner.rsplit('/').next().unwrap_or(owner).to_string())
}

fn module_path(path: &str) -> String {
    let (dir, file) = match path.rsplit_once('/') {
        Some((d, f)) => (Some(d), f),
        None => (None, path),
    };
    let stem = match file.rsplit_once('.') {
        Some((s, _)) => s,
        None => file,
    };
    match dir {
        Some(d) => format!("{d}/{stem}"),
        None => stem.to_string(),
    }
}

fn codegraph_edge(
    source: SymbolId,
    target: SymbolId,
    kind: EdgeKind,
    e: &CgEdge,
    location: Location,
) -> Edge {
    let confidence = e.confidence.unwrap_or(0.5);
    // The tier names codegraph's method, never its confidence: only an import or a file path
    // is an import-map resolution; name, receiver, qualified-name and framework matches are
    // heuristics (codegraph's confidence still rides on the edge).
    let tier = match e.resolved_by.as_deref() {
        Some("import" | "file-path") => ResolutionTier::ImportMap,
        _ => ResolutionTier::Heuristic,
    };
    let mut edge = Edge::new(
        source,
        target,
        kind,
        tier,
        format!(
            "codegraph:{}",
            e.resolved_by.as_deref().unwrap_or("unknown")
        ),
    )
    .with_location(location);
    edge.confidence = Confidence::new(confidence as f32);
    edge
}

#[cfg(test)]
mod coverage_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use wicked_estate_core::GraphRead;
    use wicked_estate_store::{GraphStoreMutExt, SqliteStore};

    const FIXTURE_SQL: &str = include_str!("../tests/fixtures/codegraph/codegraph-1.6.4.sql");

    fn fixture_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/codegraph/repo")
    }

    fn config(state: &Path) -> CodegraphConfig {
        CodegraphConfig {
            bundle: state.join("no-bundle"),
            state_dir: state.join("cg"),
            languages: Vec::new(),
            timeout: Duration::from_secs(5),
        }
    }

    /// Index `root` into `store` with the recorded codegraph database standing in for the run
    /// (`sql`), or with codegraph off (`cfg = None`).
    fn index(
        store: &mut SqliteStore,
        root: &Path,
        cfg: Option<&CodegraphConfig>,
        sql: Option<&str>,
    ) {
        TEST_DATABASE_SQL.with(|t| *t.borrow_mut() = sql.map(str::to_string));
        crate::index_path_with(store, root, None, cfg).unwrap();
        TEST_DATABASE_SQL.with(|t| *t.borrow_mut() = None);
    }

    fn edges(store: &SqliteStore, kind: EdgeKind) -> Vec<(String, String, String)> {
        let mut out: Vec<_> = store
            .all_edges()
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == kind)
            .map(|e| (e.source.0, e.target.0, e.resolved_by))
            .collect();
        out.sort();
        out
    }

    fn calls_from<'a>(
        edges: &'a [(String, String, String)],
        source: &str,
    ) -> Vec<&'a (String, String, String)> {
        edges.iter().filter(|(s, _, _)| s == source).collect()
    }

    const GET: &str = "ts-typescript . . . src/svc/UserService#get().";
    const LIB_HELPER: &str = "ts-typescript . . . src/lib/util/helper().";
    const DECOY_HELPER: &str = "ts-typescript . . . src/util/helper().";
    const GET2: &str = "ts-typescript . . . src/svc/UserService#get2().";

    #[test]
    fn codegraph_binds_a_tsconfig_alias_import_to_the_configured_file_only() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = config(tmp.path());
        let mut store = SqliteStore::open(tmp.path().join("g.db")).unwrap();
        index(&mut store, &fixture_root(), Some(&cfg), Some(FIXTURE_SQL));
        let calls = edges(&store, EdgeKind::Calls);
        let from_get = calls_from(&calls, GET);
        assert!(
            from_get
                .iter()
                .any(|(_, t, by)| t == LIB_HELPER && by.starts_with("codegraph:")),
            "get() must call the helper the tsconfig alias names: {from_get:?}"
        );
        assert!(
            !from_get.iter().any(|(_, t, _)| t == DECOY_HELPER),
            "no name-only edge to the same-named decoy: {from_get:?}"
        );
    }

    #[test]
    fn same_line_members_keep_their_two_estate_ids_and_both_calls() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = config(tmp.path());
        let mut store = SqliteStore::open(tmp.path().join("g.db")).unwrap();
        index(&mut store, &fixture_root(), Some(&cfg), Some(FIXTURE_SQL));
        let ids: HashSet<String> = store
            .all_nodes()
            .unwrap()
            .into_iter()
            .map(|n| n.symbol.0)
            .collect();
        let a_run = "ts-typescript . . . src/same/A#run().";
        let b_run = "ts-typescript . . . src/same/B#run().";
        assert!(ids.contains(a_run) && ids.contains(b_run), "{ids:?}");
        let calls = edges(&store, EdgeKind::Calls);
        let both = calls_from(&calls, "ts-typescript . . . src/same/both().");
        for target in [a_run, b_run] {
            assert!(
                both.iter()
                    .any(|(_, t, by)| t == target && by.starts_with("codegraph:")),
                "both() must call {target}: {both:?}"
            );
        }
    }

    /// estate#653: codegraph counts columns in UTF-16 code units, estate in bytes. A comment
    /// with non-ASCII text before `new A().run() + new B().run()` puts each call's byte column
    /// where codegraph's column for the other call is (8 emoji: 16 units, 32 bytes), so the A
    /// call took B.run's site. Each call binds its own site.
    #[test]
    fn same_line_calls_after_non_ascii_text_bind_their_own_sites_653() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fixture_copy(tmp.path());
        let path = root.join("src/same.ts");
        let text = std::fs::read_to_string(&path).unwrap();
        let prefix = format!("/* {} */ ", "\u{1f600}".repeat(8));
        let units = prefix.encode_utf16().count();
        assert_eq!((units, prefix.len()), (23, 39));
        std::fs::write(
            &path,
            text.replacen(
                "export function both",
                &format!("{prefix}export function both"),
                1,
            ),
        )
        .unwrap();
        // Codegraph's columns for line 2 move by the prefix's UTF-16 length.
        let sql = format!(
            "{FIXTURE_SQL}\nUPDATE edges SET col = col + {units} WHERE line = 2 AND col IS NOT NULL \
             AND source = 'function:f1b34979e8483a414e6e2aa7fc4161a6';\n\
             UPDATE nodes SET start_column = start_column + {units}, end_column = end_column + {units} \
             WHERE id = 'function:f1b34979e8483a414e6e2aa7fc4161a6';"
        );
        let cfg = config(tmp.path());
        let mut store = SqliteStore::open(tmp.path().join("g.db")).unwrap();
        index(&mut store, &root, Some(&cfg), Some(&sql));
        // Each target is called once, from its own call's site (byte columns 79 and 95). The
        // site a ref did not bind is still imported as a codegraph-only edge, so the counts
        // alone cannot tell; the edge's site can.
        let line = text.lines().nth(1).unwrap().to_string();
        let at = |call: &str| (prefix.len() + line.find(call).unwrap()) as u32;
        let mut sites: Vec<(String, u32)> = store
            .all_edges()
            .unwrap()
            .into_iter()
            .filter(|e| {
                e.kind == EdgeKind::Calls
                    && e.source.0 == "ts-typescript . . . src/same/both()."
                    && e.resolved_by.starts_with("codegraph:")
                    && e.target.0.ends_with("#run().")
            })
            .map(|e| {
                let col = e.location.as_ref().map_or(u32::MAX, |l| l.span.start_col);
                (e.target.0, col)
            })
            .collect();
        sites.sort();
        assert_eq!(
            sites,
            vec![
                (
                    "ts-typescript . . . src/same/A#run().".to_string(),
                    at("new A()")
                ),
                (
                    "ts-typescript . . . src/same/B#run().".to_string(),
                    at("new B()")
                ),
            ],
            "each call binds its own site"
        );
    }

    /// #659 round 1 (codex F1): the value-flow replay re-resolves an unchanged caller's refs
    /// with no file extracted this run, so the #653 conversion must not depend on the caller's
    /// file being extracted. The replay's call shape: `resolve` with an empty extracted set.
    #[test]
    fn a_replayed_same_line_call_after_non_ascii_text_binds_its_own_site_653() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fixture_copy(tmp.path());
        let path = root.join("src/same.ts");
        let text = std::fs::read_to_string(&path).unwrap();
        let prefix = format!("/* {} */ ", "\u{1f600}".repeat(8));
        let units = prefix.encode_utf16().count();
        let edited = text.replacen(
            "export function both",
            &format!("{prefix}export function both"),
            1,
        );
        std::fs::write(&path, &edited).unwrap();
        let sql = format!(
            "{FIXTURE_SQL}\nUPDATE edges SET col = col + {units} WHERE line = 2 AND col IS NOT NULL \
             AND source = 'function:f1b34979e8483a414e6e2aa7fc4161a6';\n\
             UPDATE nodes SET start_column = start_column + {units}, end_column = end_column + {units} \
             WHERE id = 'function:f1b34979e8483a414e6e2aa7fc4161a6';"
        );
        let cfg = config(tmp.path());
        let mut store = SqliteStore::open(tmp.path().join("g.db")).unwrap();
        index(&mut store, &root, Some(&cfg), Some(&sql));
        // The next run's codegraph state, with same.ts unchanged.
        let read = |raw: &str| std::fs::read_to_string(root.join(raw)).ok();
        TEST_DATABASE_SQL.with(|t| *t.borrow_mut() = Some(sql.clone()));
        let (prepared, _) = prepare(
            &cfg,
            PrepareInput {
                root: &root,
                prefix: "",
                files: vec![MirrorFile {
                    raw: "src/same.ts".into(),
                    digest: crate::file_digest(edited.as_bytes()),
                }],
                configs: Vec::new(),
                read: &read,
                unchanged: vec!["src/same.ts".into()],
                stored: BTreeMap::new(),
            },
        )
        .unwrap();
        TEST_DATABASE_SQL.with(|t| *t.borrow_mut() = None);
        let nodes = store.all_nodes().unwrap();
        let node_refs: Vec<&Node> = nodes.iter().collect();
        let stored_text = |file: &str| store.file_content(file).ok().flatten();
        let ids = prepared.id_map(&node_refs, &HashSet::new(), &stored_text, &HashSet::new());
        let line = text.lines().nth(1).unwrap();
        let at = |call: &str| (prefix.len() + line.find(call).unwrap()) as u32;
        let call = |col: u32| {
            UnresolvedRef::new(
                SymbolId("ts-typescript . . . src/same/both().".into()),
                "run",
                EdgeKind::Calls,
                Location::new(
                    "src/same.ts",
                    Span {
                        start_byte: 0,
                        end_byte: 0,
                        start_line: 1,
                        start_col: col,
                        end_line: 1,
                        end_col: col,
                    },
                ),
            )
        };
        let refs = vec![call(at("new A()")), call(at("new B()"))];
        let (edges, _, _) = prepared.resolve(&refs, &ids, &HashSet::new(), &stored_text);
        let mut bound: Vec<(u32, String)> = edges
            .iter()
            .filter(|e| e.kind == EdgeKind::Calls)
            .filter_map(|e| Some((e.location.as_ref()?.span.start_col, e.target.0.clone())))
            .collect();
        bound.sort();
        assert_eq!(
            bound,
            vec![
                (
                    at("new A()"),
                    "ts-typescript . . . src/same/A#run().".to_string()
                ),
                (
                    at("new B()"),
                    "ts-typescript . . . src/same/B#run().".to_string()
                ),
            ],
            "each replayed call binds its own site"
        );
    }

    /// #659 round 1 (codex F4): a mapping-time fallback stores `skipped:no-defs|…` (or
    /// `ambiguous-def`), but the next run's verdict comes from codegraph's file errors alone
    /// (`ok`), so an unchanged file was re-extracted on every run. Same facts: not forced. A
    /// file saved mid-run, or whose facts moved, still is.
    #[test]
    fn an_unchanged_mapping_fallback_is_not_re_extracted_656() {
        let raw = "src/p/Shapes.java";
        let snap = || {
            let conn = rusqlite::Connection::open_in_memory().unwrap();
            conn.execute_batch(FIXTURE_SQL).unwrap();
            Snapshot::from_conn(&conn).unwrap()
        };
        let facts = snap().fingerprints()[raw].clone();
        let files = vec![MirrorFile {
            raw: raw.into(),
            digest: "d".into(),
        }];
        let unchanged = vec![raw.to_string()];
        for (stored, forced) in [
            (format!("ok|{facts}"), false),
            (format!("skipped:no-defs|{facts}"), false),
            (format!("skipped:ambiguous-def|{facts}"), false),
            (format!("skipped:changed-during-run|{facts}"), true),
            ("skipped:no-defs|1:other".to_string(), true),
        ] {
            let stored_map = BTreeMap::from([(raw.to_string(), stored.clone())]);
            let (_, got) =
                Prepared::new("", snap(), &files, &HashSet::new(), &unchanged, &stored_map);
            assert_eq!(got.contains(&raw.to_string()), forced, "{stored}");
        }
    }

    #[test]
    fn a_same_line_call_codegraph_left_unresolved_never_takes_its_neighbours_target() {
        // Codex r1 (W20): codegraph answered `new A().run()` but not `new B().run()` on the same
        // line. The second call must park, not inherit A.run through the shared (line, name) key.
        let sql = format!("{FIXTURE_SQL}\nDELETE FROM edges WHERE id = 29;");
        let tmp = tempfile::tempdir().unwrap();
        let cfg = config(tmp.path());
        let mut store = SqliteStore::open(tmp.path().join("g.db")).unwrap();
        index(&mut store, &fixture_root(), Some(&cfg), Some(&sql));
        let calls = edges(&store, EdgeKind::Calls);
        let both = calls_from(&calls, "ts-typescript . . . src/same/both().");
        let a_run = "ts-typescript . . . src/same/A#run().";
        assert_eq!(
            both.iter().filter(|(_, t, _)| t == a_run).count(),
            1,
            "only the A call binds A.run: {both:?}"
        );
        assert!(
            !both
                .iter()
                .any(|(_, t, _)| t == "ts-typescript . . . src/same/B#run()."),
            "{both:?}"
        );
        let parked = store
            .unresolved_refs_for_name(&format!("{CODEGRAPH_REF_PREFIX}run"))
            .unwrap();
        assert_eq!(parked.len(), 1, "the B call parks: {parked:?}");
        assert_eq!(parked[0].location.file, "src/same.ts");
    }

    #[test]
    fn a_definition_estate_lacks_gets_an_estate_scheme_id_and_its_edges() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = config(tmp.path());
        let mut store = SqliteStore::open(tmp.path().join("g.db")).unwrap();
        index(&mut store, &fixture_root(), Some(&cfg), Some(FIXTURE_SQL));
        let nodes = store.all_nodes().unwrap();
        let point = nodes
            .iter()
            .find(|n| n.name == "Point" && n.kind == NodeKind::Class)
            .expect("the record Point is a node");
        assert_eq!(point.symbol.0, "ts-java . . . src/p/Shapes/Shapes#Point#");
        assert_eq!(point.location.file, "src/p/Shapes.java");
        assert_eq!(point.location.span.start_line, 4);
        let all = store.all_edges().unwrap();
        assert!(
            all.iter().any(|e| e.kind == EdgeKind::Contains
                && e.source.0 == "ts-java . . . src/p/Shapes/Shapes#"
                && e.target == point.symbol),
            "Shapes contains Point"
        );
        assert!(
            all.iter()
                .any(|e| e.source.0 == "ts-java . . . src/p/Shapes/Shapes#use()."
                    && e.target == point.symbol),
            "use() reaches the minted Point"
        );
        // A definition estate already has keeps estate's id: no second `g` node.
        assert_eq!(nodes.iter().filter(|n| n.name == "g").count(), 1);
    }

    /// Round-1 fold (codex F5): two codegraph definitions of one name on one line, both minted.
    /// `snap.nodes` is a HashMap, so their order was the map's, and the overload ordinal could
    /// swap between runs of the same source. Synthetic rows (labelled), on line 6 of Shapes.java.
    const SAME_LINE_TWINS: &str = "
        INSERT INTO nodes VALUES('method:synthetic-h20','method','h','p::Shapes::h','src/p/Shapes.java','java',6,6,20,30,NULL,'int ()',NULL,0,0,0,0,NULL,NULL,NULL,0);
        INSERT INTO nodes VALUES('method:synthetic-h2','method','h','p::Shapes::h','src/p/Shapes.java','java',6,6,2,12,NULL,'int ()',NULL,0,0,0,0,NULL,NULL,NULL,0);
        INSERT INTO edges VALUES(901,'class:24c5e42ecf936a2beb512baf5d879067','method:synthetic-h20','contains',NULL,NULL,NULL,NULL);
        INSERT INTO edges VALUES(902,'class:24c5e42ecf936a2beb512baf5d879067','method:synthetic-h2','contains',NULL,NULL,NULL,NULL);";

    #[test]
    fn same_line_minted_twins_take_their_ordinals_in_source_order_every_run() {
        let sql = format!("{FIXTURE_SQL}\n{SAME_LINE_TWINS}");
        for run in 0..12 {
            let tmp = tempfile::tempdir().unwrap();
            let cfg = config(tmp.path());
            let mut store = SqliteStore::open(tmp.path().join("g.db")).unwrap();
            index(&mut store, &fixture_root(), Some(&cfg), Some(&sql));
            let mut twins: Vec<(String, u32)> = store
                .all_nodes()
                .unwrap()
                .into_iter()
                .filter(|n| n.name == "h")
                .map(|n| (n.symbol.0, n.location.span.start_col))
                .collect();
            twins.sort();
            assert_eq!(
                twins,
                vec![
                    ("ts-java . . . src/p/Shapes/Shapes#h().".to_string(), 2),
                    ("ts-java . . . src/p/Shapes/Shapes#h(+1).".to_string(), 20),
                ],
                "run {run}: the first in source keeps the bare id"
            );
        }
    }

    #[test]
    fn a_one_line_nested_definition_hangs_under_its_minted_owner() {
        // Round-1 fold (codex F6): `Inner` sits inside the minted record `Point` on the same
        // line, and sorts before it by name. Minted first, it found no owner id and hung under
        // the File. A synthetic row (labelled), inside Point's span on line 5.
        let sql = format!(
            "{FIXTURE_SQL}
            INSERT INTO nodes VALUES('class:synthetic-inner','class','Inner','p::Shapes::Point::Inner','src/p/Shapes.java','java',5,5,22,46,NULL,NULL,NULL,0,0,0,0,NULL,NULL,NULL,0);
            INSERT INTO edges VALUES(903,'class:39d4cae6d10a7215f9b17606b4c1cd8f','class:synthetic-inner','contains',NULL,NULL,NULL,NULL);"
        );
        let tmp = tempfile::tempdir().unwrap();
        let cfg = config(tmp.path());
        let mut store = SqliteStore::open(tmp.path().join("g.db")).unwrap();
        index(&mut store, &fixture_root(), Some(&cfg), Some(&sql));
        let inner = "ts-java . . . src/p/Shapes/Shapes#Point#Inner#";
        let contains: Vec<String> = edges(&store, EdgeKind::Contains)
            .into_iter()
            .filter(|(_, t, _)| t == inner)
            .map(|(s, _, _)| s)
            .collect();
        assert_eq!(
            contains,
            vec!["ts-java . . . src/p/Shapes/Shapes#Point#".to_string()],
            "Point contains Inner"
        );
    }

    /// estate#652 (R-B codex-check on #584, W20): a caller's fingerprint named each target by
    /// file, qualified name and kind, which two overloads share. A call that moved from one
    /// overload to the other left the caller's fingerprint, so an unchanged caller kept the old
    /// overload's `Calls` edge. The fingerprint separates the overloads, by their source order
    /// (an edit above them does not move it), and changes with the edge's `resolvedBy`.
    #[test]
    fn a_call_moving_between_overloads_changes_the_callers_fingerprint_652() {
        let fingerprint = |extra: &str| {
            let conn = rusqlite::Connection::open_in_memory().unwrap();
            conn.execute_batch(&format!("{FIXTURE_SQL}\n{extra}"))
                .unwrap();
            Snapshot::from_conn(&conn).unwrap().fingerprints()["src/p/Shapes.java"].clone()
        };
        let base = fingerprint("");
        // Edge 25 is `f(String)` calling `f(String)`; point it at `f(int)` (line 3).
        let swapped = fingerprint(
            "UPDATE edges SET target = 'method:a272bd91777c853fafe660afa6501ff6' WHERE id = 25;",
        );
        assert_ne!(base, swapped, "the call moved to the other overload");
        let rebound = fingerprint(
            "UPDATE edges SET metadata = '{\"confidence\":0.7,\"resolvedBy\":\"name-match\",\"refName\":\"f\"}' WHERE id = 25;",
        );
        assert_ne!(base, rebound, "the call was bound another way");
        // An edit above both overloads moves their lines, not their order.
        let shifted = fingerprint(
            "UPDATE nodes SET start_line = start_line + 1, end_line = end_line + 1 \
             WHERE id IN ('method:a272bd91777c853fafe660afa6501ff6', \
             'method:e9a6208e271a7b5a5649e0d8f256ede7');",
        );
        assert_eq!(
            base, shifted,
            "an edit above the overloads keeps the fingerprint"
        );
    }

    #[test]
    fn a_minted_namespace_member_keeps_its_id_when_reformatted() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        let cfg = config(tmp.path());
        let mut store = SqliteStore::open(tmp.path().join("g.db")).unwrap();
        for source in [
            "namespace N { export interface I { p: string } }",
            "namespace N {\n  export interface I { p: string }\n}",
        ] {
            std::fs::write(root.join("a.ts"), source).unwrap();
            let end_line = source.lines().count();
            let end_col = source.lines().last().unwrap().len();
            let (member_line, declaration) = source
                .lines()
                .enumerate()
                .find(|(_, text)| text.contains("p: string"))
                .map(|(line, text)| (line + 1, text))
                .unwrap();
            let interface_col = declaration.find("export interface").unwrap();
            let interface_end = declaration.find('}').unwrap() + 1;
            let member_col = declaration.find("p: string").unwrap();
            let member_end = member_col + "p: string".len();
            let sql = format!(
                "{FIXTURE_SQL}
                 INSERT INTO files VALUES('a.ts','fixture','typescript',{},0,0,4,NULL,0);
                 INSERT INTO nodes VALUES('file:a.ts','file','a.ts','a.ts','a.ts','typescript',1,{end_line},0,{end_col},NULL,NULL,NULL,0,0,0,0,NULL,NULL,NULL,0);
                 INSERT INTO nodes VALUES('namespace:synthetic-n','namespace','N','N','a.ts','typescript',1,{end_line},0,{end_col},NULL,NULL,NULL,0,0,0,0,NULL,NULL,NULL,0);
                 INSERT INTO nodes VALUES('interface:synthetic-i','interface','I','N::I','a.ts','typescript',{member_line},{member_line},{interface_col},{interface_end},NULL,NULL,NULL,0,0,0,0,NULL,NULL,NULL,0);
                 INSERT INTO nodes VALUES('property:synthetic-p','property','p','N::I::p','a.ts','typescript',{member_line},{member_line},{member_col},{member_end},NULL,NULL,NULL,0,0,0,0,NULL,NULL,NULL,0);
                 INSERT INTO edges VALUES(904,'namespace:synthetic-n','interface:synthetic-i','contains',NULL,NULL,NULL,NULL);
                 INSERT INTO edges VALUES(905,'interface:synthetic-i','property:synthetic-p','contains',NULL,NULL,NULL,NULL);",
                source.len()
            );
            index(&mut store, &root, Some(&cfg), Some(&sql));
            let minted: Vec<_> = store
                .all_nodes()
                .unwrap()
                .into_iter()
                .filter(|n| n.name == "p" && n.metadata["origin"] == "codegraph")
                .map(|n| n.symbol.0)
                .collect();
            assert_eq!(minted, ["ts-typescript . . . a/N#I#p."], "{source}");
        }
    }

    #[test]
    fn a_heritage_ref_takes_only_a_heritage_site() {
        // Round-1 fold (codex F3): an `Extends` ref took a same-line `references` or
        // `decorates` site, and the import wrote an inheritance edge to a field.
        for heritage in [EdgeKind::Extends, EdgeKind::Implements] {
            assert!(site_kind_fits(&heritage, "extends"), "{heritage:?}");
            assert!(site_kind_fits(&heritage, "implements"), "{heritage:?}");
            for other in [
                "references",
                "decorates",
                "type_of",
                "returns",
                "overrides",
                "exports",
                "navigates",
            ] {
                assert!(!site_kind_fits(&heritage, other), "{heritage:?} {other}");
            }
        }
        assert!(site_kind_fits(&EdgeKind::References, "references"));
        assert!(site_kind_fits(&EdgeKind::References, "type_of"));
    }

    #[test]
    fn codegraph_positions_map_to_byte_offsets_590() {
        // Line 2 holds a 2-byte char (1 UTF-16 unit) and a 4-byte one (2 units) before `x`;
        // line 3 ends in CRLF.
        let src = SourceLines::new("a\n\u{e9}\u{1f600}x = 1\nyz\r\n".to_string());
        assert_eq!(src.byte_at(1, 0), Some(0));
        assert_eq!(src.byte_at(2, 0), Some(2));
        assert_eq!(src.byte_at(2, 1), Some(4), "after the 2-byte char");
        assert_eq!(src.byte_at(2, 3), Some(8), "after the surrogate pair");
        assert_eq!(&src.text[8..9], "x");
        assert_eq!(src.byte_at(3, 2), Some(16), "the end of `yz`");
        assert_eq!(
            src.byte_at(3, 99),
            Some(16),
            "past the end stops before CRLF"
        );
        assert_eq!(src.byte_at(0, 0), None);
        assert_eq!(src.byte_at(5, 0), None);
    }

    #[test]
    fn a_minted_definition_returns_its_source_590() {
        // estate#590: a minted node carried a zero byte span, so symbol_source (FetchContent,
        // ContextBundle) returned nothing for it.
        let tmp = tempfile::tempdir().unwrap();
        let cfg = config(tmp.path());
        let mut store = SqliteStore::open(tmp.path().join("g.db")).unwrap();
        index(&mut store, &fixture_root(), Some(&cfg), Some(FIXTURE_SQL));
        let nodes = store.all_nodes().unwrap();
        let point = nodes
            .iter()
            .find(|n| n.name == "Point" && n.kind == NodeKind::Class)
            .expect("the record Point is a node");
        assert_eq!(
            point.metadata.get("origin").and_then(|v| v.as_str()),
            Some("codegraph"),
            "Point is minted from codegraph's definition"
        );
        assert_eq!(
            store.symbol_source(point).unwrap().as_deref(),
            Some("record Point(int a) { int g() { return a; } }"),
            "span {:?}",
            point.location.span
        );
    }

    #[test]
    fn a_site_codegraph_left_unresolved_parks_with_the_prefix_and_never_binds_by_name() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = config(tmp.path());
        let mut store = SqliteStore::open(tmp.path().join("g.db")).unwrap();
        index(&mut store, &fixture_root(), Some(&cfg), Some(FIXTURE_SQL));
        let parked = store
            .unresolved_refs_for_name(&format!("{CODEGRAPH_REF_PREFIX}trim"))
            .unwrap();
        assert_eq!(parked.len(), 1, "{parked:?}");
        assert_eq!(parked[0].location.file, "src/svc.ts");
        // A second, unchanged run re-extracts nothing and back-fill binds nothing new.
        let before = store.all_edges().unwrap().len();
        index(&mut store, &fixture_root(), Some(&cfg), Some(FIXTURE_SQL));
        assert_eq!(store.all_edges().unwrap().len(), before);
        assert_eq!(
            store
                .unresolved_refs_for_name(&format!("{CODEGRAPH_REF_PREFIX}trim"))
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn no_production_resolver_binds_a_codegraph_parked_ref() {
        use wicked_estate_core::Resolver;
        let file = "src/a.ts";
        let target = Node::new(
            SymbolId("ts-typescript . . . src/b/helper().".into()),
            NodeKind::Function,
            "helper",
            Language::new("typescript"),
            Location::new("src/b.ts", Span::ZERO),
        );
        let mut mem = wicked_estate_store::MemStore::new();
        wicked_estate_core::GraphWrite::upsert_nodes(&mut mem, &[target]).unwrap();
        let index = crate::InMemoryIndex::build(&mem, None).unwrap();
        let r = UnresolvedRef {
            from: Symbol::file(file).id(),
            raw_name: format!("{CODEGRAPH_REF_PREFIX}helper"),
            kind: EdgeKind::Calls,
            location: Location::new(file, Span::ZERO),
            hints: Default::default(),
        };
        let relative = wicked_estate_resolve::RelativeImportResolver::new(None);
        let resolvers: &[&dyn Resolver] = &[
            &wicked_estate_resolve::NameResolver,
            &wicked_estate_resolve::ScopedNameResolver,
            &wicked_estate_resolve::ImportMapResolver,
            &relative,
            &wicked_estate_resolve::InfraResolver,
            &wicked_estate_resolve::RulesBridgeResolver,
            &wicked_estate_resolve::DynamicCallResolver,
            &wicked_estate_resolve::ApexlangRefResolver,
        ];
        for resolver in resolvers {
            assert!(
                resolver
                    .resolve(std::slice::from_ref(&r), &index)
                    .unwrap()
                    .is_empty(),
                "{} bound a codegraph-parked ref",
                resolver.id()
            );
        }
    }

    #[test]
    fn a_file_codegraph_reports_errors_for_keeps_estates_pipeline() {
        // The plan-v2-r2 probe: a file grown past 1 MiB keeps its `files` row, zero nodes and a
        // `size_exceeded` error after a successful sync.
        let sql = format!(
            "{FIXTURE_SQL}\nUPDATE files SET errors = '[{{\"message\":\"too big\",\"severity\":\"error\",\"code\":\"size_exceeded\"}}]', node_count = 0 WHERE path = 'src/svc.ts';\n\
             DELETE FROM edges WHERE source IN (SELECT id FROM nodes WHERE file_path = 'src/svc.ts');\n\
             DELETE FROM unresolved_refs WHERE file_path = 'src/svc.ts';\n\
             DELETE FROM nodes WHERE file_path = 'src/svc.ts';"
        );
        let tmp = tempfile::tempdir().unwrap();
        let cfg = config(tmp.path());
        let mut store = SqliteStore::open(tmp.path().join("g.db")).unwrap();
        index(&mut store, &fixture_root(), Some(&cfg), Some(&sql));
        let calls = edges(&store, EdgeKind::Calls);
        let get2 = calls_from(&calls, "ts-typescript . . . src/svc/UserService#get2().");
        assert!(
            get2.iter()
                .any(|(_, t, by)| t == GET && !by.starts_with("codegraph:")),
            "svc.ts keeps estate's own resolution: {get2:?}"
        );
        assert!(
            calls
                .iter()
                .all(|(s, _, by)| !s.contains("src/svc/") || !by.starts_with("codegraph:")),
            "no codegraph edge sourced in the skipped file"
        );
        // The other files still take codegraph's facts.
        assert!(calls.iter().any(|(_, _, by)| by.starts_with("codegraph:")));
    }

    fn try_index(
        store: &mut SqliteStore,
        root: &Path,
        cfg: Option<&CodegraphConfig>,
        sql: Option<&str>,
    ) -> wicked_estate_core::Result<()> {
        TEST_DATABASE_SQL.with(|t| *t.borrow_mut() = sql.map(str::to_string));
        let out = crate::index_path_with(store, root, None, cfg).map(|_| ());
        TEST_DATABASE_SQL.with(|t| *t.borrow_mut() = None);
        out
    }

    #[test]
    fn a_failed_run_keeps_the_last_good_graph_and_only_switching_off_hands_files_back() {
        // Coord r2 F3 (W12): one failed run must not move the whole repo to the other producer
        // (that deletes every minted node and leaves knowledge links dangling).
        let tmp = tempfile::tempdir().unwrap();
        let cfg = config(tmp.path());
        let mut store = SqliteStore::open(tmp.path().join("g.db")).unwrap();
        index(&mut store, &fixture_root(), Some(&cfg), Some(FIXTURE_SQL));
        let fingerprints = store.meta_get_key(FINGERPRINTS_META);
        assert!(fingerprints.as_deref().is_some_and(|v| !v.is_empty()));
        let point = "ts-java . . . src/p/Shapes/Shapes#Point#";
        let graph = |store: &SqliteStore| {
            let mut nodes: Vec<String> = store
                .all_nodes()
                .unwrap()
                .into_iter()
                .map(|n| n.symbol.0)
                .collect();
            nodes.sort();
            (nodes, edges(store, EdgeKind::Calls))
        };
        let before = graph(&store);
        assert!(before.0.iter().any(|n| n == point));
        // Codegraph fails with codegraph state in the store: the index stops, loudly, and the
        // graph is the last good one.
        let err = try_index(&mut store, &fixture_root(), Some(&cfg), Some("FAIL")).unwrap_err();
        assert!(err.to_string().contains("CODEGRAPH-FAILED"), "{err}");
        assert_eq!(graph(&store), before);
        assert_eq!(store.meta_get_key(FINGERPRINTS_META), fingerprints);
        // An explicit switch-off hands every file back to estate's resolvers, once.
        index(&mut store, &fixture_root(), None, None);
        let calls = edges(&store, EdgeKind::Calls);
        assert!(!calls.is_empty());
        assert!(
            calls.iter().all(|(_, _, by)| !by.starts_with("codegraph:")),
            "{calls:?}"
        );
        assert!(!graph(&store).0.iter().any(|n| n == point));
        assert_eq!(store.meta_get_key(FINGERPRINTS_META).as_deref(), Some(""));
        // With no codegraph state stored, a failed run falls back to estate's pipeline.
        index(&mut store, &fixture_root(), Some(&cfg), Some("FAIL"));
        assert!(
            edges(&store, EdgeKind::Calls)
                .iter()
                .all(|(_, _, by)| !by.starts_with("codegraph:"))
        );
    }

    const MINTED_POINT: &str = "ts-java . . . src/p/Shapes/Shapes#Point#";

    /// The nodes codegraph minted in the files `file` accepts.
    fn minted_in(store: &SqliteStore, file: impl Fn(&str) -> bool) -> usize {
        store
            .all_nodes()
            .unwrap()
            .iter()
            .filter(|n| {
                file(&n.location.file)
                    && n.metadata.get("origin").and_then(|v| v.as_str()) == Some("codegraph")
            })
            .count()
    }

    fn holds_point(store: &SqliteStore) -> bool {
        store
            .all_nodes()
            .unwrap()
            .iter()
            .any(|n| n.symbol.0 == MINTED_POINT)
    }

    /// A scratch xedge.db and its open writer, holding one memory `about` link on `Point`.
    fn xedge_about_point(tmp: &Path) -> (String, wicked_estate_overlay::XedgeStore) {
        let path = tmp.join("xedge.db").to_string_lossy().into_owned();
        let x = wicked_estate_overlay::XedgeStore::open(&path).unwrap();
        x.put_edge(&wicked_estate_overlay::XEdge::about(
            "mem-597",
            MINTED_POINT,
            1,
        ))
        .unwrap();
        (path, x)
    }

    /// Index the fixture repo with `xedge` as the run's xedge.db; the run's `CODEGRAPH-OFF`
    /// report, if any.
    fn index_reporting(
        store: &mut SqliteStore,
        cfg: Option<&CodegraphConfig>,
        sql: Option<&str>,
        xedge: &str,
    ) -> Option<crate::MintedReport> {
        index_root_reporting(store, &fixture_root(), cfg, sql, xedge)
    }

    /// [`index_reporting`] for the repo at `root`.
    fn index_root_reporting(
        store: &mut SqliteStore,
        root: &Path,
        cfg: Option<&CodegraphConfig>,
        sql: Option<&str>,
        xedge: &str,
    ) -> Option<crate::MintedReport> {
        crate::TEST_XEDGE_DB.with(|t| *t.borrow_mut() = Some(xedge.to_string()));
        crate::LAST_MINTED_REPORT.with(|r| *r.borrow_mut() = None);
        index(store, root, cfg, sql);
        crate::TEST_XEDGE_DB.with(|t| *t.borrow_mut() = None);
        crate::LAST_MINTED_REPORT.with(|r| r.borrow_mut().take())
    }

    #[test]
    fn switching_off_names_a_minted_node_an_xedge_links_to_597() {
        // A knowledge or memory `about` link lives in xedge.db, not the graph: the report must
        // count it, and read the file without changing it. The writer stays open, so the link
        // sits uncheckpointed in its WAL, as under a running MCP server.
        let tmp = tempfile::tempdir().unwrap();
        let cfg = config(tmp.path());
        let mut store = SqliteStore::open(tmp.path().join("g.db")).unwrap();
        index(&mut store, &fixture_root(), Some(&cfg), Some(FIXTURE_SQL));
        let minted = minted_in(&store, |_| true);
        assert!(minted > 0);
        let (xedge, writer) = xedge_about_point(tmp.path());
        let before = std::fs::read(&xedge).unwrap();
        let report = index_reporting(&mut store, None, None, &xedge).expect("a report");
        assert_eq!(report.minted, minted, "{report:?}");
        assert_eq!(report.linked, vec![MINTED_POINT.to_string()], "{report:?}");
        assert!(
            report.line.ends_with(&format!(": {MINTED_POINT}")),
            "{report:?}"
        );
        assert_eq!(std::fs::read(&xedge).unwrap(), before, "xedge.db unchanged");
        assert_eq!(writer.len().unwrap(), 1);
        assert!(!holds_point(&store));
        // Outside tests the run reads the xedge.db the MCP server opens.
        let env = |vars: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                vars.iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| v.to_string())
            }
        };
        let resolve = |vars| crate::xedge_db_path(env(vars));
        assert_eq!(
            resolve(&[("WICKED_XEDGE_DB", "/x/a.db"), ("WICKED_HOME", "/w")]),
            "/x/a.db"
        );
        assert_eq!(
            resolve(&[("WICKED_HOME", "/w"), ("HOME", "/h")]),
            "/w/xedge.db"
        );
        assert_eq!(resolve(&[("HOME", "/h")]), "/h/.wicked/xedge.db");
        assert_eq!(resolve(&[]), ".wicked/xedge.db");
    }

    /// estate#763: codegraph still answers for the file, but a definition's minted id changed (an
    /// id rule corrected in estate does this; here codegraph names it differently). The saved
    /// link that points at the old id is named. An id minted again unchanged is not.
    #[test]
    fn a_saved_link_to_a_minted_id_that_changed_is_reported_763() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = config(tmp.path());
        let mut store = SqliteStore::open(tmp.path().join("g.db")).unwrap();
        index(&mut store, &fixture_root(), Some(&cfg), Some(FIXTURE_SQL));
        assert!(holds_point(&store));
        let (xedge, _writer) = xedge_about_point(tmp.path());
        let stale_after = |store: &mut SqliteStore, sql: &str| -> Vec<String> {
            crate::LAST_STALE_LINKS.with(|l| l.borrow_mut().clear());
            assert!(index_reporting(store, Some(&cfg), Some(sql), &xedge).is_none());
            crate::LAST_STALE_LINKS.with(|l| l.borrow().clone())
        };
        // The file is mapped again (one fact more), and `Point` keeps its id.
        let same_id = format!(
            "{FIXTURE_SQL}\nINSERT INTO unresolved_refs SELECT 9763, from_node_id, 'other', \
             reference_kind, line, col, NULL, file_path, language, status, 'other' \
             FROM unresolved_refs WHERE id = 5;"
        );
        assert_eq!(stale_after(&mut store, &same_id), Vec::<String>::new());
        assert!(holds_point(&store));
        let renamed = format!(
            "{FIXTURE_SQL}\nUPDATE nodes SET name = 'Spot', qualified_name = 'p::Shapes::Spot' \
             WHERE file_path = 'src/p/Shapes.java' AND kind = 'class' AND name = 'Point';"
        );
        assert_eq!(stale_after(&mut store, &renamed), [MINTED_POINT]);
        assert!(!holds_point(&store));
    }

    #[test]
    fn a_file_that_falls_back_reports_its_minted_nodes_597() {
        // A per-file Ok-to-Skipped flip drops the file's minted nodes as a switch-off does. With
        // no xedge.db at the resolved path, none is created.
        let tmp = tempfile::tempdir().unwrap();
        let cfg = config(tmp.path());
        let mut store = SqliteStore::open(tmp.path().join("g.db")).unwrap();
        index(&mut store, &fixture_root(), Some(&cfg), Some(FIXTURE_SQL));
        let minted = minted_in(&store, |f| f == "src/p/Shapes.java");
        assert!(minted > 0);
        let fell_back = format!(
            "{FIXTURE_SQL}\nUPDATE files SET errors = '[{{\"message\":\"too big\",\"severity\":\"error\",\"code\":\"size_exceeded\"}}]', node_count = 0 WHERE path = 'src/p/Shapes.java';"
        );
        let missing = tmp.path().join("absent").join("xedge.db");
        let report = index_reporting(
            &mut store,
            Some(&cfg),
            Some(&fell_back),
            &missing.to_string_lossy(),
        )
        .expect("a report");
        assert_eq!(report.minted, minted, "{report:?}");
        assert_eq!(report.files, 1, "{report:?}");
        assert!(report.linked.is_empty(), "{report:?}");
        assert!(!missing.exists() && !missing.parent().unwrap().exists());
        assert!(!holds_point(&store));
    }

    /// estate#656 (1): a file codegraph answered last run that falls back at mapping time
    /// (`no-defs` here: codegraph now finds no definition where estate finds some) loses its
    /// minted nodes. That happens after `CODEGRAPH-OFF` was decided, so the loss went unreported
    /// and the stored verdict still said `ok`. The report names the linked node, and the
    /// fingerprint records the fallback.
    #[test]
    fn a_file_that_falls_back_at_mapping_time_reports_its_minted_nodes_656() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = config(tmp.path());
        let mut store = SqliteStore::open(tmp.path().join("g.db")).unwrap();
        index(&mut store, &fixture_root(), Some(&cfg), Some(FIXTURE_SQL));
        let minted = minted_in(&store, |f| f == "src/p/Shapes.java");
        assert!(minted > 0);
        let (xedge, writer) = xedge_about_point(tmp.path());
        let no_defs = format!(
            "{FIXTURE_SQL}\n\
             DELETE FROM edges WHERE source IN (SELECT id FROM nodes WHERE file_path = 'src/p/Shapes.java') \
             OR target IN (SELECT id FROM nodes WHERE file_path = 'src/p/Shapes.java');\n\
             DELETE FROM unresolved_refs WHERE file_path = 'src/p/Shapes.java';\n\
             DELETE FROM nodes WHERE file_path = 'src/p/Shapes.java' AND kind <> 'file';"
        );
        let report = index_reporting(&mut store, Some(&cfg), Some(&no_defs), &xedge)
            .expect("a CODEGRAPH-OFF report for the late fallback");
        drop(writer);
        assert_eq!(report.minted, minted, "{report:?}");
        assert_eq!(report.files, 1, "{report:?}");
        assert_eq!(report.linked, vec![MINTED_POINT.to_string()], "{report:?}");
        assert!(!holds_point(&store));
        let fps = parse_fingerprints(store.meta_get_key(FINGERPRINTS_META).as_deref());
        assert!(
            fps.get("src/p/Shapes.java")
                .is_some_and(|fp| fp.starts_with("skipped:no-defs|")),
            "{fps:?}"
        );
    }

    /// estate#656 (2): the no-change early return skipped the codegraph meta. Switching off an
    /// unchanged repo whose stored verdicts are all skipped forced no file, so the run returned
    /// early and kept the old fingerprints; a later failed `--codegraph` run then reported
    /// `CODEGRAPH-FAILED` as if codegraph's facts were live. The switch-off clears them.
    #[test]
    fn switching_off_an_unchanged_repo_clears_the_fingerprints_656() {
        let all_skipped = format!(
            "{FIXTURE_SQL}\nUPDATE files SET errors = '[{{\"message\":\"too big\",\"severity\":\"error\",\"code\":\"size_exceeded\"}}]', node_count = 0;"
        );
        let tmp = tempfile::tempdir().unwrap();
        let cfg = config(tmp.path());
        let mut store = SqliteStore::open(tmp.path().join("g.db")).unwrap();
        index(&mut store, &fixture_root(), Some(&cfg), Some(&all_skipped));
        let fps = parse_fingerprints(store.meta_get_key(FINGERPRINTS_META).as_deref());
        assert!(
            !fps.is_empty() && fps.values().all(|fp| fp.starts_with("skipped:")),
            "{fps:?}"
        );
        index(&mut store, &fixture_root(), None, None);
        assert_eq!(
            store
                .meta_get_key(FINGERPRINTS_META)
                .as_deref()
                .unwrap_or(""),
            "",
            "codegraph is off: no fingerprints stay"
        );
    }

    /// `path` as an SQLite `file:` URI, on Windows too (`file:///C:/...`).
    fn file_uri(path: &str) -> String {
        let p = path.replace('\\', "/");
        let lead = if p.starts_with('/') { "" } else { "/" };
        format!("file://{lead}{p}")
    }

    #[test]
    fn narrowing_the_languages_reports_the_minted_nodes_that_leave_597() {
        // The only outside link is a knowledge shape's typed link, and the MCP's xedge.db is
        // named by a `file:` URI.
        let tmp = tempfile::tempdir().unwrap();
        let cfg = config(tmp.path());
        let mut store = SqliteStore::open(tmp.path().join("g.db")).unwrap();
        index(&mut store, &fixture_root(), Some(&cfg), Some(FIXTURE_SQL));
        let minted = minted_in(&store, |f| f.ends_with(".java"));
        assert!(minted > 0);
        let path = tmp.path().join("xedge.db").to_string_lossy().into_owned();
        let x = wicked_estate_overlay::XedgeStore::open(&path).unwrap();
        x.put_typed(&wicked_estate_overlay::TypedXEdge {
            source: wicked_estate_overlay::Endpoint::new("knowledge", "shape-597", 0),
            target: wicked_estate_overlay::Endpoint::new("estate", MINTED_POINT, 1),
            rel: "describes".into(),
            owner: "shape-597".into(),
            confidence: 1.0,
            meta: "{}".into(),
        })
        .unwrap();
        drop(x);
        let ts_only = CodegraphConfig {
            languages: vec!["typescript".into()],
            ..config(tmp.path())
        };
        let report = index_reporting(
            &mut store,
            Some(&ts_only),
            Some(FIXTURE_SQL),
            &file_uri(&path),
        )
        .expect("a report");
        assert_eq!(report.minted, minted, "{report:?}");
        assert_eq!(report.linked, vec![MINTED_POINT.to_string()], "{report:?}");
        assert!(!holds_point(&store));
    }

    /// The fixture's `src/lib/util.ts` grown past codegraph's cap (`size_exceeded`, no nodes):
    /// the file falls back to estate's pipeline while its callers stay codegraph's.
    fn lib_util_fell_back_sql() -> String {
        format!(
            "{FIXTURE_SQL}\nUPDATE files SET errors = '[{{\"message\":\"too big\",\"severity\":\"error\",\"code\":\"size_exceeded\"}}]', node_count = 0 WHERE path = 'src/lib/util.ts';\n\
             DELETE FROM edges WHERE source IN (SELECT id FROM nodes WHERE file_path = 'src/lib/util.ts') OR target IN (SELECT id FROM nodes WHERE file_path = 'src/lib/util.ts');\n\
             DELETE FROM unresolved_refs WHERE file_path = 'src/lib/util.ts';\n\
             DELETE FROM nodes WHERE file_path = 'src/lib/util.ts';"
        )
    }

    /// A copy of the fixture repo under `tmp`, for a test that edits a source.
    fn fixture_copy(tmp: &Path) -> PathBuf {
        fn copy(from: &Path, to: &Path) {
            std::fs::create_dir_all(to).unwrap();
            for e in std::fs::read_dir(from).unwrap() {
                let e = e.unwrap();
                if e.file_type().unwrap().is_dir() {
                    copy(&e.path(), &to.join(e.file_name()));
                } else {
                    std::fs::copy(e.path(), to.join(e.file_name())).unwrap();
                }
            }
        }
        let root = tmp.join("repo");
        copy(&fixture_root(), &root);
        root
    }

    #[test]
    fn callers_of_a_file_that_fell_back_keep_their_edges_into_it() {
        // Coord r2 F1 (W16): src/lib/util.ts fell back. Its caller src/svc.ts is still
        // codegraph's; the call to helper binds into the fallen back file through estate's
        // resolvers, on the evidence estate main uses: a relative import (estate#594: never on a
        // uniqueness the fall-through manufactured by hiding the decoy).
        let tmp = tempfile::tempdir().unwrap();
        let root = fixture_copy(tmp.path());
        let svc = std::fs::read_to_string(root.join("src/svc.ts")).unwrap();
        std::fs::write(
            root.join("src/svc.ts"),
            svc.replace("'@lib/util'", "'./lib/util'"),
        )
        .unwrap();
        let cfg = config(tmp.path());
        let mut store = SqliteStore::open(tmp.path().join("g.db")).unwrap();
        index(
            &mut store,
            &root,
            Some(&cfg),
            Some(&lib_util_fell_back_sql()),
        );
        let calls = edges(&store, EdgeKind::Calls);
        let from_get = calls_from(&calls, GET);
        assert!(
            from_get
                .iter()
                .any(|(_, t, by)| t == LIB_HELPER && !by.starts_with("codegraph:")),
            "get() keeps its call into the fallen-back file: {from_get:?}"
        );
        assert!(
            !from_get.iter().any(|(_, t, _)| t == DECOY_HELPER),
            "{from_get:?}"
        );
        assert!(
            store
                .unresolved_refs_for_name(&format!("{CODEGRAPH_REF_PREFIX}helper"))
                .unwrap()
                .is_empty()
        );
    }

    /// estate#654: the resolution index was built from the store before `id_map` minted this
    /// run's nodes, so on the run that mints them (the first, and any that re-extracts the file)
    /// the fall-through did not see them. A codegraph-unbound call named like a minted definition
    /// and like one definition in a fallen-back file bound into the fallen-back file; the next
    /// run, with the minted node stored, found the name ambiguous and parked the call. The run
    /// that mints must see what a later run sees.
    #[test]
    fn a_minted_definition_is_a_fall_through_candidate_on_the_run_that_mints_it_654() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fixture_copy(tmp.path());
        let edit = |path: &str, from: &str, to: &str| {
            let p = root.join(path);
            let s = std::fs::read_to_string(&p).unwrap();
            assert!(s.contains(from), "{path} holds {from:?}");
            std::fs::write(&p, s.replacen(from, to, 1)).unwrap();
        };
        // A call codegraph has no site for (the recording predates it), after the `helper` and
        // `trim` sites so their columns stay.
        edit(
            "src/svc.ts",
            "return helper(id).trim(); }",
            "return helper(id).trim() + assist(id); }",
        );
        // The fallen-back file's own `assist`, estate's node.
        let lib = root.join("src/lib/util.ts");
        let mut text = std::fs::read_to_string(&lib).unwrap();
        text.push_str("export function assist(s: string): string { return s; }\n");
        std::fs::write(&lib, text).unwrap();
        // A definition only codegraph has, in the codegraph file src/util.ts: it is minted.
        let sql = format!(
            "{}\nINSERT INTO nodes VALUES('function:synthetic-assist','function','assist','assist',\
             'src/util.ts','typescript',3,3,0,40,NULL,'(s: string): string',NULL,1,0,0,0,NULL,NULL,\
             NULL,0);",
            lib_util_fell_back_sql()
        );
        let cfg = config(tmp.path());
        let mut store = SqliteStore::open(tmp.path().join("g.db")).unwrap();
        index(&mut store, &root, Some(&cfg), Some(&sql));
        assert!(
            store.all_nodes().unwrap().iter().any(|n| {
                n.location.file == "src/util.ts"
                    && n.name == "assist"
                    && n.metadata.get("origin").and_then(|v| v.as_str()) == Some("codegraph")
            }),
            "util.ts's assist is minted"
        );
        let calls = edges(&store, EdgeKind::Calls);
        let from_get = calls_from(&calls, GET);
        assert!(
            !from_get.iter().any(|(_, t, _)| t.ends_with("/assist().")),
            "two definitions named assist: the call binds neither: {from_get:?}"
        );
        let parked = store
            .unresolved_refs_for_name(&format!("{CODEGRAPH_REF_PREFIX}assist"))
            .unwrap();
        assert!(
            parked.iter().any(|r| r.from.0 == GET),
            "the call parks, as it does on a later run: {parked:?}"
        );
    }

    /// #659 round 1 (codex F2): a ref parked on an earlier run, in a file this run does not
    /// extract, is re-tried by the backfill for every new definition's name. A definition this
    /// run mints is new too: the parked call binds it, as a full index would.
    #[test]
    fn a_parked_call_binds_a_definition_minted_on_a_later_run_654() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fixture_copy(tmp.path());
        // The fallen-back file calls `assist`, which nothing defines yet: the call parks.
        let lib = root.join("src/lib/util.ts");
        let mut text = std::fs::read_to_string(&lib).unwrap();
        text.push_str("export function useAssist(s: string): string { return assist(s); }\n");
        std::fs::write(&lib, text).unwrap();
        let cfg = config(tmp.path());
        let mut store = SqliteStore::open(tmp.path().join("g.db")).unwrap();
        index(
            &mut store,
            &root,
            Some(&cfg),
            Some(&lib_util_fell_back_sql()),
        );
        let from_lib = |store: &SqliteStore| {
            store
                .unresolved_refs_for_name("assist")
                .unwrap()
                .into_iter()
                .filter(|r| r.location.file == "src/lib/util.ts")
                .count()
        };
        assert_eq!(
            from_lib(&store),
            1,
            "the call parks while nothing defines assist"
        );
        // The next run re-extracts src/util.ts, where codegraph now has an `assist` estate's
        // extractor does not: it is minted. src/lib/util.ts is unchanged.
        let util = root.join("src/util.ts");
        let mut text = std::fs::read_to_string(&util).unwrap();
        text.push_str("// touched\n");
        std::fs::write(&util, text).unwrap();
        let sql = format!(
            "{}\nINSERT INTO nodes VALUES('function:synthetic-assist','function','assist','assist',\
             'src/util.ts','typescript',3,3,0,40,NULL,'(s: string): string',NULL,1,0,0,0,NULL,NULL,\
             NULL,0);",
            lib_util_fell_back_sql()
        );
        index(&mut store, &root, Some(&cfg), Some(&sql));
        let minted: Vec<String> = store
            .all_nodes()
            .unwrap()
            .into_iter()
            .filter(|n| {
                n.location.file == "src/util.ts"
                    && n.name == "assist"
                    && n.metadata.get("origin").and_then(|v| v.as_str()) == Some("codegraph")
            })
            .map(|n| n.symbol.0)
            .collect();
        assert_eq!(minted.len(), 1, "util.ts's assist is minted");
        let bound = store
            .all_edges()
            .unwrap()
            .into_iter()
            .filter(|e| {
                e.kind == EdgeKind::Calls
                    && e.source.0.ends_with("/useAssist().")
                    && e.target.0 == minted[0]
            })
            .count();
        assert_eq!(bound, 1, "the parked call binds the minted assist");
        assert_eq!(from_lib(&store), 0, "and is no longer parked");
    }

    /// estate#660: an unchanged caller bound by name to the fallen-back file's `assist` loses
    /// that bind when a later run mints a second `assist` in a codegraph file, as a full index
    /// of the same tree finds two candidates and parks the call (the #654 test above). The
    /// homonym pass re-extracts the caller only for names estate's extractions gained or lost;
    /// a definition codegraph mints is a gained name too.
    #[test]
    fn a_minted_homonym_unbinds_an_unchanged_callers_name_bound_call_660() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fixture_copy(tmp.path());
        let edit = |path: &str, from: &str, to: &str| {
            let p = root.join(path);
            let s = std::fs::read_to_string(&p).unwrap();
            assert!(s.contains(from), "{path} holds {from:?}");
            std::fs::write(&p, s.replacen(from, to, 1)).unwrap();
        };
        edit(
            "src/svc.ts",
            "return helper(id).trim(); }",
            "return helper(id).trim() + assist(id); }",
        );
        let lib = root.join("src/lib/util.ts");
        let mut text = std::fs::read_to_string(&lib).unwrap();
        text.push_str("export function assist(s: string): string { return s; }\n");
        std::fs::write(&lib, text).unwrap();
        let cfg = config(tmp.path());
        let mut store = SqliteStore::open(tmp.path().join("g.db")).unwrap();
        index(
            &mut store,
            &root,
            Some(&cfg),
            Some(&lib_util_fell_back_sql()),
        );
        let lib_assist = "ts-typescript . . . src/lib/util/assist().";
        let calls = edges(&store, EdgeKind::Calls);
        assert!(
            calls_from(&calls, GET)
                .iter()
                .any(|(_, t, _)| t == lib_assist),
            "one assist: the call binds it by name: {:?}",
            calls_from(&calls, GET)
        );
        // The next run changes only src/util.ts, where codegraph now has an `assist` estate's
        // extractor does not: it is minted. svc.ts is unchanged.
        let util = root.join("src/util.ts");
        let mut text = std::fs::read_to_string(&util).unwrap();
        text.push_str("// touched\n");
        std::fs::write(&util, text).unwrap();
        let sql = format!(
            "{}\nINSERT INTO nodes VALUES('function:synthetic-assist','function','assist','assist',\
             'src/util.ts','typescript',3,3,0,40,NULL,'(s: string): string',NULL,1,0,0,0,NULL,NULL,\
             NULL,0);",
            lib_util_fell_back_sql()
        );
        index(&mut store, &root, Some(&cfg), Some(&sql));
        assert!(
            store.all_nodes().unwrap().iter().any(|n| {
                n.location.file == "src/util.ts"
                    && n.name == "assist"
                    && n.metadata.get("origin").and_then(|v| v.as_str()) == Some("codegraph")
            }),
            "util.ts's assist is minted"
        );
        let calls = edges(&store, EdgeKind::Calls);
        let from_get = calls_from(&calls, GET);
        assert!(
            !from_get.iter().any(|(_, t, _)| t.ends_with("/assist().")),
            "two definitions named assist: the call binds neither, as on a full index: {from_get:?}"
        );
        let parked = store
            .unresolved_refs_for_name(&format!("{CODEGRAPH_REF_PREFIX}assist"))
            .unwrap();
        assert!(
            parked.iter().any(|r| r.from.0 == GET),
            "the call parks: {parked:?}"
        );
        // #668 round 1: the next edit to src/util.ts mints the same assist again. It is
        // neither gained nor lost, so no caller is re-extracted for it.
        let mut text = std::fs::read_to_string(&util).unwrap();
        text.push_str("// touched again\n");
        std::fs::write(&util, text).unwrap();
        crate::TEST_REBIND_FILES.with(|count| count.set(0));
        index(&mut store, &root, Some(&cfg), Some(&sql));
        assert_eq!(
            crate::TEST_REBIND_FILES.with(|count| count.get()),
            0,
            "an unchanged re-mint re-extracts no caller"
        );
        let calls = edges(&store, EdgeKind::Calls);
        assert!(
            !calls_from(&calls, GET)
                .iter()
                .any(|(_, t, _)| t.ends_with("/assist().")),
            "the call stays parked"
        );
    }

    /// #668 codex-check: a definition minted again under the same name but as another kind is
    /// a gained candidate for callers that filter by kind. A type alias `assist` is no call
    /// target, so the call binds the fallen-back file's function; when the next run mints a
    /// function `assist` there instead, the call has two callable candidates and parks.
    #[test]
    fn a_minted_homonym_that_changes_kind_unbinds_the_call_668() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fixture_copy(tmp.path());
        let svc = root.join("src/svc.ts");
        let text = std::fs::read_to_string(&svc).unwrap();
        let from = "return helper(id).trim(); }";
        assert!(text.contains(from));
        std::fs::write(
            &svc,
            text.replacen(from, "return helper(id).trim() + assist(id); }", 1),
        )
        .unwrap();
        let lib = root.join("src/lib/util.ts");
        let mut text = std::fs::read_to_string(&lib).unwrap();
        text.push_str("export function assist(s: string): string { return s; }\n");
        std::fs::write(&lib, text).unwrap();
        let cfg = config(tmp.path());
        let mut store = SqliteStore::open(tmp.path().join("g.db")).unwrap();
        index(
            &mut store,
            &root,
            Some(&cfg),
            Some(&lib_util_fell_back_sql()),
        );
        let util = root.join("src/util.ts");
        let synthetic = |kind: &str| {
            format!(
                "{}\nINSERT INTO nodes VALUES('{kind}:synthetic-assist','{kind}','assist','assist',\
                 'src/util.ts','typescript',3,3,0,40,NULL,NULL,NULL,1,0,0,0,NULL,NULL,NULL,0);",
                lib_util_fell_back_sql()
            )
        };
        let lib_assist = "ts-typescript . . . src/lib/util/assist().";
        // Run 2: util.ts mints a type alias named assist; the call still binds the function.
        let mut text = std::fs::read_to_string(&util).unwrap();
        text.push_str("// touched\n");
        std::fs::write(&util, &text).unwrap();
        index(
            &mut store,
            &root,
            Some(&cfg),
            Some(&synthetic("type_alias")),
        );
        let calls = edges(&store, EdgeKind::Calls);
        assert!(
            calls_from(&calls, GET)
                .iter()
                .any(|(_, t, _)| t == lib_assist),
            "a type alias is no call target: {:?}",
            calls_from(&calls, GET)
        );
        // Run 3: util.ts mints a function named assist in its place.
        text.push_str("// touched again\n");
        std::fs::write(&util, &text).unwrap();
        index(&mut store, &root, Some(&cfg), Some(&synthetic("function")));
        let calls = edges(&store, EdgeKind::Calls);
        let from_get = calls_from(&calls, GET);
        assert!(
            !from_get.iter().any(|(_, t, _)| t.ends_with("/assist().")),
            "two functions named assist: the call binds neither, as on a full index: {from_get:?}"
        );
    }

    /// #668 codex-check v2: a type alias and a class get the same minted id (both take the
    /// Type suffix), but resolvers admit them differently. A definition minted again under the
    /// same id as another kind is a gained candidate, so its name's bound callers are
    /// re-extracted.
    #[test]
    fn a_same_id_re_mint_of_another_kind_re_extracts_the_names_callers_668() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fixture_copy(tmp.path());
        let svc = root.join("src/svc.ts");
        let text = std::fs::read_to_string(&svc).unwrap();
        let from = "return helper(id).trim(); }";
        assert!(text.contains(from));
        std::fs::write(
            &svc,
            text.replacen(from, "return helper(id).trim() + assist(id); }", 1),
        )
        .unwrap();
        let lib = root.join("src/lib/util.ts");
        let mut text = std::fs::read_to_string(&lib).unwrap();
        text.push_str("export function assist(s: string): string { return s; }\n");
        std::fs::write(&lib, text).unwrap();
        let cfg = config(tmp.path());
        let mut store = SqliteStore::open(tmp.path().join("g.db")).unwrap();
        index(
            &mut store,
            &root,
            Some(&cfg),
            Some(&lib_util_fell_back_sql()),
        );
        let util = root.join("src/util.ts");
        let synthetic = |kind: &str| {
            format!(
                "{}\nINSERT INTO nodes VALUES('{kind}:synthetic-assist','{kind}','assist','assist',\
                 'src/util.ts','typescript',3,3,0,40,NULL,NULL,NULL,1,0,0,0,NULL,NULL,NULL,0);",
                lib_util_fell_back_sql()
            )
        };
        let minted = |store: &SqliteStore| -> Vec<(String, NodeKind)> {
            store
                .all_nodes()
                .unwrap()
                .into_iter()
                .filter(|n| {
                    n.location.file == "src/util.ts"
                        && n.name == "assist"
                        && n.metadata.get("origin").and_then(|v| v.as_str()) == Some("codegraph")
                })
                .map(|n| (n.symbol.0, n.kind))
                .collect()
        };
        let mut text = std::fs::read_to_string(&util).unwrap();
        text.push_str("// touched\n");
        std::fs::write(&util, &text).unwrap();
        index(
            &mut store,
            &root,
            Some(&cfg),
            Some(&synthetic("type_alias")),
        );
        let alias = minted(&store);
        assert_eq!(alias.len(), 1, "{alias:?}");
        text.push_str("// touched again\n");
        std::fs::write(&util, &text).unwrap();
        crate::TEST_REBIND_FILES.with(|count| count.set(0));
        index(&mut store, &root, Some(&cfg), Some(&synthetic("class")));
        let class = minted(&store);
        assert_eq!(class.len(), 1, "{class:?}");
        assert_eq!(class[0].0, alias[0].0, "one minted id for both kinds");
        assert_ne!(class[0].1, alias[0].1);
        assert!(
            crate::TEST_REBIND_FILES.with(|count| count.get()) > 0,
            "the kind changed under one id: assist's bound callers are re-extracted"
        );
    }

    /// #668 codex-check v3 (DES-668, option A): a file saved during the run keeps estate's
    /// pipeline (estate#657), so the definition it minted last run is not minted again. Its
    /// name lost a candidate: the call parked between two `assist`s binds the one left, as a
    /// full index of that state does.
    #[test]
    fn a_re_mint_stopped_by_a_mid_run_save_frees_the_parked_call_668() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fixture_copy(tmp.path());
        let svc = root.join("src/svc.ts");
        let text = std::fs::read_to_string(&svc).unwrap();
        let from = "return helper(id).trim(); }";
        assert!(text.contains(from));
        std::fs::write(
            &svc,
            text.replacen(from, "return helper(id).trim() + assist(id); }", 1),
        )
        .unwrap();
        let lib = root.join("src/lib/util.ts");
        let mut text = std::fs::read_to_string(&lib).unwrap();
        text.push_str("export function assist(s: string): string { return s; }\n");
        std::fs::write(&lib, text).unwrap();
        let util = root.join("src/util.ts");
        let mut text = std::fs::read_to_string(&util).unwrap();
        text.push_str("// touched\n");
        std::fs::write(&util, &text).unwrap();
        let sql = format!(
            "{}\nINSERT INTO nodes VALUES('function:synthetic-assist','function','assist','assist',\
             'src/util.ts','typescript',3,3,0,40,NULL,'(s: string): string',NULL,1,0,0,0,NULL,NULL,\
             NULL,0);",
            lib_util_fell_back_sql()
        );
        let cfg = config(tmp.path());
        let mut store = SqliteStore::open(tmp.path().join("g.db")).unwrap();
        index(&mut store, &root, Some(&cfg), Some(&sql));
        let lib_assist = "ts-typescript . . . src/lib/util/assist().";
        let calls = edges(&store, EdgeKind::Calls);
        assert!(
            !calls_from(&calls, GET)
                .iter()
                .any(|(_, t, _)| t.ends_with("/assist().")),
            "two assists: the call parks"
        );
        // Run 2 edits util.ts, and it is saved again after the mirror read it.
        text.push_str("// edited\n");
        std::fs::write(&util, &text).unwrap();
        let (path, saved) = (util.clone(), format!("{text}// saved mid-run\n"));
        TEST_MIRROR_HOOK.with(|h| {
            *h.borrow_mut() = Some(Box::new(move |now: &str| {
                if now == "after-mirror" {
                    std::fs::write(&path, &saved).unwrap();
                }
            }))
        });
        index(&mut store, &root, Some(&cfg), Some(&sql));
        TEST_MIRROR_HOOK.with(|h| *h.borrow_mut() = None);
        assert!(
            !store.all_nodes().unwrap().iter().any(|n| {
                n.location.file == "src/util.ts"
                    && n.metadata.get("origin").and_then(|v| v.as_str()) == Some("codegraph")
            }),
            "util.ts changed during the run: nothing is minted in it"
        );
        let calls = edges(&store, EdgeKind::Calls);
        assert!(
            calls_from(&calls, GET)
                .iter()
                .any(|(_, t, _)| t == lib_assist),
            "one assist left: the parked call binds it: {:?}",
            calls_from(&calls, GET)
        );
    }

    /// estate#671: a mid-run save (estate#657) in a file the run re-extracts although its bytes
    /// were unchanged when the run classified it. src/util.ts mints `assist`, which src/fmt.ts
    /// (not in codegraph's database) calls by name, and it binds `render` in fmt.ts by name.
    /// `run2` edits another file so that util.ts is re-extracted, and util.ts is saved after the
    /// mirror read it. Re-extracting it would drop the minted `assist` and leave fmt.ts's edge
    /// dangling, to be pruned with nothing parked (codex-check on #689). It is left exactly as
    /// indexed instead, and the next run re-extracts it as a changed file. `caller` is fmt.ts's
    /// function after `run2`. Returns the pass-1 rebind count of run 2.
    fn a_re_extracted_file_saved_mid_run_is_left_for_the_next_run_671(
        run2: impl FnOnce(&Path),
        caller: &str,
    ) -> usize {
        let tmp = tempfile::tempdir().unwrap();
        let root = fixture_copy(tmp.path());
        std::fs::write(
            root.join("src/fmt.ts"),
            "export function render(n: number): string { return assist(String(n)); }\n",
        )
        .unwrap();
        let util = root.join("src/util.ts");
        let mut text = std::fs::read_to_string(&util).unwrap();
        text.push_str("// touched\n");
        text.push_str("export function useRender(n: number): string { return render(n); }\n");
        std::fs::write(&util, &text).unwrap();
        let sql = format!(
            "{}\nINSERT INTO nodes VALUES('function:synthetic-assist','function','assist','assist',\
             'src/util.ts','typescript',3,3,0,40,NULL,'(s: string): string',NULL,1,0,0,0,NULL,NULL,\
             NULL,0);",
            lib_util_fell_back_sql()
        );
        let cfg = config(tmp.path());
        let mut store = SqliteStore::open(tmp.path().join("g.db")).unwrap();
        index(&mut store, &root, Some(&cfg), Some(&sql));
        let minted_assist = |store: &SqliteStore| -> Vec<String> {
            store
                .all_nodes()
                .unwrap()
                .into_iter()
                .filter(|n| {
                    n.location.file == "src/util.ts"
                        && n.name == "assist"
                        && n.metadata.get("origin").and_then(|v| v.as_str()) == Some("codegraph")
                })
                .map(|n| n.symbol.0)
                .collect()
        };
        let assist = minted_assist(&store);
        assert_eq!(assist.len(), 1, "util.ts's assist is minted: {assist:?}");
        let assist = assist[0].clone();
        let binds = |store: &SqliteStore, from: &str, to: &str| {
            edges(store, EdgeKind::Calls)
                .iter()
                .any(|(s, t, _)| s.contains(from) && t == to)
        };
        assert!(
            binds(&store, "src/fmt/render", &assist),
            "fmt.ts's call binds the minted assist by name: {:?}",
            edges(&store, EdgeKind::Calls)
        );
        assert!(
            edges(&store, EdgeKind::Calls)
                .iter()
                .any(|(s, t, by)| s.contains("src/util/useRender")
                    && t.contains("src/fmt/render")
                    && !by.starts_with("codegraph:")),
            "util.ts's call binds render by name"
        );
        let indexed = store.file_digest("src/util.ts").unwrap();
        run2(&root);
        let (path, saved) = (util.clone(), format!("{text}// saved mid-run\n"));
        TEST_MIRROR_HOOK.with(|h| {
            *h.borrow_mut() = Some(Box::new(move |now: &str| {
                if now == "after-mirror" {
                    std::fs::write(&path, &saved).unwrap();
                }
            }))
        });
        crate::TEST_REBIND_FILES.with(|count| count.set(0));
        index(&mut store, &root, Some(&cfg), Some(&sql));
        TEST_MIRROR_HOOK.with(|h| *h.borrow_mut() = None);
        let rebinds = crate::TEST_REBIND_FILES.with(|count| count.get());
        assert_eq!(
            minted_assist(&store),
            std::slice::from_ref(&assist),
            "util.ts changed during the run: it is left as indexed, its minted assist too"
        );
        assert!(
            binds(&store, caller, &assist),
            "the call into util.ts's assist keeps its edge: {:?}",
            edges(&store, EdgeKind::Calls)
        );
        assert_eq!(
            store.file_digest("src/util.ts").unwrap(),
            indexed,
            "util.ts keeps the digest it was indexed with, so the next run re-extracts it"
        );
        // The next run re-extracts util.ts as a changed file; its codegraph facts still mint
        // the same assist.
        index(&mut store, &root, Some(&cfg), Some(&sql));
        assert_ne!(store.file_digest("src/util.ts").unwrap(), indexed);
        assert_eq!(minted_assist(&store), std::slice::from_ref(&assist));
        assert!(
            binds(&store, caller, &assist),
            "{:?}",
            edges(&store, EdgeKind::Calls)
        );
        rebinds
    }

    /// estate#671 as filed: a new `render` elsewhere is a gained candidate, so the homonym pass
    /// re-extracts util.ts in pass 1. fmt.ts is unchanged: only util.ts's staying keeps its edge.
    #[test]
    fn a_rebind_file_saved_mid_run_keeps_what_others_bind_to_671() {
        let rebinds = a_re_extracted_file_saved_mid_run_is_left_for_the_next_run_671(
            |root| {
                std::fs::write(
                    root.join("src/fmt2.ts"),
                    "export function render(n: number): string { return `${n}`; }\n",
                )
                .unwrap();
            },
            "src/fmt/render",
        );
        assert!(
            rebinds > 0,
            "render gained a candidate: util.ts is a rebind file"
        );
    }

    /// The same save in pass 0: renaming `render` changes a callee util.ts calls, so util.ts is
    /// a forced value-flow caller (#220), re-extracted without being in the changed set.
    #[test]
    fn a_forced_caller_saved_mid_run_keeps_what_others_bind_to_671() {
        let rebinds = a_re_extracted_file_saved_mid_run_is_left_for_the_next_run_671(
            |root| {
                std::fs::write(
                    root.join("src/fmt.ts"),
                    "export function rendered(n: number): string { return assist(String(n)); }\n",
                )
                .unwrap();
            },
            "src/fmt/rendered",
        );
        assert_eq!(
            rebinds, 0,
            "util.ts was re-extracted as a forced caller, in pass 0"
        );
    }

    /// estate#661: src/util.ts did not change, but it imports through a barrel that did, so the
    /// run re-extracts it as a changed file. Saved after the mirror read it, it falls back to
    /// estate's pipeline and loses its minted `assist`, which a memory links to. The loss is
    /// reported, though the file was scheduled after codegraph's verdicts were read.
    #[test]
    fn a_barrel_importer_saved_mid_run_reports_its_minted_nodes_661() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fixture_copy(tmp.path());
        std::fs::write(
            root.join("src/fmt.ts"),
            "export function render(n: number): string { return String(n); }\n",
        )
        .unwrap();
        let barrel = root.join("src/bar.ts");
        std::fs::write(&barrel, "export { render } from './fmt';\n").unwrap();
        let util = root.join("src/util.ts");
        let mut text = std::fs::read_to_string(&util).unwrap();
        text.push_str("// touched\nimport { render } from './bar';\n");
        text.push_str("export function useRender(n: number): string { return render(n); }\n");
        std::fs::write(&util, &text).unwrap();
        let sql = format!(
            "{}\nINSERT INTO nodes VALUES('function:synthetic-assist','function','assist','assist',\
             'src/util.ts','typescript',3,3,0,40,NULL,'(s: string): string',NULL,1,0,0,0,NULL,NULL,\
             NULL,0);",
            lib_util_fell_back_sql()
        );
        let cfg = config(tmp.path());
        let mut store = SqliteStore::open(tmp.path().join("g.db")).unwrap();
        index(&mut store, &root, Some(&cfg), Some(&sql));
        let assist: Vec<String> = store
            .all_nodes()
            .unwrap()
            .into_iter()
            .filter(|n| n.location.file == "src/util.ts" && n.name == "assist")
            .map(|n| n.symbol.0)
            .collect();
        assert_eq!(assist.len(), 1, "util.ts's assist is minted: {assist:?}");
        let xedge = tmp.path().join("xedge.db").to_string_lossy().into_owned();
        wicked_estate_overlay::XedgeStore::open(&xedge)
            .unwrap()
            .put_edge(&wicked_estate_overlay::XEdge::about(
                "mem-661",
                assist[0].as_str(),
                1,
            ))
            .unwrap();
        std::fs::write(
            &barrel,
            "export { render } from './fmt';\nexport { render as again } from './fmt';\n",
        )
        .unwrap();
        let saved = format!("{text}// saved mid-run\n");
        TEST_MIRROR_HOOK.with(|h| {
            *h.borrow_mut() = Some(Box::new(move |now: &str| {
                if now == "after-mirror" {
                    std::fs::write(&util, &saved).unwrap();
                }
            }))
        });
        let report = index_root_reporting(&mut store, &root, Some(&cfg), Some(&sql), &xedge);
        TEST_MIRROR_HOOK.with(|h| *h.borrow_mut() = None);
        let report = report.expect("a CODEGRAPH-OFF report for the late fallback");
        assert_eq!(report.linked, assist, "{report:?}");
    }

    #[test]
    fn a_fall_through_call_named_like_a_codegraph_definition_stays_ambiguous_594() {
        // estate#594 (N1, W12): the same fall-back, with the call's only evidence the tsconfig
        // alias estate does not read. `helper` is defined in the fallen-back file AND in the
        // codegraph file src/util.ts, so estate main finds it ambiguous and binds nothing. The
        // fall-through must see the same two candidates: the call parks, never bound into the
        // fallen-back file as if it were the only `helper`.
        let tmp = tempfile::tempdir().unwrap();
        let cfg = config(tmp.path());
        let mut store = SqliteStore::open(tmp.path().join("g.db")).unwrap();
        index(
            &mut store,
            &fixture_root(),
            Some(&cfg),
            Some(&lib_util_fell_back_sql()),
        );
        let calls = edges(&store, EdgeKind::Calls);
        let from_get = calls_from(&calls, GET);
        assert!(
            !from_get.iter().any(|(_, t, _)| t.ends_with("/helper().")),
            "an ambiguous name binds nothing: {from_get:?}"
        );
        let parked = store
            .unresolved_refs_for_name(&format!("{CODEGRAPH_REF_PREFIX}helper"))
            .unwrap();
        assert!(
            parked.iter().any(|r| r.from.0 == GET),
            "the call parks: {parked:?}"
        );
    }

    #[test]
    fn a_fact_not_imported_counts_only_when_the_fall_through_left_its_ref_unbound() {
        // #584 fold: the `not imported` count no longer counts a site the fall-through binds.
        let at = |line: u32| {
            UnresolvedRef::new(
                SymbolId("ts . src/a/f().".into()),
                "helper",
                EdgeKind::Calls,
                Location::new(
                    "src/a.ts",
                    Span {
                        start_byte: line * 10,
                        end_byte: line * 10 + 6,
                        start_line: line,
                        start_col: 0,
                        end_line: line,
                        end_col: 6,
                    },
                ),
            )
        };
        let mut pending: HashMap<DroppedKey, usize> = HashMap::new();
        pending.insert(dropped_key(&at(1)), 2);
        pending.insert(dropped_key(&at(2)), 1);
        // The fall-through bound line 1's ref; line 2's stays unbound.
        assert_eq!(settle(&mut pending, &[at(2)]), 1);
        assert!(pending.is_empty(), "settled once");
        assert_eq!(settle(&mut pending, &[at(2)]), 0);
    }

    #[test]
    fn a_fall_through_site_binds_what_estate_main_binds_outside_codegraph_files_594() {
        // Round 1 codex P2, answered: src/svc.ts (codegraph's) imports `helper` from the
        // fallen-back ./lib/util and gains a class whose own method is `helper`; its
        // `this.helper(s)` has no codegraph site. Every resolver sees every candidate; a pick in
        // a codegraph file (the same-file method) is dropped, and the other resolvers' picks stand
        // exactly as estate's own pipeline makes them. Never an edge estate main lacks.
        let tmp = tempfile::tempdir().unwrap();
        let root = fixture_copy(tmp.path());
        let svc = std::fs::read_to_string(root.join("src/svc.ts")).unwrap();
        std::fs::write(
            root.join("src/svc.ts"),
            format!(
                "{}export class Helped {{ helper(s: string): string {{ return s; }} run(s: string): string {{ return this.helper(s); }} }}\n",
                svc.replace("'@lib/util'", "'./lib/util'")
            ),
        )
        .unwrap();
        let run = "ts-typescript . . . src/svc/Helped#run().";
        let from_run = |cfg: Option<&CodegraphConfig>, db: &str| {
            let mut store = SqliteStore::open(tmp.path().join(db)).unwrap();
            index(&mut store, &root, cfg, Some(&lib_util_fell_back_sql()));
            let calls = edges(&store, EdgeKind::Calls);
            let mut targets: Vec<String> = calls_from(&calls, run)
                .iter()
                .map(|(_, t, _)| t.clone())
                .collect();
            targets.sort();
            targets.dedup();
            targets
        };
        let estate_main = from_run(None, "main.db");
        let cfg = config(tmp.path());
        let hybrid = from_run(Some(&cfg), "g.db");
        assert!(
            estate_main.iter().any(|t| t.ends_with("Helped#helper().")),
            "estate's own pipeline binds the same-file method: {estate_main:?}"
        );
        assert!(
            !hybrid.iter().any(|t| t.ends_with("Helped#helper().")),
            "no edge into the codegraph file: {hybrid:?}"
        );
        let outside_main: Vec<&String> = estate_main
            .iter()
            .filter(|t| !t.contains(" src/svc/"))
            .collect();
        assert_eq!(
            hybrid.iter().collect::<Vec<_>>(),
            outside_main,
            "the fall-through keeps exactly estate main's picks outside codegraph's files"
        );
    }

    #[test]
    fn the_not_imported_count_leaves_out_a_fact_the_fall_through_binds() {
        // Round 1 codex P3: with src/lib/util.ts fallen back but codegraph's facts into it kept,
        // three facts have a target with no estate node: svc.ts's import of the file (edge 23)
        // and get()'s call to `helper` (edge 31), each at an estate ref's site, and the
        // specifier-level import of `helper` (edge 24), which no estate ref covers. With a
        // relative import the fall-through binds the two refs, so only edge 24 counts; with the
        // alias import neither binds, and each of the three counts once, never twice.
        let fell_back_keeping_facts = format!(
            "{FIXTURE_SQL}\nUPDATE files SET errors = '[{{\"message\":\"too big\",\"severity\":\"error\",\"code\":\"size_exceeded\"}}]', node_count = 0 WHERE path = 'src/lib/util.ts';"
        );
        let count = |sql: &str, relative: bool| {
            let tmp = tempfile::tempdir().unwrap();
            let root = fixture_copy(tmp.path());
            if relative {
                let svc = std::fs::read_to_string(root.join("src/svc.ts")).unwrap();
                std::fs::write(
                    root.join("src/svc.ts"),
                    svc.replace("'@lib/util'", "'./lib/util'"),
                )
                .unwrap();
            }
            let cfg = config(tmp.path());
            let mut store = SqliteStore::open(tmp.path().join("g.db")).unwrap();
            LAST_DROPPED.with(|c| c.set(None));
            index(&mut store, &root, Some(&cfg), Some(sql));
            let calls = edges(&store, EdgeKind::Calls);
            let bound = calls_from(&calls, GET)
                .iter()
                .any(|(_, t, _)| t == LIB_HELPER);
            (
                LAST_DROPPED.with(|c| c.get()).expect("a codegraph run"),
                bound,
            )
        };
        let (base, _) = count(FIXTURE_SQL, false);
        let (relative, relative_bound) = count(&fell_back_keeping_facts, true);
        let (alias, alias_bound) = count(&fell_back_keeping_facts, false);
        assert!(relative_bound, "the relative import binds helper");
        assert!(!alias_bound, "the alias leaves helper ambiguous");
        assert_eq!(
            relative,
            base + 1,
            "only edge 24 counts: {relative} over {base}"
        );
        assert_eq!(
            alias,
            base + 3,
            "each unbound fact counts once: {alias} over {base}"
        );
    }

    #[test]
    fn a_fall_through_winner_in_a_codegraph_file_is_dropped_and_parks_594() {
        // estate#594 / #584 fold: codegraph leaves `this.get(..)` in get2() unbound (its edge 32
        // removed). Estate's resolvers see every candidate, and the only `get` lives in
        // src/svc.ts, a file codegraph answers for, where its verdict stands: the edge is
        // dropped and the call parks.
        let sql = format!("{FIXTURE_SQL}\nDELETE FROM edges WHERE id = 32;");
        let tmp = tempfile::tempdir().unwrap();
        let cfg = config(tmp.path());
        let mut store = SqliteStore::open(tmp.path().join("g.db")).unwrap();
        index(&mut store, &fixture_root(), Some(&cfg), Some(&sql));
        let calls = edges(&store, EdgeKind::Calls);
        let from_get2 = calls_from(&calls, GET2);
        assert!(
            !from_get2.iter().any(|(_, t, _)| t == GET),
            "no edge into the codegraph file: {from_get2:?}"
        );
        let parked = store
            .unresolved_refs_for_name(&format!("{CODEGRAPH_REF_PREFIX}get"))
            .unwrap();
        assert!(
            parked.iter().any(|r| r.from.0 == GET2),
            "the call parks: {parked:?}"
        );
    }

    #[test]
    fn an_import_of_a_file_codegraph_never_sees_keeps_its_edge() {
        // Coord r2 F2 (W12): `import './styles.css'` has no codegraph site (the mirror holds only
        // switched sources), so it goes to estate's resolvers instead of parking.
        let tmp = tempfile::tempdir().unwrap();
        let root = fixture_copy(tmp.path());
        let svc = std::fs::read_to_string(root.join("src/svc.ts")).unwrap();
        std::fs::write(
            root.join("src/svc.ts"),
            format!("{svc}import './styles.css';\n"),
        )
        .unwrap();
        std::fs::write(root.join("src/styles.css"), ".user { color: red; }\n").unwrap();
        let cfg = config(tmp.path());
        let mut store = SqliteStore::open(tmp.path().join("g.db")).unwrap();
        index(&mut store, &root, Some(&cfg), Some(FIXTURE_SQL));
        let imports = edges(&store, EdgeKind::Imports);
        assert!(
            imports
                .iter()
                .any(|(_, t, by)| t.contains("src/styles.css") && !by.starts_with("codegraph:")),
            "{imports:?}"
        );
        assert!(
            store
                .unresolved_refs_for_name(&format!("{CODEGRAPH_REF_PREFIX}'./styles.css'"))
                .unwrap()
                .is_empty()
        );
    }

    /// estate#596: a ref parked as `codegraph:<name>` is back-filled when an unchanged re-index
    /// adds what it names in a file codegraph does not answer for, as estate main binds it.
    #[test]
    fn a_parked_codegraph_import_binds_once_its_stylesheet_exists_596() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fixture_copy(tmp.path());
        let svc = std::fs::read_to_string(root.join("src/svc.ts")).unwrap();
        std::fs::write(
            root.join("src/svc.ts"),
            format!("{svc}import './Button.css';\n"),
        )
        .unwrap();
        let cfg = config(tmp.path());
        let mut store = SqliteStore::open(tmp.path().join("g.db")).unwrap();
        index(&mut store, &root, Some(&cfg), Some(FIXTURE_SQL));
        let parked = format!("{CODEGRAPH_REF_PREFIX}'./Button.css'");
        assert_eq!(
            store.unresolved_refs_for_name(&parked).unwrap().len(),
            1,
            "the import parks while the stylesheet is missing"
        );

        // The stylesheet appears; svc.ts is unchanged, so only back-fill can bind its import.
        std::fs::write(root.join("src/Button.css"), ".b { color: red; }\n").unwrap();
        index(&mut store, &root, Some(&cfg), Some(FIXTURE_SQL));
        let imports = edges(&store, EdgeKind::Imports);
        assert!(
            imports
                .iter()
                .any(|(_, t, by)| t.contains("src/Button.css") && !by.starts_with("codegraph:")),
            "the unchanged importer binds the new stylesheet: {imports:?}"
        );
        assert!(store.unresolved_refs_for_name(&parked).unwrap().is_empty());
    }

    #[test]
    fn a_parked_codegraph_call_binds_a_definition_added_outside_codegraph_files_596() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fixture_copy(tmp.path());
        let svc = std::fs::read_to_string(root.join("src/svc.ts")).unwrap();
        std::fs::write(root.join("src/svc.ts"), format!("{svc}fresh596();\n")).unwrap();
        let cfg = config(tmp.path());
        let mut store = SqliteStore::open(tmp.path().join("g.db")).unwrap();
        index(&mut store, &root, Some(&cfg), Some(FIXTURE_SQL));
        let parked = format!("{CODEGRAPH_REF_PREFIX}fresh596");
        assert_eq!(
            store.unresolved_refs_for_name(&parked).unwrap().len(),
            1,
            "the call parks while nothing defines it"
        );

        // A file codegraph has no record of (so it falls back to estate's pipeline) defines it.
        std::fs::write(root.join("src/later.ts"), "export function fresh596() {}\n").unwrap();
        index(&mut store, &root, Some(&cfg), Some(FIXTURE_SQL));
        let calls = edges(&store, EdgeKind::Calls);
        assert!(
            calls.iter().any(|(_, t, by)| t.contains("src/later/fresh596")
                && !by.starts_with("codegraph:")),
            "the unchanged caller binds the new definition: {calls:?}"
        );
        assert!(store.unresolved_refs_for_name(&parked).unwrap().is_empty());
    }

    /// Back-fill resolves a fall-through park through the same fall-through as the main pass: a
    /// definition that appears in a file codegraph answers for is never its target, and the
    /// stored row stays exactly as it was (codex round 1 on estate#596).
    #[test]
    fn a_back_filled_call_never_binds_into_a_file_codegraph_answers_for_596() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fixture_copy(tmp.path());
        let svc = std::fs::read_to_string(root.join("src/svc.ts")).unwrap();
        std::fs::write(root.join("src/svc.ts"), format!("{svc}fresh596();\n")).unwrap();
        let cfg = config(tmp.path());
        let mut store = SqliteStore::open(tmp.path().join("g.db")).unwrap();
        index(&mut store, &root, Some(&cfg), Some(FIXTURE_SQL));
        let parked = format!("{CODEGRAPH_REF_PREFIX}fresh596");
        let before = store.unresolved_refs_for_name(&parked).unwrap();
        assert_eq!(before.len(), 1, "{before:?}");

        // src/same.ts stays a file codegraph answers for, and svc.ts uses nothing in it (an edit
        // to a file svc.ts calls would re-derive svc.ts's refs on the main pass instead, #220);
        // it now also defines fresh596.
        let same = std::fs::read_to_string(root.join("src/same.ts")).unwrap();
        std::fs::write(
            root.join("src/same.ts"),
            format!("{same}export function fresh596() {{}}\n"),
        )
        .unwrap();
        for _ in 0..2 {
            index(&mut store, &root, Some(&cfg), Some(FIXTURE_SQL));
            let calls = edges(&store, EdgeKind::Calls);
            assert!(
                !calls.iter().any(|(_, t, _)| t.contains("fresh596")),
                "no edge into a codegraph file: {calls:?}"
            );
            let after = store.unresolved_refs_for_name(&parked).unwrap();
            assert_eq!(
                after
                    .iter()
                    .map(|r| (&r.raw_name, &r.location.file, r.location.span.start_byte))
                    .collect::<Vec<_>>(),
                before
                    .iter()
                    .map(|r| (&r.raw_name, &r.location.file, r.location.span.start_byte))
                    .collect::<Vec<_>>(),
                "the stored row is kept as it was"
            );
        }
    }

    /// Codegraph's own unresolved rows (sites no estate ref covered) never go through the
    /// fall-through on the main pass, so back-fill leaves them parked as a full index does.
    #[test]
    fn back_fill_leaves_codegraph_own_unresolved_rows_parked_596() {
        // A row codegraph recorded at a site no estate ref covers (its own unresolved list).
        let sql = format!(
            "{FIXTURE_SQL}\nINSERT INTO unresolved_refs VALUES(900,\
             'function:a1f6ebd3c9bfbcb942ebc1692bc3d480','cgOwn596','calls',1,0,NULL,\
             'src/lib/util.ts','typescript','failed','cgOwn596');"
        );
        let tmp = tempfile::tempdir().unwrap();
        let root = fixture_copy(tmp.path());
        let cfg = config(tmp.path());
        let mut store = SqliteStore::open(tmp.path().join("g.db")).unwrap();
        index(&mut store, &root, Some(&cfg), Some(&sql));
        let parked = format!("{CODEGRAPH_REF_PREFIX}cgOwn596");
        let rows = store.unresolved_refs_for_name(&parked).unwrap();
        assert_eq!(rows.len(), 1, "codegraph's own row parks: {rows:?}");
        assert_eq!(rows[0].location.span.end_byte, 0, "{rows:?}");

        std::fs::write(root.join("src/later.ts"), "export function cgOwn596() {}\n").unwrap();
        index(&mut store, &root, Some(&cfg), Some(&sql));
        assert_eq!(
            store.unresolved_refs_for_name(&parked).unwrap().len(),
            1,
            "a full index leaves it parked, and so does back-fill"
        );
        let calls = edges(&store, EdgeKind::Calls);
        assert!(
            !calls.iter().any(|(_, t, _)| t.contains("src/later/")),
            "nothing binds into later.ts: {calls:?}"
        );
    }

    #[test]
    fn a_site_binds_only_a_ref_of_a_fitting_kind_and_the_tier_names_the_method() {
        // Coord r2 L9, L10.
        assert!(site_kind_fits(&EdgeKind::Calls, "calls"));
        assert!(site_kind_fits(&EdgeKind::Calls, "instantiates"));
        assert!(!site_kind_fits(&EdgeKind::Calls, "references"));
        assert!(!site_kind_fits(&EdgeKind::Calls, "imports"));
        assert!(site_kind_fits(&EdgeKind::Imports, "imports"));
        assert!(!site_kind_fits(&EdgeKind::References, "calls"));
        assert!(site_kind_fits(&EdgeKind::References, "type_of"));
        let cg = |by: &str| CgEdge {
            source: "a".into(),
            target: "b".into(),
            kind: "calls".into(),
            confidence: Some(0.95),
            resolved_by: Some(by.into()),
            ref_name: None,
            line: Some(1),
            col: Some(0),
        };
        let at = Location::new("a.ts", Span::ZERO);
        let tier = |by: &str| {
            codegraph_edge(
                SymbolId("a".into()),
                SymbolId("b".into()),
                EdgeKind::Calls,
                &cg(by),
                at.clone(),
            )
            .provenance
        };
        use wicked_estate_core::Provenance;
        assert_eq!(tier("import"), Provenance::ImportMap);
        assert_eq!(tier("instance-method"), Provenance::Heuristic);
        assert_eq!(tier("framework"), Provenance::Heuristic);
    }

    #[test]
    fn narrowing_the_languages_returns_the_dropped_files_to_estates_resolvers() {
        // Codex r1 (W20): a file codegraph answered last run whose language is no longer
        // selected must not keep codegraph's edges after an unchanged re-index.
        let tmp = tempfile::tempdir().unwrap();
        let cfg = config(tmp.path());
        let mut store = SqliteStore::open(tmp.path().join("g.db")).unwrap();
        index(&mut store, &fixture_root(), Some(&cfg), Some(FIXTURE_SQL));
        let ts_from_codegraph = |store: &SqliteStore| {
            edges(store, EdgeKind::Calls)
                .into_iter()
                .filter(|(s, _, by)| s.starts_with("ts-typescript") && by.starts_with("codegraph:"))
                .count()
        };
        assert!(ts_from_codegraph(&store) > 0);
        let java_only = CodegraphConfig {
            languages: vec!["java".into()],
            ..config(tmp.path())
        };
        index(
            &mut store,
            &fixture_root(),
            Some(&java_only),
            Some(FIXTURE_SQL),
        );
        assert_eq!(ts_from_codegraph(&store), 0);
        let fps = parse_fingerprints(store.meta_get_key(FINGERPRINTS_META).as_deref());
        assert!(fps.keys().all(|p| p.ends_with(".java")), "{fps:?}");
        // Java stays answered by codegraph.
        assert!(
            edges(&store, EdgeKind::Calls)
                .iter()
                .any(|(s, _, by)| s.starts_with("ts-java") && by.starts_with("codegraph:"))
                || store
                    .all_edges()
                    .unwrap()
                    .iter()
                    .any(|e| e.source.0.starts_with("ts-java")
                        && e.resolved_by.starts_with("codegraph:"))
        );
    }

    #[test]
    fn an_unchanged_file_whose_codegraph_facts_moved_is_re_resolved() {
        // A sync can change an unchanged file's edges (a target file changed under it). Estate
        // is the one sync owner: the file's fingerprint moved, so it re-extracts and re-binds.
        let tmp = tempfile::tempdir().unwrap();
        let cfg = config(tmp.path());
        let mut store = SqliteStore::open(tmp.path().join("g.db")).unwrap();
        index(&mut store, &fixture_root(), Some(&cfg), Some(FIXTURE_SQL));
        let has_edge = |store: &SqliteStore| {
            edges(store, EdgeKind::Calls)
                .iter()
                .any(|(s, t, _)| s == GET && t == LIB_HELPER)
        };
        assert!(has_edge(&store));
        let moved = format!(
            "{FIXTURE_SQL}\nDELETE FROM edges WHERE kind = 'calls' AND line = 3 AND source IN \
             (SELECT id FROM nodes WHERE file_path = 'src/svc.ts');"
        );
        index(&mut store, &fixture_root(), Some(&cfg), Some(&moved));
        assert!(
            !has_edge(&store),
            "svc.ts was re-resolved against the new facts"
        );
        assert_eq!(
            store
                .unresolved_refs_for_name(&format!("{CODEGRAPH_REF_PREFIX}helper"))
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn the_mirror_holds_redacted_text_and_follows_deletions() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = config(tmp.path());
        std::fs::create_dir_all(&cfg.state_dir).unwrap();
        let secret = "hunter2-correct-horse-battery";
        let source = format!("export const password = \"{secret}\";\nexport function f() {{}}\n");
        let read = |raw: &str| -> Option<String> {
            (raw == "src/config.ts")
                .then(|| wicked_estate_extract::redact::redact_source(raw, &source))
        };
        let files = vec![MirrorFile {
            raw: "src/config.ts".into(),
            digest: "d1".into(),
        }];
        sync_mirror(&cfg, &files, &[], &read).unwrap();
        let mirrored = std::fs::read_to_string(cfg.mirror_root().join("src/config.ts")).unwrap();
        assert!(!mirrored.contains(secret), "{mirrored}");
        assert_eq!(mirrored.len(), source.len());
        assert_eq!(mirrored.lines().count(), source.lines().count());
        sync_mirror(&cfg, &[], &[], &read).unwrap();
        assert!(!cfg.mirror_root().join("src/config.ts").exists());
    }

    #[test]
    fn a_minified_file_estate_does_not_extract_is_mirrored_empty() {
        // Codegraph's facts about a vendored bundle have no estate node to land on.
        fn copy(from: &Path, to: &Path) {
            std::fs::create_dir_all(to).unwrap();
            for e in std::fs::read_dir(from).unwrap() {
                let e = e.unwrap();
                if e.file_type().unwrap().is_dir() {
                    copy(&e.path(), &to.join(e.file_name()));
                } else {
                    std::fs::copy(e.path(), to.join(e.file_name())).unwrap();
                }
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        copy(&fixture_root(), &root);
        let minified = format!("var a=1;{}\n", "a=a+1;".repeat(10_000));
        std::fs::create_dir_all(root.join("src/vendor")).unwrap();
        std::fs::write(root.join("src/vendor/lib.min.js"), &minified).unwrap();
        // Codex delta (W20): a resolver config on one long line is not minified source; blanking
        // it drops the aliases codegraph resolves imports with.
        let padding: Vec<String> = (0..120)
            .map(|i| format!("\"@pad{i}/*\": [\"src/pad{i}/*\"]"))
            .collect();
        let tsconfig = format!(
            "{{\"compilerOptions\":{{\"baseUrl\":\".\",\"paths\":{{\"@lib/*\":[\"src/lib/*\"],{}}}}}}}",
            padding.join(",")
        );
        assert!(crate::is_minified_or_huge(&tsconfig));
        std::fs::write(root.join("tsconfig.json"), &tsconfig).unwrap();
        let cfg = config(tmp.path());
        let mut store = SqliteStore::open(tmp.path().join("g.db")).unwrap();
        index(&mut store, &root, Some(&cfg), Some(FIXTURE_SQL));
        let tree = cfg.state_dir.join("tree");
        assert_eq!(
            std::fs::read_to_string(tree.join("src/vendor/lib.min.js")).unwrap(),
            ""
        );
        assert!(
            !std::fs::read_to_string(tree.join("src/svc.ts"))
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            std::fs::read_to_string(tree.join("tsconfig.json")).unwrap(),
            tsconfig
        );
    }

    #[test]
    fn a_bundle_that_is_not_the_pinned_release_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = config(tmp.path());
        cfg.bundle = tmp.path().join("bundle");
        std::fs::create_dir_all(cfg.bundle.join("lib")).unwrap();
        std::fs::create_dir_all(&cfg.state_dir).unwrap();
        std::fs::write(
            cfg.bundle.join("lib/package.json"),
            r#"{"version":"1.6.3"}"#,
        )
        .unwrap();
        assert!(
            verify_bundle(&cfg)
                .unwrap_err()
                .contains("not the pinned 1.6.4")
        );
        std::fs::write(
            cfg.bundle.join("lib/package.json"),
            r#"{"version":"1.6.4"}"#,
        )
        .unwrap();
        // Right version, wrong files: the tree digest refuses it (or the platform is unpinned).
        assert!(verify_bundle(&cfg).is_err());
    }

    #[test]
    fn a_state_dir_the_walker_would_index_is_refused_and_wicked_estate_is_not() {
        // Codex r1 (W12) and its delta (W20): the mirror under a state dir the walker reaches
        // (a plain dir, or a dot dir an `.ignore` whitelist re-opens) would be indexed as a
        // second copy of every switched source.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let read = |_: &str| -> Option<String> { None };
        let run = |state_dir: PathBuf| {
            let cfg = CodegraphConfig {
                state_dir,
                ..config(tmp.path())
            };
            TEST_DATABASE_SQL.with(|t| *t.borrow_mut() = Some(FIXTURE_SQL.to_string()));
            let out = prepare(
                &cfg,
                PrepareInput {
                    root: &root,
                    prefix: "",
                    files: Vec::new(),
                    configs: Vec::new(),
                    read: &read,
                    unchanged: Vec::new(),
                    stored: BTreeMap::new(),
                },
            )
            .map(|_| ());
            TEST_DATABASE_SQL.with(|t| *t.borrow_mut() = None);
            out
        };
        for inside in ["out/graph.db.codegraph/_", ".cache/graph.db.codegraph/_"] {
            let err = run(root.join(inside)).unwrap_err();
            assert!(err.contains("inside the indexed root"), "{err}");
            assert!(!root.join(inside).join("tree").exists());
        }
        run(root.join(".wicked-estate/graph.db.codegraph/_")).unwrap();
        // Coord r2 L4: the state dir ignores itself.
        assert_eq!(
            std::fs::read_to_string(root.join(".wicked-estate/graph.db.codegraph/_/.gitignore"))
                .unwrap(),
            "*\n"
        );
        run(tmp.path().join("elsewhere/_")).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_same_size_edit_with_its_mtime_restored_still_misses_the_bundle_cache() {
        // Codex r1 (W20): the cache key was size + newest mtime, so `touch -r` hid an edit.
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("lib/dist/x.js");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "aaaa").unwrap();
        let mtime = std::fs::metadata(&file).unwrap().modified().unwrap();
        let before = bundle_stamp(tmp.path()).unwrap().unwrap();
        assert_eq!(bundle_stamp(tmp.path()).unwrap().unwrap(), before);
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&file, "bbbb").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        assert_eq!(std::fs::metadata(&file).unwrap().modified().unwrap(), mtime);
        assert_ne!(bundle_stamp(tmp.path()).unwrap().unwrap(), before);
    }

    #[test]
    fn name_tail_strips_members_and_routing_prefixes() {
        assert_eq!(name_tail("this.repo.save"), "save");
        assert_eq!(name_tail("helper().trim"), "trim");
        assert_eq!(name_tail("local-binding:Card:ts-x . . . a/Card()."), "Card");
        assert_eq!(name_tail("import-alias:h:helper"), "h");
        assert_eq!(name_tail("Foo::bar"), "bar");
        assert_eq!(name_tail("./util"), "util");
        assert_eq!(name_tail("'./util'"), "util");
        assert_eq!(name_tail("\"@lib/util\""), "util");
        assert_eq!(name_tail("<stdio.h>"), name_tail("stdio.h"));
    }

    #[test]
    fn estate_owner_is_the_last_type_descriptor() {
        let id = SymbolId("ts-java . . . src/A/A#R#g().".into());
        assert_eq!(estate_owner(&id).as_deref(), Some("R"));
        let top = SymbolId("ts-typescript . . . src/svc/top().".into());
        assert_eq!(estate_owner(&top), None);
    }

    #[test]
    fn non_identifier_names_are_never_minted() {
        assert!(!has_identifier_name("<PetType$anon@84>"));
        assert!(!has_identifier_name("local.server.port"));
        assert!(has_identifier_name("Outer"));
        assert!(has_identifier_name("Point"));
        assert!(has_identifier_name("Über_$1"));
    }

    #[test]
    fn module_path_drops_only_the_extension() {
        assert_eq!(module_path("src/a.b/c.ts"), "src/a.b/c");
        assert_eq!(module_path("x.java"), "x");
    }
}
