//! Per-query freshness (wicked-estate#351, agent rule R5): the ONE staleness implementation every
//! frontend uses.
//!
//! A retrieval tool sees only `&dyn GraphRead`, so it emits the
//! [`STALENESS_PLACEHOLDER`](wicked_estate_retrieve::STALENESS_PLACEHOLDER) cue and the
//! TRANSPORT states freshness. Both transports call [`FreshnessProbe::annotate`] on every
//! retrieval response — the MCP server after its response-cache lookup (hit or miss: the cache
//! stores un-annotated content), the CLI bridge after `invoke` — so MCP and CLI carry the same
//! facts, measured at call time:
//!
//! * **commits behind, per indexed root**, from the commit that root was indexed at (#243).
//!   HEAD is read from the git files every call (no process; exact), and the `rev-list --count`
//!   behind it is cached on `(root, HEAD, graph_version)`, so a commit or a re-index is seen on
//!   the next call;
//! * **drift of the files THIS answer touches**: every string under a key named `file` in the
//!   content is compared with the bytes that were indexed (`files.digest`, xxh3 — the same
//!   `file_digest` the indexer writes). Missing on disk → `deleted`; different bytes →
//!   `modified`. Comparing against indexed bytes, not HEAD, makes both directions right: an
//!   uncommitted edit is stale until re-indexed, a graph ahead of HEAD that matches disk is
//!   fresh, and a dirty file the answer does not touch never marks it;
//! * **new source files the graph has never seen** (R3): untracked or newly added files under a
//!   root whose extension a `languages.toml` row claims and that have no digest row — an answer
//!   cannot cite a caller in a file that was never indexed. The list comes from one `git status`
//!   per root, re-run only when HEAD, the git index or a directory holding an indexed file
//!   changes, and at least every `STATUS_MAX_AGE` (10 s) — so a warm call spawns no process
//!   (`docs/benchmarks/freshness-overhead.md`).
//!
//! Additive output: a `freshness` block in the content, `"stale"` on each row whose `file`
//! drifted, and `STALENESS:` diagnostics. Any probe failure degrades to "unknown", never an error
//! (R1). The probe never writes (R5 is a reporting rule).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};
use wicked_estate_store::GraphStoreMutExt;

use crate::{commits_behind_since, indexed_root_path, recorded_root_path, repo_scope};

/// At most this many entries in `freshness.stale_files` (the total is always reported).
pub const STALE_FILES_CAP: usize = 20;

/// What can be said about a db's freshness, per indexed root — the commit-level half of R5.
#[derive(Debug, Default, Clone)]
pub struct StalenessReport {
    /// One line per root with commits since its last index.
    pub stale: Vec<String>,
    /// Roots whose freshness could NOT be determined (no git history at the root, a db spec
    /// with no file mtime, …), named by repo label or root path. The cause is not guessed.
    pub unknown: Vec<String>,
    /// Roots whose commits-behind count was read, stale or not.
    pub checked: usize,
    /// The worst count over every checked root — the one number machine output reports (R5).
    pub worst: Option<u64>,
}

impl StalenessReport {
    /// Exactly the freshness statements a caller should see (agent rule R5): a positive
    /// "current" claim only when EVERY indexed root was checked and none is behind — partial
    /// coverage presented as complete is the R3 failure.
    pub fn statements(&self, db: &str) -> Vec<String> {
        let mut out = self.stale.clone();
        for what in &self.unknown {
            out.push(format!(
                "STALENESS: unknown for {what} — freshness could not be determined"
            ));
        }
        if self.checked == 0 && self.unknown.is_empty() {
            out.push(format!(
                "STALENESS: unknown — {} records no indexed root to check",
                wicked_estate_store::display_spec(db)
            ));
        } else if out.is_empty() {
            out.push("STALENESS: 0 commits since last index".to_string());
        }
        out
    }
}

/// One indexed root as the probe sees it.
#[derive(Debug, Clone)]
struct Root {
    /// `None` for a single-repo (un-labelled) graph.
    label: Option<String>,
    /// The on-disk root (recorded root resolved against the db's directory, #248).
    path: PathBuf,
    /// The spelling recorded in the graph, for the fix hint.
    recorded: String,
    /// The commit the root was indexed at.
    indexed: Option<String>,
    /// The root's position in its git work tree at index time, when recorded (a labelled repo's
    /// `subpath`; an unlabelled graph's `indexed_subpath`).
    subpath: Option<String>,
}

/// Commit-level freshness of every root, computed fresh (no cache). The bespoke CLI arms use this
/// for their header line; retrieval responses go through [`FreshnessProbe::annotate`].
pub fn staleness_report(store: &dyn GraphStoreMutExt, db: &str) -> StalenessReport {
    let mut report = StalenessReport::default();
    for root in roots(store, db) {
        let n = commits_behind_since(&root.path, root.indexed.as_deref(), db);
        record(&mut report, &root, n);
    }
    report
}

fn record(report: &mut StalenessReport, root: &Root, n: Option<u64>) {
    match n {
        Some(n) => {
            report.checked += 1;
            report.worst = Some(report.worst.map_or(n, |w| w.max(n)));
            if n > 0 {
                report.stale.push(match &root.label {
                    // A multi-repo graph names the label so the operator re-indexes THAT repo.
                    Some(label) => format!(
                        "STALENESS: {n} commit(s) in '{label}' since last index — run \
                         `wicked-estate index {} --repo {label}` to refresh",
                        root.recorded
                    ),
                    None => format!(
                        "STALENESS: {n} commit(s) since last index — run `wicked-estate index \
                         {}` to refresh",
                        root.recorded
                    ),
                });
            }
        }
        None => report.unknown.push(match &root.label {
            Some(label) => format!("repo '{label}'"),
            None => root.recorded.clone(),
        }),
    }
}

/// Meta key: an unlabelled graph's root position in its git work tree at index time, as JSON
/// (`"svc"`, `""` for the top level, `null` when git could not answer).
pub const INDEXED_SUBPATH_KEY: &str = "indexed_subpath";

/// Every indexed root: the repo registry of a multi-repo graph, else the single `indexed_root`.
fn roots(store: &dyn GraphStoreMutExt, db: &str) -> Vec<Root> {
    let repos = repo_scope::registry(store);
    if !repos.is_empty() {
        return repos
            .into_iter()
            .map(|rec| Root {
                path: recorded_root_path(&rec.root, db),
                recorded: rec.root,
                label: Some(rec.label),
                indexed: rec.info.commit,
                subpath: rec.subpath,
            })
            .collect();
    }
    let Some(path) = indexed_root_path(store, db) else {
        return vec![];
    };
    vec![Root {
        recorded: path.to_string_lossy().into_owned(),
        path,
        label: None,
        indexed: store.repo_info().ok().flatten().and_then(|i| i.commit),
        subpath: store
            .meta_get_key(INDEXED_SUBPATH_KEY)
            .and_then(|v| serde_json::from_str::<Option<String>>(&v).ok().flatten()),
    }]
}

/// Paths git names (relative to the top level of the repository at `toplevel`) as the graph stores
/// them (#352): relative to each indexed root that contains the file, with `\\` as `/` (the
/// indexer's own spelling), under `<label>/` in a labelled graph, in [`GitPaths::stored`];
/// [`GitPaths::outside`] are the git paths under no root. A graph that recorded no root (written
/// before roots were recorded) gets git's paths verbatim, the one spelling it can be checked
/// against.
///
/// Tried in order, first match wins: the roots as recorded (canonical since 0.21.1; resolving
/// one again would follow a symlink made since and read another directory's rows); the
/// filesystem's spelling of the path (after a case-only rename of the root's own directory on a
/// case-insensitive filesystem git keeps the old case); then the roots canonicalized (a root
/// recorded relative, before 0.21.1, resolves against the db's directory, which may be spelled
/// through a symlink).
///
/// A root that is another checkout of this repository (a linked worktree, nested or not, or a
/// moved checkout) is first rebased onto this checkout at its position in the work tree (see
/// [`relocated_root`]), so its paths keep the root's scope and label and a file outside it is
/// still called outside. A root that cannot be placed is named in [`GitPaths::unplaced`].
pub fn stored_paths_for_git(
    store: &dyn GraphStoreMutExt,
    db: &str,
    toplevel: &std::path::Path,
    git_paths: &[String],
) -> GitPaths {
    let roots = roots(store, db);
    if roots.is_empty() {
        return GitPaths {
            stored: git_paths.to_vec(),
            ..GitPaths::default()
        };
    }
    let canonical =
        |p: &std::path::Path| dunce::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let top = canonical(toplevel);
    let tops: Vec<Option<PathBuf>> = roots
        .iter()
        .map(|root| {
            git(&root.path, &["rev-parse", "--show-toplevel"])
                .map(|out| canonical(std::path::Path::new(repo_scope::git_line(&out))))
        })
        .collect();
    // This checkout is one of the graph's roots: a root of another repository is not this
    // checkout's (the other repos of a multi-repo graph).
    let here = tops.iter().any(|t| t.as_deref() == Some(top.as_path()));
    let top_git_dir = std::cell::OnceCell::new();
    let (mut recorded, mut resolved, mut unplaced) = (Vec::new(), Vec::new(), Vec::new());
    for (root, own_top) in roots.into_iter().zip(tops) {
        let same_git_dir = |own: &std::path::Path| {
            let common = repo_scope::git_common_dir(own);
            common.is_some()
                && &common == top_git_dir.get_or_init(|| repo_scope::git_common_dir(&top))
        };
        let relocation = relocated_root(&root, own_top.as_deref(), &top, same_git_dir, here);
        match relocation {
            Relocation::InPlace => {
                resolved.push((root.label.clone(), canonical(&root.path)));
                recorded.push((root.label, root.path));
            }
            Relocation::Rebased(rebased) => {
                resolved.push((root.label.clone(), canonical(&rebased)));
                recorded.push((root.label, rebased));
            }
            Relocation::Unverified => unplaced.push(root.recorded),
        }
    }
    let place =
        |roots: &[(Option<String>, PathBuf)], abs: &std::path::Path, stored: &mut Vec<String>| {
            let mut placed = false;
            for (label, root) in roots {
                let Ok(rel) = abs.strip_prefix(root) else {
                    continue;
                };
                let rel = rel.to_string_lossy().replace('\\', "/");
                stored.push(match label {
                    Some(label) => format!("{label}/{rel}"),
                    None => rel,
                });
                placed = true;
            }
            placed
        };
    let (mut stored, mut outside) = (Vec::new(), Vec::new());
    for git_path in git_paths {
        // A deleted file cannot be canonicalized; join from the canonical top level instead.
        let abs = top.join(git_path);
        let on_disk = filesystem_spelling(&abs).filter(|fs| *fs != abs);
        let placed = place(&recorded, &abs, &mut stored)
            || on_disk
                .as_deref()
                .is_some_and(|fs| place(&recorded, fs, &mut stored))
            || place(&resolved, &abs, &mut stored)
            || on_disk
                .as_deref()
                .is_some_and(|fs| place(&resolved, fs, &mut stored));
        if !placed {
            outside.push(git_path.clone());
        }
    }
    GitPaths {
        stored,
        outside,
        unplaced,
    }
}

/// [`stored_paths_for_git`]'s answer.
#[derive(Debug, Default)]
pub struct GitPaths {
    /// The paths as the graph stores them.
    pub stored: Vec<String>,
    /// git paths under no root this checkout reaches.
    pub outside: Vec<String>,
    /// Recorded roots that could not be placed in this checkout (shared history with the indexed
    /// commit could not be established, or the root's position is unknown): none of their files
    /// is read.
    pub unplaced: Vec<String>,
}

/// Where a recorded root sits for the checkout running the command.
enum Relocation {
    /// The root is this checkout's (or outside any work tree): use it where it is.
    InPlace,
    /// The root is another checkout of this repository: here, at the same position.
    Rebased(PathBuf),
    /// This checkout cannot be shown to be the root's repository, or the root's position is
    /// unknown.
    Unverified,
}

/// Where `root` sits for the checkout whose top level is `top`. A root whose own work tree is this
/// one stays where it is. Any other is another checkout of this repository (a linked worktree,
/// nested in this one or holding it, a clone, or a moved checkout) or another repository. A
/// checkout of this repository is rebased onto `top` at the root's position in its work tree: the
/// position recorded at index time, else (an older graph) the one git gives for the root, which
/// must still exist.
///
/// Evidence of one repository: the root's work tree shares this one's git directory (a linked
/// worktree), or, when this checkout is none of the graph's roots (`here` is false), the commit
/// the root was indexed at shares history with this checkout's HEAD (`git merge-base`; a clone or
/// a moved checkout). An unrelated repository, even one holding that commit in a side ref, has no
/// merge base with HEAD. When this checkout is one of the roots, the roots of other repositories
/// stay where they are. Otherwise a root without that evidence, or without a known position,
/// cannot be placed: [`Relocation::Unverified`]. A root outside any work tree with no recorded
/// position (one indexed above its repositories) stays where it is.
fn relocated_root(
    root: &Root,
    own_top: Option<&std::path::Path>,
    top: &std::path::Path,
    same_git_dir: impl Fn(&std::path::Path) -> bool,
    here: bool,
) -> Relocation {
    if own_top == Some(top) {
        return Relocation::InPlace;
    }
    if own_top.is_none() && root.subpath.is_none() && root.path.exists() {
        return Relocation::InPlace;
    }
    let position = || match (&root.subpath, own_top) {
        (Some(sub), _) => Some(PathBuf::from(sub)),
        (None, Some(own)) => dunce::canonicalize(&root.path).ok().and_then(|path| {
            path.strip_prefix(own)
                .ok()
                .map(std::path::Path::to_path_buf)
        }),
        (None, None) => None,
    };
    let rebased = |position: Option<PathBuf>| {
        position.map_or(Relocation::Unverified, |p| Relocation::Rebased(top.join(p)))
    };
    if own_top.is_some_and(same_git_dir) {
        return rebased(position());
    }
    if here {
        return Relocation::InPlace;
    }
    let shared_history = root
        .indexed
        .as_deref()
        .filter(|sha| !sha.is_empty())
        .and_then(|sha| git(top, &["merge-base", sha, "HEAD"]))
        .is_some_and(|base| !base.trim().is_empty());
    if shared_history {
        rebased(position())
    } else {
        Relocation::Unverified
    }
}

/// `abs` as the filesystem spells it: its deepest existing ancestor canonicalized, the rest (a
/// deleted file, say) kept as given.
fn filesystem_spelling(abs: &std::path::Path) -> Option<PathBuf> {
    abs.ancestors().find_map(|dir| {
        let rest = abs.strip_prefix(dir).ok()?;
        Some(dunce::canonicalize(dir).ok()?.join(rest))
    })
}

/// Existing run markers remain non-empty while indexing or after an interrupted run.
pub fn indexing_roots(store: &dyn GraphStoreMutExt) -> Vec<String> {
    let repos = repo_scope::registry(store);
    if repos.is_empty() {
        return if store
            .meta_get_key("indexing")
            .is_some_and(|value| !value.is_empty())
        {
            vec!["graph".to_string()]
        } else {
            Vec::new()
        };
    }
    repos
        .into_iter()
        .filter(|repo| {
            store
                .meta_get_key(&repo_scope::meta_key(Some(&repo.label), "indexing"))
                .is_some_and(|value| !value.is_empty())
        })
        .map(|repo| repo.label)
        .collect()
}

/// The files the last index could not read, `(path, reason)`, whose older extractor output the
/// graph kept (every label's record in a multi-repo graph).
pub fn unreadable_files(store: &dyn GraphStoreMutExt) -> Vec<(String, String)> {
    let repos = repo_scope::registry(store);
    let keys = if repos.is_empty() {
        vec![repo_scope::meta_key(None, "unreadable_files")]
    } else {
        repos
            .iter()
            .map(|repo| repo_scope::meta_key(Some(&repo.label), "unreadable_files"))
            .collect()
    };
    keys.iter()
        .flat_map(|key| {
            store
                .meta_get_key(key)
                .unwrap_or_default()
                .lines()
                .filter_map(|line| line.split_once('\t'))
                .map(|(path, reason)| (path.to_string(), reason.to_string()))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// `git -C <root> <args>` → stdout, `None` on any failure. `GIT_OPTIONAL_LOCKS=0`: a probe
/// must never take `index.lock` (an opportunistic `git status` index refresh would race the
/// user's own git commands).
fn git(root: &Path, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    String::from_utf8(out.stdout).ok()
}

/// `(mtime, len)` of a path, `None` when it cannot be read.
fn stamp(p: &Path) -> Option<(SystemTime, u64)> {
    let m = std::fs::metadata(p).ok()?;
    Some((m.modified().unwrap_or(SystemTime::UNIX_EPOCH), m.len()))
}

/// The git directory of the work tree holding `root`, found the way git does: the first
/// ancestor with a `.git` directory, or a `.git` file naming one (`gitdir: …`, a linked
/// worktree). Discovery never walks into a `GIT_CEILING_DIRECTORIES` entry.
fn discover_git_dir(root: &Path) -> Option<PathBuf> {
    let ceilings: Vec<PathBuf> = std::env::var_os("GIT_CEILING_DIRECTORIES")
        .map(|v| std::env::split_paths(&v).collect())
        .unwrap_or_default();
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let ceilings: Vec<PathBuf> = ceilings.iter().map(|c| canon(c)).collect();
    let start = canon(root);
    for dir in start.ancestors() {
        if dir != start && ceilings.iter().any(|c| c == dir) {
            return None;
        }
        let dot = dir.join(".git");
        if dot.is_dir() {
            return Some(dot);
        }
        if dot.is_file() {
            let text = std::fs::read_to_string(&dot).ok()?;
            let target = text.trim().strip_prefix("gitdir:")?.trim();
            let p = Path::new(target);
            return Some(if p.is_absolute() {
                p.to_path_buf()
            } else {
                dir.join(p)
            });
        }
    }
    None
}

/// HEAD's commit read from the git files, no process: a detached sha, or the ref it names in
/// the git dir, the common dir (a linked worktree's `commondir`) or `packed-refs`. `None` for
/// anything else (an unborn branch, a ref format this does not read) — the caller then asks git.
fn read_head(gitdir: &Path) -> Option<String> {
    let head = std::fs::read_to_string(gitdir.join("HEAD")).ok()?;
    let head = head.trim();
    let is_sha =
        |s: &str| (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit());
    let Some(refname) = head.strip_prefix("ref:").map(str::trim) else {
        return is_sha(head).then(|| head.to_string());
    };
    let common = std::fs::read_to_string(gitdir.join("commondir"))
        .ok()
        .map(|c| gitdir.join(c.trim()))
        .unwrap_or_else(|| gitdir.to_path_buf());
    for base in [gitdir, common.as_path()] {
        if let Ok(v) = std::fs::read_to_string(base.join(refname)) {
            let v = v.trim();
            if is_sha(v) {
                return Some(v.to_string());
            }
        }
    }
    let packed = std::fs::read_to_string(common.join("packed-refs")).ok()?;
    packed.lines().find_map(|l| {
        let (sha, name) = l.split_once(' ')?;
        (name.trim() == refname && is_sha(sha)).then(|| sha.to_string())
    })
}

/// The drift status of one file an answer touches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Drift {
    Fresh,
    Modified,
    Deleted,
    /// No digest row: a synthetic / live-collector node, not a file the indexer read.
    NotFileBacked,
    /// The file could not be checked (no root to resolve it against, unreadable).
    Unknown,
}

impl Drift {
    fn mark(self) -> Option<&'static str> {
        match self {
            Drift::Modified => Some("modified"),
            Drift::Deleted => Some("deleted"),
            _ => None,
        }
    }
}

/// What a cached digest is valid for: a file's size and mtime, plus — where the platform has
/// them — its change time and inode. A same-size edit whose mtime was restored (a copy or sync
/// that preserves timestamps) still moves the change time, so it is re-hashed (#372 review).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    mtime: SystemTime,
    size: u64,
    ctime_ns: i128,
    inode: u64,
}

impl FileStamp {
    fn of(meta: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        let (ctime_ns, inode) = {
            use std::os::unix::fs::MetadataExt;
            (
                i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec()),
                meta.ino(),
            )
        };
        #[cfg(not(unix))]
        let (ctime_ns, inode) = (0i128, 0u64);
        Self {
            mtime: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            size: meta.len(),
            ctime_ns,
            inode,
        }
    }
}

/// The root a graph path belongs to: the repo whose `<label>/` prefixes it, else the single
/// unlabelled root.
fn owning_root<'a>(graph_path: &str, roots: &'a [Root]) -> Option<&'a Root> {
    roots
        .iter()
        .find(|r| {
            r.label
                .as_deref()
                .is_some_and(|l| graph_path.starts_with(&repo_scope::prefix(l)))
        })
        .or_else(|| roots.iter().find(|r| r.label.is_none()))
}

/// A graph path on disk: `<label>/rest` joins that repo's root, an un-prefixed path the single
/// root — the rule [`repo_scope::resolve_indexed_path`] applies, with the roots resolved once.
fn resolve_graph_path(graph_path: &str, roots: &[Root]) -> Option<PathBuf> {
    let root = owning_root(graph_path, roots)?;
    let rest = match root.label.as_deref() {
        Some(l) => graph_path.strip_prefix(&repo_scope::prefix(l))?,
        None => graph_path,
    };
    Some(root.path.join(rest))
}

/// The transport-side freshness probe. Holds its OWN store handle (the MCP handler holds only
/// `&dyn GraphRead`, and the repo registry needs [`GraphStoreMutExt`]) and two caches.
pub struct FreshnessProbe {
    db: String,
    store: Option<Box<dyn GraphStoreMutExt>>,
    /// root → (HEAD, graph_version, commits behind) of the last measurement.
    head_cache: HashMap<PathBuf, (String, String, Option<u64>)>,
    /// absolute path → (file identity at the last read, xxh3).
    digest_cache: HashMap<PathBuf, (FileStamp, String)>,
    /// Lower-case extensions an extractor claims, built on first use.
    source_exts: Option<HashSet<String>>,
    /// root → its path inside the work tree (`git rev-parse --show-prefix`), asked once.
    prefix_cache: HashMap<PathBuf, Option<String>>,
    /// root → (what the last `git status` saw, when, its new-file list): reused while HEAD, the
    /// git index and every directory that holds an indexed file are unchanged.
    status_cache: HashMap<PathBuf, (StatusKey, Instant, Option<Vec<String>>)>,
    /// (graph_version, root → the directories that hold indexed files, root included).
    dir_set: Option<(String, HashMap<PathBuf, Vec<PathBuf>>)>,
    /// root → its git directory, discovered once.
    gitdir_cache: HashMap<PathBuf, Option<PathBuf>>,
}

/// Re-run `git status` at least this often even when nothing it is keyed on moved: the one blind
/// spot of the key is a new source file in a directory tree that holds no indexed file yet.
const STATUS_MAX_AGE: Duration = Duration::from_secs(10);

/// What a cached `git status` result is valid for.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StatusKey {
    head: Option<String>,
    index: Option<(SystemTime, u64)>,
    dirs: u64,
}

/// One `git status` of one root: its HEAD and the never-committed files under it.
struct RootStatus {
    head: Option<String>,
    /// Untracked (not ignored) or staged-as-added paths, relative to the root. `None` when git
    /// could not answer.
    new_files: Option<Vec<String>>,
}

impl FreshnessProbe {
    /// A probe over `db`. A store that cannot be opened (or `:memory:`, which no other handle can
    /// see) yields a probe that answers "unknown" — never an error.
    pub fn open(db: &str) -> Self {
        let store = if db == ":memory:" {
            None
        } else {
            wicked_estate_store::open_store_ext(db).ok()
        };
        Self::with_store(db, store)
    }

    /// A probe over an already-open handle (the CLI bridge reuses its own).
    pub fn with_store(db: &str, store: Option<Box<dyn GraphStoreMutExt>>) -> Self {
        Self {
            db: db.to_string(),
            store,
            head_cache: HashMap::new(),
            digest_cache: HashMap::new(),
            source_exts: None,
            prefix_cache: HashMap::new(),
            status_cache: HashMap::new(),
            dir_set: None,
            gitdir_cache: HashMap::new(),
        }
    }

    /// ONE git process per root per call: `git status --porcelain=v2 --branch -z
    /// --untracked-files=normal -- .` gives HEAD (`# branch.oid`) and every untracked or
    /// staged-as-added path under the root. Porcelain paths are relative to the work-tree top,
    /// so the root's own prefix (asked once, cached) is stripped.
    fn git_status(&mut self, root: &Path) -> RootStatus {
        let Some(out) = git(
            root,
            &[
                "status",
                "--porcelain=v2",
                "--branch",
                "-z",
                // `all`, not `normal`: `normal` reports a new directory as one `? dir/` entry and
                // hides every file inside it (#372 review).
                "--untracked-files=all",
                // A staged rename/copy is then an added path (`1 A.`), not a `2 R` pair.
                "--no-renames",
                "--",
                ".",
            ],
        ) else {
            return RootStatus {
                head: None,
                new_files: None,
            };
        };
        let prefix = self
            .prefix_cache
            .entry(root.to_path_buf())
            .or_insert_with(|| {
                git(root, &["rev-parse", "--show-prefix"]).map(|s| s.trim().to_string())
            })
            .clone()
            .unwrap_or_default();
        let mut head = None;
        let mut new_files = Vec::new();
        let mut records = out.split('\0');
        while let Some(rec) = records.next() {
            if let Some(oid) = rec.strip_prefix("# branch.oid ") {
                head = (oid != "(initial)").then(|| oid.to_string());
            } else if let Some(path) = rec.strip_prefix("? ") {
                new_files.push(path.to_string());
            } else if rec.starts_with("1 A") && !rec.starts_with("1 AD") {
                // `1 XY sub mH mI mW hH hI path`: X = A is staged-as-added; Y = D means it was
                // deleted again from the work tree, so there is no new file to count.
                if let Some(path) = rec.splitn(9, ' ').nth(8) {
                    new_files.push(path.to_string());
                }
            } else if rec.starts_with("2 ") {
                // Not produced with --no-renames; a rename carries its original path next.
                records.next();
            }
        }
        let new_files = new_files
            .into_iter()
            .filter_map(|p| p.strip_prefix(prefix.as_str()).map(str::to_string))
            .collect();
        RootStatus {
            head,
            new_files: Some(new_files),
        }
    }

    /// Commit-level freshness, measured now (HEAD per call from [`Self::root_status`]; the
    /// `rev-list` count cached on `(root, HEAD, graph_version)`).
    fn commit_report(&mut self, roots: &[(Root, RootStatus)]) -> (StalenessReport, Vec<Value>) {
        let Some(store) = self.store.as_deref() else {
            return (
                StalenessReport {
                    unknown: vec![format!(
                        "{} (no readable graph)",
                        wicked_estate_store::display_spec(&self.db)
                    )],
                    ..Default::default()
                },
                vec![],
            );
        };
        let graph_version = store.meta_get_key("graph_version").unwrap_or_default();
        let mut report = StalenessReport::default();
        let mut rows = Vec::new();
        for (root, status) in roots {
            let n = match &status.head {
                Some(h) => match self.head_cache.get(&root.path) {
                    Some((ch, cv, n)) if ch == h && *cv == graph_version => *n,
                    _ => {
                        let n = commits_behind_since(&root.path, root.indexed.as_deref(), &self.db);
                        self.head_cache
                            .insert(root.path.clone(), (h.clone(), graph_version.clone(), n));
                        n
                    }
                },
                // Not a git work tree (or git absent): the mtime fallback still applies.
                None => commits_behind_since(&root.path, root.indexed.as_deref(), &self.db),
            };
            record(&mut report, root, n);
            rows.push(json!({
                "label": root.label,
                "root": root.recorded,
                "commits_behind": n,
                "head": status.head,
                "indexed": root.indexed,
            }));
        }
        (report, rows)
    }

    /// HEAD and the new-file list of one root, spawning NO process in the steady state (#351
    /// bench: a process spawn alone is ~2 ms on an idle host and tens of ms on a loaded one).
    /// HEAD is read from the git files every call — exact. The new-file list is the last
    /// `git status`, re-run when HEAD, the git index or any directory that holds an indexed file
    /// changes (a new file changes its directory's mtime), and at least every
    /// [`STATUS_MAX_AGE`].
    fn root_status(&mut self, root: &Path) -> RootStatus {
        let gitdir = self
            .gitdir_cache
            .entry(root.to_path_buf())
            .or_insert_with(|| discover_git_dir(root))
            .clone();
        let Some(gitdir) = gitdir else {
            // Not a git work tree: no HEAD, no new-file list; commits fall back to the mtime.
            return RootStatus {
                head: None,
                new_files: None,
            };
        };
        // The file read is exact for every ordinary layout; a ref format it does not read (reftable,
        // a multi-hop symref) falls back to git, so HEAD is never silently `null` (#372 review).
        let head = read_head(&gitdir).or_else(|| {
            git(root, &["rev-parse", "--verify", "HEAD"]).map(|s| s.trim().to_string())
        });
        let key = StatusKey {
            head: head.clone(),
            index: stamp(&gitdir.join("index")),
            dirs: self.dirs_fingerprint(root),
        };
        if let Some((k, at, files)) = self.status_cache.get(root) {
            if *k == key && at.elapsed() < STATUS_MAX_AGE {
                return RootStatus {
                    head,
                    new_files: files.clone(),
                };
            }
        }
        let fresh = self.git_status(root);
        self.status_cache.insert(
            root.to_path_buf(),
            (key, Instant::now(), fresh.new_files.clone()),
        );
        RootStatus {
            // The file read is authoritative; git's answer only fills a ref format it cannot read.
            head: head.or(fresh.head),
            new_files: fresh.new_files,
        }
    }

    /// A fingerprint of the mtimes of every directory under `root` that holds an indexed file
    /// (and `root`). The set is rebuilt when the graph version changes.
    fn dirs_fingerprint(&mut self, root: &Path) -> u64 {
        use std::hash::{Hash, Hasher};
        let Some(store) = self.store.as_deref() else {
            return 0;
        };
        let version = store.meta_get_key("graph_version").unwrap_or_default();
        if self.dir_set.as_ref().is_none_or(|(v, _)| *v != version) {
            let mut by_root: HashMap<PathBuf, BTreeSet<PathBuf>> = HashMap::new();
            let all_roots = roots(store, &self.db);
            for f in store.indexed_files().unwrap_or_default() {
                // The same resolution `drift` uses (label prefix, else the single root), so a
                // db-relative root or a nested repo cannot leave a root's directory set empty.
                let Some(r) = owning_root(&f, &all_roots) else {
                    continue;
                };
                let Some(abs) = resolve_graph_path(&f, std::slice::from_ref(r)) else {
                    continue;
                };
                let set = by_root.entry(r.path.clone()).or_default();
                let mut dir = abs.parent();
                while let Some(d) = dir {
                    if !d.starts_with(&r.path) || !set.insert(d.to_path_buf()) {
                        break;
                    }
                    dir = d.parent();
                }
            }
            self.dir_set = Some((
                version,
                by_root
                    .into_iter()
                    .map(|(k, v)| (k, v.into_iter().collect()))
                    .collect(),
            ));
        }
        let mut h = std::collections::hash_map::DefaultHasher::new();
        stamp(root).hash(&mut h);
        if let Some((_, dirs)) = &self.dir_set {
            for d in dirs.get(root).map(Vec::as_slice).unwrap_or(&[]) {
                stamp(d).hash(&mut h);
            }
        }
        h.finish()
    }

    /// Every root with its one `git status`.
    fn root_statuses(&mut self) -> Vec<(Root, RootStatus)> {
        let Some(store) = self.store.as_deref() else {
            return vec![];
        };
        let roots = roots(store, &self.db);
        roots
            .into_iter()
            .map(|r| {
                let st = self.root_status(&r.path);
                (r, st)
            })
            .collect()
    }

    /// Drift of one graph path against the bytes that were indexed. `roots` (computed once per
    /// call) map the path to disk: `<label>/rest` joins that repo's root, an un-prefixed path the
    /// single root — the rule [`repo_scope::resolve_indexed_path`] applies, without re-reading
    /// the registry per file.
    fn drift(&mut self, graph_path: &str, roots: &[Root]) -> Drift {
        let Some(store) = self.store.as_deref() else {
            return Drift::Unknown;
        };
        let indexed = match store.file_digest(graph_path) {
            Ok(Some(d)) => d,
            Ok(None) => return Drift::NotFileBacked,
            Err(_) => return Drift::Unknown,
        };
        let Some(abs) = resolve_graph_path(graph_path, roots)
            .or_else(|| repo_scope::resolve_indexed_path(store, graph_path))
        else {
            return Drift::Unknown;
        };
        let abs = if abs.is_absolute() {
            abs
        } else {
            recorded_root_path(&abs.to_string_lossy(), &self.db)
        };
        let meta = match std::fs::metadata(&abs) {
            Ok(m) => m,
            // A root this machine does not have (a shared team graph indexed from another
            // checkout, or a moved repo) says nothing about the file: unknown, never "deleted".
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return match owning_root(graph_path, roots) {
                    Some(root) if !root.path.is_dir() => Drift::Unknown,
                    _ => Drift::Deleted,
                };
            }
            Err(_) => return Drift::Unknown,
        };
        let stamp = FileStamp::of(&meta);
        // A file with a sidecar (APEXlang `application.apx`, #316) is digested with it, exactly as
        // the indexer did, and never cached: the host's stamp does not see a sidecar edit.
        let sidecar = wicked_estate_extract::apexlang::export_metadata_sidecar(&abs);
        // The sidecar is read as the indexer reads it: confined to the owning repo root (a
        // symlink out of the repo counts as absent, as it did at index time). A sidecar that is
        // there but cannot be read makes the verdict unknown, never a guess either way.
        let meta = match &sidecar {
            None => None,
            Some(p) => match std::fs::metadata(p) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(_) => return Drift::Unknown,
                Ok(_) => {
                    // Canonical paths, as `ConfinedRoot` compares them; only a sidecar that
                    // resolves OUTSIDE the root counts as absent, a failed resolution is unknown.
                    let Some(root) =
                        owning_root(graph_path, roots).and_then(|r| r.path.canonicalize().ok())
                    else {
                        return Drift::Unknown;
                    };
                    match p.canonicalize() {
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                        Err(_) => return Drift::Unknown,
                        Ok(canon) if !canon.starts_with(&root) => None,
                        Ok(canon) => match std::fs::read(canon) {
                            Ok(b) => Some(b),
                            Err(_) => return Drift::Unknown,
                        },
                    }
                }
            },
        };
        let digest = match self.digest_cache.get(&abs) {
            Some((st, d)) if *st == stamp && sidecar.is_none() => d.clone(),
            _ => match std::fs::read(&abs) {
                Ok(bytes) => {
                    let d = crate::source_digest(&bytes, meta.as_deref());
                    if sidecar.is_none() {
                        self.digest_cache.insert(abs.clone(), (stamp, d.clone()));
                    }
                    d
                }
                Err(_) => return Drift::Unknown,
            },
        };
        if digest == indexed {
            Drift::Fresh
        } else {
            Drift::Modified
        }
    }

    /// New source files under every root that the graph has never indexed (R3): untracked
    /// (respecting `.gitignore`) or staged-as-added, with an extension an extractor claims, and
    /// no digest row. `None` when no root could be asked.
    pub fn unindexed_files(&mut self) -> Option<usize> {
        let statuses = self.root_statuses();
        self.count_unindexed(&statuses)
    }

    fn count_unindexed(&mut self, statuses: &[(Root, RootStatus)]) -> Option<usize> {
        // The extensions `index_path` admits: every `languages.toml` row (data, so a new
        // language is covered with no code change), the grammar-less line extractors, and the
        // binary documents the converter reads.
        let exts = self
            .source_exts
            .get_or_insert_with(|| {
                wicked_estate_extract::registry()
                    .into_iter()
                    .flat_map(|l| l.ext.into_iter())
                    .map(|e| e.to_ascii_lowercase())
                    .collect()
            })
            .clone();
        let store = self.store.as_deref()?;
        let mut count = 0usize;
        let mut asked = false;
        for (root, status) in statuses {
            // One root that could not be asked makes the whole count unknown: a partial count
            // presented as complete is the R3 failure (#372 review).
            let Some(files) = &status.new_files else {
                return None;
            };
            asked = true;
            for rel in files {
                let ext = Path::new(rel)
                    .extension()
                    .map(|e| e.to_string_lossy().to_ascii_lowercase());
                if !ext.is_some_and(|e| {
                    exts.contains(&e)
                        || crate::is_grammarless_ext(&e)
                        || wicked_estate_extract::doc_convert::is_doc_ext(&e)
                }) {
                    continue;
                }
                if !root.path.join(rel).is_file() {
                    continue; // listed by a cached status, gone since
                }
                let graph_path = repo_scope::namespaced(root.label.as_deref(), rel);
                match store.file_digest(&graph_path) {
                    Ok(None) => count += 1,
                    Ok(Some(_)) => {}
                    Err(_) => return None,
                }
            }
        }
        asked.then_some(count)
    }

    /// How many indexed files differ from the bytes on disk (`modified` or `deleted`) — the
    /// whole-graph count `stats --json` reports. `None` when the graph cannot be read.
    pub fn dirty_indexed_files(&mut self) -> Option<usize> {
        let store = self.store.as_deref()?;
        let files = store.indexed_files().ok()?;
        let roots = roots(store, &self.db);
        if roots.is_empty() && !files.is_empty() {
            return None;
        }
        let mut dirty = 0usize;
        for f in &files {
            match self.drift(f, &roots) {
                Drift::Modified | Drift::Deleted => dirty += 1,
                // An unreadable file is not a clean one: the count is unknown (#372 review).
                Drift::Unknown => return None,
                Drift::Fresh | Drift::NotFileBacked => {}
            }
        }
        Some(dirty)
    }

    /// Annotate one retrieval response in place: replace the retrieval layer's placeholder with
    /// the real statements, add the `freshness` block, and mark drifted rows `"stale"`.
    pub fn annotate(&mut self, content: &mut Value, diags: &mut Vec<String>) {
        diags.retain(|d| d != wicked_estate_retrieve::STALENESS_PLACEHOLDER);
        let statuses = self.root_statuses();
        let (report, root_rows) = self.commit_report(&statuses);
        diags.extend(report.statements(&self.db));
        let indexing = self
            .store
            .as_deref()
            .map(indexing_roots)
            .unwrap_or_default();
        for label in &indexing {
            diags.push(format!(
                "INDEXING: {label} is being indexed (or an index was interrupted) - \
                 results may mix old and new files and miss cross-file edges; re-run index if no run is active"
            ));
        }
        let skipped_documents = self
            .store
            .as_deref()
            .map(crate::skipped_documents)
            .unwrap_or_default();
        if !skipped_documents.is_empty() {
            let examples = skipped_documents
                .iter()
                .take(3)
                .map(|(path, reason)| format!("{path}: {reason}"))
                .collect::<Vec<_>>()
                .join("; ");
            diags.push(format!(
                "DOC-SKIPPED: {} document(s) in the tree are not in the index (e.g. {examples}); \
                 see wicked-estate stats --json",
                skipped_documents.len()
            ));
        }
        if let Some(store) = self.store.as_deref() {
            if let Some(object) = content
                .as_object_mut()
                .filter(|object| object.contains_key("crossings") && !object.contains_key("link"))
            {
                let (links, lines) = crate::link::answer_annotation(
                    store,
                    &self.db,
                    wicked_estate_retrieve::LINK_RESERVE,
                );
                diags.extend(lines);
                object.insert("link".to_string(), links);
            }
            for (path, reason) in unreadable_files(store) {
                diags.push(format!(
                    "UNREADABLE: {path}: {reason} (old extractor output kept; retried each run)"
                ));
            }
        }

        let mut files: BTreeSet<String> = BTreeSet::new();
        collect_files(content, &mut files);
        let mut status: BTreeMap<String, Drift> = BTreeMap::new();
        let root_list: Vec<Root> = statuses.iter().map(|(r, _)| r.clone()).collect();
        for f in &files {
            let d = self.drift(f, &root_list);
            status.insert(f.clone(), d);
        }
        let stale: Vec<(&String, &'static str)> = status
            .iter()
            .filter_map(|(f, d)| d.mark().map(|m| (f, m)))
            .collect();
        let checked = status
            .values()
            .filter(|d| matches!(d, Drift::Fresh | Drift::Modified | Drift::Deleted))
            .count();
        let not_file_backed = status
            .values()
            .filter(|d| **d == Drift::NotFileBacked)
            .count();
        let unknown_files = status.values().filter(|d| **d == Drift::Unknown).count();
        let unindexed = self.count_unindexed(&statuses);

        if !stale.is_empty() {
            let named: Vec<String> = stale
                .iter()
                .take(5)
                .map(|(f, m)| format!("{f} {m}"))
                .collect();
            diags.push(format!(
                "STALENESS: {} of {checked} file(s) in this answer differ from the index ({}{}) \
                 — rows marked \"stale\"; re-run `wicked-estate index` to refresh",
                stale.len(),
                named.join(", "),
                if stale.len() > 5 { ", …" } else { "" }
            ));
        }
        if unknown_files > 0 {
            diags.push(format!(
                "STALENESS: drift unknown for {unknown_files} file(s) in this answer — they could \
                 not be read against the index"
            ));
        }
        if let Some(n) = unindexed.filter(|n| *n > 0) {
            diags.push(format!(
                "STALENESS: {n} new source file(s) not in the graph — dependents may be missing"
            ));
        }

        let marks: HashMap<&str, &str> = stale.iter().map(|(f, m)| (f.as_str(), *m)).collect();
        let worst = if report.unknown.is_empty() && report.checked > 0 {
            report.worst
        } else {
            None
        };
        let block = json!({
            "commits_behind": worst,
            "indexing": indexing,
            "skipped_documents": skipped_documents.len(),
            "roots": root_rows,
            "stale_files": stale
                .iter()
                .take(STALE_FILES_CAP)
                .map(|(f, m)| json!({"file": f, "status": m}))
                .collect::<Vec<_>>(),
            "stale_files_total": stale.len(),
            "unindexed_files": unindexed,
            "checked_files": checked,
            "not_file_backed": not_file_backed,
        });
        let Some(obj) = content.as_object_mut() else {
            // A non-object answer (none today) carries the diagnostics only.
            return;
        };
        obj.insert("freshness".to_string(), block);
        // R4: annotation must not push a reply the tool sized to the budget past it. First the
        // row marks go (the block still names every drifted file), then the block's detail
        // lists (its counts stay).
        let size = |c: &Value, d: &[String]| {
            serde_json::to_string(c).map(|s| s.len()).unwrap_or(0)
                + d.iter().map(|x| x.len() + 1).sum::<usize>()
        };
        let budget = wicked_estate_retrieve::R4_CHAR_BUDGET;
        if !marks.is_empty() {
            let before = content.clone();
            mark_rows(content, &marks);
            if size(content, diags) > budget {
                *content = before;
                diags.push(
                    "STALENESS: row marks omitted to stay within the R4 budget; see \
                     freshness.stale_files"
                        .to_string(),
                );
            }
        }
        if size(content, diags) > budget {
            if let Some(b) = content.get_mut("freshness").and_then(Value::as_object_mut) {
                b.insert("stale_files".to_string(), json!([]));
                b.insert("roots".to_string(), json!([]));
            }
            // One line for both cuts — the marks line pointed at the list just emptied.
            diags.retain(|d| !d.starts_with("STALENESS: row marks omitted"));
            diags.push(
                "STALENESS: row marks and freshness detail lists omitted to stay within the R4 \
                 budget; the freshness counts are complete"
                    .to_string(),
            );
        }
    }
}

/// Every string value under a key named `file`, anywhere in `v` (rows, hops, summaries). No
/// per-tool code: R4 bounds the content, so the walk is bounded too.
fn collect_files(v: &Value, out: &mut BTreeSet<String>) {
    match v {
        Value::Object(map) => {
            for (k, child) in map {
                if k == "freshness" {
                    continue;
                }
                match (k.as_str(), child) {
                    ("file", Value::String(f)) if !f.is_empty() => {
                        out.insert(f.clone());
                    }
                    // Path lists: `files`, `dominant_files`, … — `Communities` names its files
                    // this way, not under `file` (#372 review).
                    (key, Value::Array(items)) if key == "files" || key.ends_with("_files") => {
                        for item in items {
                            match item {
                                Value::String(f) if !f.is_empty() => {
                                    out.insert(f.clone());
                                }
                                other => collect_files(other, out),
                            }
                        }
                    }
                    _ => collect_files(child, out),
                }
            }
        }
        Value::Array(items) => items.iter().for_each(|i| collect_files(i, out)),
        _ => {}
    }
}

/// Add `"stale": <status>` to every object whose `file` drifted.
fn mark_rows(v: &mut Value, marks: &HashMap<&str, &str>) {
    match v {
        Value::Object(map) => {
            let hit = map
                .get("file")
                .and_then(Value::as_str)
                .and_then(|f| marks.get(f).copied());
            if let Some(m) = hit {
                map.insert("stale".to_string(), json!(m));
            }
            for (k, child) in map.iter_mut() {
                if k != "freshness" {
                    mark_rows(child, marks);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|i| mark_rows(i, marks)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A team graph spec carries its password; no freshness statement repeats it.
    #[test]
    fn a_probe_without_a_store_never_repeats_the_spec_credential() {
        // ggignore: a made-up test credential.
        let spec = "postgres://u:pr0be-s3cret@db.invalid/estate?schema=estate_graph";
        let mut probe = FreshnessProbe::with_store(spec, None);
        let mut content = json!({});
        let mut diags = vec![];
        probe.annotate(&mut content, &mut diags);
        let all = format!("{content} {diags:?}");
        assert!(all.contains("no readable graph"), "{all}");
        assert!(
            !all.contains("pr0be-s3cret") && !all.contains("db.invalid"),
            "{all}"
        );
    }

    /// Team mode: a shared graph records the indexer's root. On a machine without that checkout
    /// its files are unknown, not "deleted"; a file missing under a root that IS here still is.
    #[test]
    fn a_root_this_machine_does_not_have_marks_no_file_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.ts"), "export function f() {}\n").unwrap();
        std::fs::write(root.join("b.ts"), "export function g() {}\n").unwrap();
        let mut store = wicked_estate_store::SqliteStore::in_memory().unwrap();
        crate::index_path_as(&mut store, &root, None).unwrap();
        let mut probe = FreshnessProbe::with_store(":memory:", Some(Box::new(store)));
        let rs = roots(probe.store.as_deref().unwrap(), ":memory:");
        assert_eq!(rs.len(), 1, "fixture: one recorded root");
        assert_eq!(probe.drift("a.ts", &rs), Drift::Fresh);
        std::fs::remove_file(root.join("a.ts")).unwrap();
        assert_eq!(probe.drift("a.ts", &rs), Drift::Deleted);
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(probe.drift("b.ts", &rs), Drift::Unknown);
    }

    #[test]
    fn annotate_reports_skipped_documents_until_record_is_cleared() {
        for label in [None, Some("ledger")] {
            let root = tempfile::tempdir().unwrap();
            let mut store = wicked_estate_store::SqliteStore::in_memory().unwrap();
            if let Some(label) = label {
                store.meta_set_key("repo_labels", r#"["ledger","other"]"#);
                for repo in [label, "other"] {
                    store.meta_set_key(
                        &repo_scope::meta_key(Some(repo), "root"),
                        &root.path().to_string_lossy(),
                    );
                }
                store.meta_set_key("skipped_documents", "ignored.pdf\tignored");
                store.meta_set_key(
                    &repo_scope::meta_key(Some("other"), "skipped_documents"),
                    "other/z.pdf\tno text",
                );
            }
            let key = repo_scope::meta_key(label, "skipped_documents");
            let paths: Vec<_> = ["a.pdf", "b.pdf", "c.pdf", "d.pdf"]
                .iter()
                .map(|path| repo_scope::namespaced(label, path))
                .collect();
            let record = paths
                .iter()
                .rev()
                .map(|path| format!("{path}\tno text"))
                .collect::<Vec<_>>()
                .join("\n");
            store.meta_set_key(&key, &record);
            let mut probe = FreshnessProbe::with_store(":memory:", Some(Box::new(store)));
            let mut content = json!({});
            let mut diags = vec![];
            probe.annotate(&mut content, &mut diags);
            let skipped: Vec<_> = diags
                .iter()
                .filter(|diag| diag.starts_with("DOC-SKIPPED:"))
                .collect();
            let count = if label.is_some() { 5 } else { 4 };
            assert_eq!(content["freshness"]["skipped_documents"], json!(count));
            assert_eq!(
                skipped,
                vec![&format!(
                    "DOC-SKIPPED: {count} document(s) in the tree are not in the index \
                     (e.g. {}: no text; {}: no text; {}: no text); \
                     see wicked-estate stats --json",
                    paths[0], paths[1], paths[2]
                )]
            );

            let store = probe.store.as_mut().unwrap();
            store.meta_set_key(&key, "");
            if label.is_some() {
                store.meta_set_key(
                    &repo_scope::meta_key(Some("other"), "skipped_documents"),
                    "",
                );
            }
            let mut content = json!({});
            let mut diags = vec![];
            probe.annotate(&mut content, &mut diags);
            assert_eq!(content["freshness"]["skipped_documents"], json!(0));
            assert!(!diags.iter().any(|diag| diag.starts_with("DOC-SKIPPED:")));
        }
    }

    #[test]
    fn crossing_answers_carry_live_link_status_after_member_reindex() {
        let root = tempfile::tempdir().unwrap();
        let mut store = wicked_estate_store::SqliteStore::in_memory().unwrap();
        for label in ["provider", "consumer"] {
            let dir = root.path().join(label);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("a.ts"), "export function f() {}\n").unwrap();
            crate::index_path_as(&mut store, &dir, Some(label)).unwrap();
        }
        crate::link::link_project(&mut store, "p", &["provider".into(), "consumer".into()])
            .unwrap();
        let mut probe = FreshnessProbe::with_store(":memory:", Some(Box::new(store)));
        let mut content = json!({"crossings": []});
        let mut diags = vec![];
        probe.annotate(&mut content, &mut diags);
        assert_eq!(content["link"][0]["project"], "p");
        assert_eq!(content["link"][0]["stale"], false);
        assert!(!diags.iter().any(|d| d.starts_with("LINK-STALE:")));

        crate::index_path_as(
            probe.store.as_mut().unwrap().as_mut(),
            &root.path().join("consumer"),
            Some("consumer"),
        )
        .unwrap();
        let mut content = json!({"crossings": []});
        let mut diags = vec![];
        probe.annotate(&mut content, &mut diags);
        assert_eq!(content["link"][0]["stale"], true);
        assert_eq!(content["link"][0]["stale_labels"], json!(["consumer"]));
        assert!(diags.iter().any(|d| {
            d.starts_with("LINK-STALE: project 'p'")
                && d.contains("members re-indexed or removed: consumer")
                && d.contains("wicked-estate link --db :memory: --project p --labels ")
        }));

        let mut content = json!({"rows": []});
        probe.annotate(&mut content, &mut vec![]);
        assert!(content.get("link").is_none());
        let mut content = json!({"crossings": [], "link": [{"existing": true}]});
        let mut diags = vec![];
        probe.annotate(&mut content, &mut diags);
        assert_eq!(content["link"], json!([{"existing": true}]));
        assert!(!diags.iter().any(|d| d.starts_with("LINK-STALE:")));
    }

    /// Index `labels` as tiny one-file repos into an in-memory store and link them as project `p`.
    fn linked_probe(root: &std::path::Path, labels: &[String]) -> FreshnessProbe {
        linked_probe_as(root, "p", labels)
    }

    fn linked_probe_as(root: &std::path::Path, project: &str, labels: &[String]) -> FreshnessProbe {
        let mut store = wicked_estate_store::SqliteStore::in_memory().unwrap();
        for label in labels {
            let dir = root.join(label);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("a.ts"), "export function f() {}\n").unwrap();
            crate::index_path_as(&mut store, &dir, Some(label)).unwrap();
        }
        crate::link::link_project(&mut store, project, labels).unwrap();
        FreshnessProbe::with_store(":memory:", Some(Box::new(store)))
    }

    /// #559 item 1: the `link` array and the LINK-STALE / LINK lines fit in LINK_RESERVE together,
    /// on a stale project with many long-named members, and every cut is counted. On main the
    /// LINK-STALE line alone listed every member twice (reason and `--labels`), unbounded.
    #[test]
    fn link_block_and_its_diagnostics_fit_the_link_reserve_559() {
        let root = tempfile::tempdir().unwrap();
        let labels: Vec<String> = (0..30)
            .map(|i| format!("member_{i:02}_with_a_rather_long_descriptive_label"))
            .collect();
        let mut probe = linked_probe(root.path(), &labels);
        for label in &labels {
            crate::index_path_as(
                probe.store.as_mut().unwrap().as_mut(),
                &root.path().join(label),
                Some(label),
            )
            .unwrap();
        }
        let mut content = json!({"crossings": []});
        let mut diags = vec![];
        probe.annotate(&mut content, &mut diags);
        let link_lines: Vec<&String> = diags
            .iter()
            .filter(|d| d.starts_with("LINK-STALE:") || d.starts_with("LINK:"))
            .collect();
        let used = content["link"].to_string().len()
            + link_lines.iter().map(|d| d.len() + 1).sum::<usize>();
        assert!(
            used <= wicked_estate_retrieve::LINK_RESERVE,
            "link block + lines = {used} chars: {link_lines:?}"
        );
        let row = &content["link"][0];
        assert_eq!(row["stale"], true, "{row}");
        let kept = |list: &str| row[list].as_array().map_or(0, Vec::len) as u64;
        let cut = |count: &str| row[count].as_u64().unwrap_or(0);
        assert_eq!(kept("coverage") + cut("coverage_omitted"), 30, "{row}");
        assert_eq!(
            kept("stale_labels") + cut("stale_labels_omitted"),
            30,
            "{row}"
        );
        assert!(
            link_lines.iter().any(|d| d.starts_with("LINK-STALE:")),
            "{link_lines:?}"
        );
        assert!(
            link_lines
                .iter()
                .any(|d| d.starts_with("LINK: member entries omitted")),
            "{link_lines:?}"
        );
    }

    /// #559 item 2: the suggested relink names only members still in the graph. A member whose
    /// label was unregistered stays in coverage (and is reported stale), but `link --labels` with
    /// it would fail.
    #[test]
    fn relink_command_names_only_members_still_in_the_graph_559() {
        let root = tempfile::tempdir().unwrap();
        let labels: Vec<String> = ["provider", "consumer", "retired"]
            .map(String::from)
            .to_vec();
        let mut probe = linked_probe(root.path(), &labels);
        // What a removal leaves: the label no longer in the registry the indexer writes
        // (repo_scope.rs `write_record`: a JSON array of labels under `repo_labels`).
        probe
            .store
            .as_mut()
            .unwrap()
            .meta_put("repo_labels", r#"["consumer","provider"]"#)
            .unwrap();
        let mut content = json!({"crossings": []});
        let mut diags = vec![];
        probe.annotate(&mut content, &mut diags);
        assert_eq!(content["link"][0]["stale_labels"], json!(["retired"]));
        let line = diags
            .iter()
            .find(|d| d.starts_with("LINK-STALE: project 'p'"))
            .expect("a LINK-STALE line");
        assert!(
            line.contains("members re-indexed or removed: retired"),
            "{line}"
        );
        let (_, command) = line.split_once("--labels ").expect("a relink command");
        let named: Vec<&str> = command.trim_end_matches('`').split(',').collect();
        assert_eq!(named.len(), 2, "{line}");
        assert!(!named.contains(&"retired"), "{line}");
    }

    /// #559 review: after an incomplete first link (no coverage recorded) the relink command
    /// still names the project's members, taken from the members the link recorded; a database
    /// path with a space is shell-quoted.
    #[test]
    fn relink_command_names_recorded_members_and_quotes_the_db_559() {
        let root = tempfile::tempdir().unwrap();
        let labels: Vec<String> = ["provider", "consumer"].map(String::from).to_vec();
        let mut probe = linked_probe(root.path(), &labels);
        probe.db = "my graphs/graph.db".to_string();
        let store = probe.store.as_mut().unwrap();
        // What an incomplete first link leaves: no coverage (link.rs `link_inner`).
        store.meta_put("link:p:coverage", "[]").unwrap();
        crate::index_path_as(
            store.as_mut(),
            &root.path().join("consumer"),
            Some("consumer"),
        )
        .unwrap();
        let mut content = json!({"crossings": []});
        let mut diags = vec![];
        probe.annotate(&mut content, &mut diags);
        let line = diags
            .iter()
            .find(|d| d.starts_with("LINK-STALE: project 'p'"))
            .expect("a LINK-STALE line");
        assert!(
            line.contains("link --db 'my graphs/graph.db' --project p --labels "),
            "{line}"
        );
        let (_, command) = line.split_once("--labels ").unwrap();
        let mut named: Vec<&str> = command.trim_end_matches('`').split(',').collect();
        named.sort();
        assert_eq!(named, ["consumer", "provider"], "{line}");
    }

    /// #559 review: a very long database path and a long `last_error` still fit LINK_RESERVE:
    /// the stale lines fold to a form that echoes no stored value, and `last_error` is cut.
    #[test]
    fn link_block_fits_with_a_long_db_path_and_last_error_559() {
        let root = tempfile::tempdir().unwrap();
        let labels: Vec<String> = ["provider", "consumer"].map(String::from).to_vec();
        let mut probe = linked_probe(root.path(), &labels);
        probe.db = format!("/{}/graph.db", "deep".repeat(300));
        probe
            .store
            .as_mut()
            .unwrap()
            .meta_put("link:p:last_error", &"E".repeat(5_000))
            .unwrap();
        let mut content = json!({"crossings": []});
        let mut diags = vec![];
        probe.annotate(&mut content, &mut diags);
        let link_lines: Vec<&String> = diags
            .iter()
            .filter(|d| d.starts_with("LINK-STALE:") || d.starts_with("LINK:"))
            .collect();
        let used = content["link"].to_string().len()
            + link_lines.iter().map(|d| d.len() + 1).sum::<usize>();
        assert!(
            used <= wicked_estate_retrieve::LINK_RESERVE,
            "{used} chars: {link_lines:?} {}",
            content["link"]
        );
        assert_eq!(content["link"][0]["last_error_truncated"], true);
        assert!(link_lines.iter().any(|d| d.starts_with("LINK-STALE:")));
        // A placeholder pasted into sh must stay one inert word, never a redirection.
        for line in &link_lines {
            assert!(
                !line.contains(" <graph.db>") && !line.contains(" <id>"),
                "bare placeholder: {line}"
            );
        }
    }

    /// The link block, its lines and every annotation byte: (used chars, the lines).
    fn link_block_size(probe: &mut FreshnessProbe) -> (usize, Vec<String>, serde_json::Value) {
        let mut content = json!({"crossings": []});
        let mut diags = vec![];
        probe.annotate(&mut content, &mut diags);
        let link_lines: Vec<String> = diags
            .into_iter()
            .filter(|d| d.starts_with("LINK-STALE:") || d.starts_with("LINK:"))
            .collect();
        let used = content["link"].to_string().len()
            + link_lines.iter().map(|d| d.len() + 1).sum::<usize>();
        (used, link_lines, content["link"].clone())
    }

    /// #559 review round 2: `last_error` is capped by its serialized length, so control
    /// characters (six bytes each as `\u0001`) cannot carry it past the reserve.
    #[test]
    fn link_block_fits_with_control_characters_in_last_error_559() {
        let root = tempfile::tempdir().unwrap();
        let labels: Vec<String> = ["provider", "consumer"].map(String::from).to_vec();
        let mut probe = linked_probe(root.path(), &labels);
        probe
            .store
            .as_mut()
            .unwrap()
            .meta_put("link:p:last_error", &"\u{1}".repeat(5_000))
            .unwrap();
        let (used, lines, link) = link_block_size(&mut probe);
        assert!(
            used <= wicked_estate_retrieve::LINK_RESERVE,
            "{used} chars: {lines:?} {link}"
        );
        assert_eq!(link[0]["last_error_truncated"], true, "{link}");
    }

    /// #559 review round 2: a long project id with a stale member. The stale line folds to the
    /// form that names no project, and the omitted-entries line must not echo the id either.
    #[test]
    fn link_block_fits_with_a_long_project_id_559() {
        let root = tempfile::tempdir().unwrap();
        let labels: Vec<String> = ["provider", "consumer"].map(String::from).to_vec();
        let project = "q".repeat(700);
        let mut probe = linked_probe_as(root.path(), &project, &labels);
        crate::index_path_as(
            probe.store.as_mut().unwrap().as_mut(),
            &root.path().join("provider"),
            Some("provider"),
        )
        .unwrap();
        let (used, lines, link) = link_block_size(&mut probe);
        assert!(
            used <= wicked_estate_retrieve::LINK_RESERVE,
            "{used} chars: {lines:?} {link}"
        );
        assert_eq!(link[0]["stale"], true, "{link}");
        assert!(
            lines.iter().any(|d| d.starts_with("LINK-STALE:")),
            "{lines:?}"
        );
    }

    #[test]
    fn crossing_answers_distinguish_no_links_from_no_store() {
        let store = wicked_estate_store::SqliteStore::in_memory().unwrap();
        let mut probe = FreshnessProbe::with_store(":memory:", Some(Box::new(store)));
        let mut content = json!({"crossings": []});
        probe.annotate(&mut content, &mut vec![]);
        assert_eq!(content["link"], json!([]));

        let mut probe = FreshnessProbe::open(":memory:");
        let mut content = json!({"crossings": []});
        probe.annotate(&mut content, &mut vec![]);
        assert!(content.get("link").is_none());
    }

    #[test]
    fn annotate_reports_unreadable_files_until_record_is_cleared() {
        for label in [None, Some("ledger")] {
            let root = tempfile::tempdir().unwrap();
            let mut store = wicked_estate_store::SqliteStore::in_memory().unwrap();
            if let Some(label) = label {
                store.meta_set_key("repo_labels", r#"["ledger","other"]"#);
                for repo in [label, "other"] {
                    store.meta_set_key(
                        &repo_scope::meta_key(Some(repo), "root"),
                        &root.path().to_string_lossy(),
                    );
                }
                store.meta_set_key(&repo_scope::meta_key(Some("other"), "unreadable_files"), "");
                // A labelled graph must read its per-repo records, not this unrelated key.
                store.meta_set_key("unreadable_files", "ignored.rs\tread failed");
            }
            let key = repo_scope::meta_key(label, "unreadable_files");
            let path = repo_scope::namespaced(label, "blocked.rs");
            let doc = repo_scope::namespaced(label, "spec.docx");
            store.meta_set_key(&key, &format!("{path}\tread failed\n{doc}\ttoo large"));
            let mut probe = FreshnessProbe::with_store(":memory:", Some(Box::new(store)));
            let mut content = json!({});
            let mut diags = vec![];
            probe.annotate(&mut content, &mut diags);
            let unreadable: Vec<_> = diags
                .iter()
                .filter(|diag| diag.starts_with("UNREADABLE:"))
                .collect();
            assert_eq!(
                unreadable,
                vec![
                    &format!(
                        "UNREADABLE: {path}: read failed (old extractor output kept; retried each run)"
                    ),
                    &format!(
                        "UNREADABLE: {doc}: too large (old extractor output kept; retried each run)"
                    ),
                ]
            );
            assert!(content["freshness"].get("unreadable_files").is_none());

            probe.store.as_mut().unwrap().meta_set_key(&key, "");
            let mut content = json!({});
            let mut diags = vec![];
            probe.annotate(&mut content, &mut diags);
            assert!(!diags.iter().any(|diag| diag.starts_with("UNREADABLE:")));
        }
    }

    #[test]
    fn annotate_reports_unlabelled_indexing_until_marker_is_cleared() {
        let mut store = wicked_estate_store::SqliteStore::in_memory().unwrap();
        store.meta_set_key("indexing", "2");
        let mut probe = FreshnessProbe::with_store(":memory:", Some(Box::new(store)));
        let mut content = json!({});
        let mut diags = vec![];
        probe.annotate(&mut content, &mut diags);
        assert_eq!(content["freshness"]["indexing"], json!(["graph"]));
        assert!(diags.iter().any(|d| d.starts_with("INDEXING: graph ")));

        probe.store.as_mut().unwrap().meta_set_key("indexing", "");
        let mut content = json!({});
        let mut diags = vec![];
        probe.annotate(&mut content, &mut diags);
        assert_eq!(content["freshness"]["indexing"], json!([]));
        assert!(!diags.iter().any(|d| d.starts_with("INDEXING:")));
    }

    #[test]
    fn annotate_reports_only_labels_with_nonempty_indexing_markers() {
        let root = tempfile::tempdir().unwrap();
        let mut store = wicked_estate_store::SqliteStore::in_memory().unwrap();
        store.meta_set_key("repo_labels", r#"["a","b"]"#);
        for label in ["a", "b"] {
            store.meta_set_key(
                &repo_scope::meta_key(Some(label), "root"),
                &root.path().to_string_lossy(),
            );
        }
        let key = repo_scope::meta_key(Some("a"), "indexing");
        store.meta_set_key(&key, "2");
        store.meta_set_key(&repo_scope::meta_key(Some("b"), "indexing"), "");
        let mut probe = FreshnessProbe::with_store(":memory:", Some(Box::new(store)));
        let mut content = json!({});
        let mut diags = vec![];
        probe.annotate(&mut content, &mut diags);
        assert_eq!(content["freshness"]["indexing"], json!(["a"]));
        assert!(diags.iter().any(|d| d.starts_with("INDEXING: a ")));
        assert!(!diags.iter().any(|d| d.starts_with("INDEXING: b ")));

        probe.store.as_mut().unwrap().meta_set_key(&key, "");
        let mut content = json!({});
        let mut diags = vec![];
        probe.annotate(&mut content, &mut diags);
        assert_eq!(content["freshness"]["indexing"], json!([]));
        assert!(!diags.iter().any(|d| d.starts_with("INDEXING:")));
    }

    #[test]
    fn collect_files_walks_every_file_key_but_the_freshness_block() {
        let v = json!({
            "dependents": [{"file": "a.rs"}, {"file": "b.rs", "x": {"file": "c.rs"}}],
            "summary": {"top_files": [{"file": "a.rs"}]},
            "freshness": {"stale_files": [{"file": "z.rs"}]},
            "file": "",
        });
        let mut out = BTreeSet::new();
        collect_files(&v, &mut out);
        assert_eq!(
            out.into_iter().collect::<Vec<_>>(),
            vec!["a.rs", "b.rs", "c.rs"]
        );
    }

    #[test]
    fn collect_files_reads_path_lists_too() {
        let v = json!({
            "communities": [{"dominant_files": ["src/a.rs", "src/b.rs"], "files": ["c.rs"]}],
            "summary": {"top_files": [{"file": "d.rs", "members": 3}]},
        });
        let mut out = BTreeSet::new();
        collect_files(&v, &mut out);
        assert_eq!(
            out.into_iter().collect::<Vec<_>>(),
            vec!["c.rs", "d.rs", "src/a.rs", "src/b.rs"]
        );
    }

    #[test]
    fn graph_paths_resolve_by_label_then_the_single_root() {
        let root = |label: Option<&str>, p: &str| Root {
            label: label.map(str::to_string),
            path: PathBuf::from(p),
            recorded: p.to_string(),
            indexed: None,
            subpath: None,
        };
        let multi = [
            root(Some("ledger"), "/r/ledger"),
            root(Some("led"), "/r/led"),
        ];
        assert_eq!(
            resolve_graph_path("ledger/src/x.rs", &multi),
            Some(PathBuf::from("/r/ledger/src/x.rs"))
        );
        assert_eq!(
            resolve_graph_path("led/y.rs", &multi),
            Some(PathBuf::from("/r/led/y.rs")),
            "a label that prefixes another label's name is matched with its slash"
        );
        assert_eq!(resolve_graph_path("other/z.rs", &multi), None);
        let single = [root(None, "/r/one")];
        assert_eq!(
            resolve_graph_path("src/x.rs", &single),
            Some(PathBuf::from("/r/one/src/x.rs"))
        );
    }

    #[test]
    fn mark_rows_marks_only_drifted_files() {
        let mut v = json!({"rows": [{"file": "a.rs"}, {"file": "b.rs"}]});
        let marks: HashMap<&str, &str> = [("b.rs", "modified")].into_iter().collect();
        mark_rows(&mut v, &marks);
        assert!(v["rows"][0].get("stale").is_none());
        assert_eq!(v["rows"][1]["stale"], json!("modified"));
    }

    #[test]
    fn statements_say_unknown_rather_than_fresh_without_a_root() {
        let r = StalenessReport::default();
        assert!(r.statements("g.db")[0].contains("unknown"));
        let r = StalenessReport {
            checked: 1,
            worst: Some(0),
            ..Default::default()
        };
        assert_eq!(
            r.statements("g.db"),
            vec!["STALENESS: 0 commits since last index"]
        );
    }

    /// R4: a reply the tool sized to the budget edge stays within it after annotation — a
    /// `BlastRadius` page of 600 callers, every row in a drifted file.
    #[test]
    fn an_answer_at_the_budget_edge_stays_within_r4_after_annotation() {
        use wicked_estate_core::{
            Edge, EdgeKind, GraphWrite, Language, Location, Node, NodeKind, ResolutionTier,
            RetrievalTool, Span, SymbolId,
        };
        let dir = std::env::temp_dir().join(format!("wicked-estate-r4-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("callers.rs"), "// changed since it was indexed\n").unwrap();
        let mut store = wicked_estate_store::SqliteStore::in_memory().unwrap();
        store.meta_set_key("indexed_root", &dir.to_string_lossy());
        let node = |id: &str, file: &str| {
            Node::new(
                SymbolId(id.into()),
                NodeKind::Function,
                id,
                Language::new("rust"),
                Location::new(file, Span::ZERO),
            )
        };
        let mut nodes = vec![node("hub", "hub.rs")];
        let mut edges = vec![];
        for i in 0..600 {
            let id = format!("caller_with_a_long_enough_name_{i:04}");
            nodes.push(node(&id, "callers.rs"));
            edges.push(Edge::new(
                SymbolId(id),
                SymbolId("hub".into()),
                EdgeKind::Calls,
                ResolutionTier::Parsed,
                "t",
            ));
        }
        store.begin_batch().unwrap();
        store.upsert_nodes(&nodes).unwrap();
        store.upsert_edges(&edges).unwrap();
        store
            .set_file_digest("callers.rs", "0000000000000000")
            .unwrap();
        store.commit_batch().unwrap();
        let res = wicked_estate_retrieve::BlastRadius
            .invoke(&store, &json!({"symbol": "hub"}))
            .unwrap();
        let (mut content, mut diags) = (res.content, res.diagnostics);
        let mut probe = FreshnessProbe::with_store(":memory:", Some(Box::new(store)));
        probe.annotate(&mut content, &mut diags);
        let size = serde_json::to_string(&content).unwrap().len()
            + diags.iter().map(|d| d.len() + 1).sum::<usize>();
        assert!(
            size <= wicked_estate_retrieve::R4_CHAR_BUDGET,
            "{size} chars"
        );
        assert_eq!(
            content["freshness"]["stale_files_total"],
            json!(1),
            "{}",
            content["freshness"]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// S3 STALE READS (estate#667): a new CLIPS, ODM IRL or Drools GDST file is a file `index`
    /// reads, so the freshness probe counts it as not yet indexed.
    #[test]
    fn new_rules_files_count_as_unindexed_667() {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(feature = "xml-rules")]
        let files = ["r.clp", "p.irl", "t.gdst"];
        #[cfg(not(feature = "xml-rules"))]
        let files = ["r.clp", "p.irl"];
        for f in files {
            std::fs::write(dir.path().join(f), "x").unwrap();
        }
        let store = wicked_estate_store::SqliteStore::in_memory().unwrap();
        let mut probe = FreshnessProbe::with_store(":memory:", Some(Box::new(store)));
        let root = Root {
            label: None,
            path: dir.path().to_path_buf(),
            recorded: dir.path().to_string_lossy().into_owned(),
            indexed: None,
            subpath: None,
        };
        let status = RootStatus {
            head: None,
            new_files: Some(files.iter().map(|f| f.to_string()).collect()),
        };
        assert_eq!(probe.count_unindexed(&[(root, status)]), Some(files.len()));
    }

    /// #316: an APEXlang `application.apx` is digested with its `.apex/apexlang.json`, so an
    /// indexed application is fresh, and editing only the sidecar makes it stale.
    #[test]
    fn an_application_file_is_fresh_with_its_export_metadata_and_stale_when_it_changes() {
        let dir = std::env::temp_dir().join(format!("wicked-estate-apx-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("app/.apex")).unwrap();
        let app = b"app A (\n)\n";
        let meta = br#"{ "mmdVersion" : "26.2.0+3479" }"#;
        std::fs::write(dir.join("app/application.apx"), app).unwrap();
        std::fs::write(dir.join("app/.apex/apexlang.json"), meta).unwrap();
        let mut store = wicked_estate_store::SqliteStore::in_memory().unwrap();
        store.meta_set_key("indexed_root", &dir.to_string_lossy());
        wicked_estate_core::GraphWrite::set_file_digest(
            &mut store,
            "app/application.apx",
            &crate::source_digest(app, Some(meta)),
        )
        .unwrap();
        let mut probe = FreshnessProbe::with_store(":memory:", Some(Box::new(store)));
        let check = |probe: &mut FreshnessProbe| {
            let mut content = json!({"rows": [{"file": "app/application.apx"}]});
            probe.annotate(&mut content, &mut vec![]);
            content["rows"][0]["stale"].clone()
        };
        assert_eq!(check(&mut probe), Value::Null, "fresh with its sidecar");
        std::fs::write(
            dir.join("app/.apex/apexlang.json"),
            br#"{ "mmdVersion" : "27.1.0+1" }"#,
        )
        .unwrap();
        assert_ne!(
            check(&mut probe),
            Value::Null,
            "a sidecar edit is a modification"
        );
        // A sidecar symlinked out of the repo is refused by the indexer, so it counts as absent.
        #[cfg(unix)]
        {
            let outside = std::env::temp_dir()
                .join(format!("wicked-estate-apx-out-{}.json", std::process::id()));
            std::fs::write(&outside, meta).unwrap();
            std::fs::remove_file(dir.join("app/.apex/apexlang.json")).unwrap();
            std::os::unix::fs::symlink(&outside, dir.join("app/.apex/apexlang.json")).unwrap();
            let mut store = wicked_estate_store::SqliteStore::in_memory().unwrap();
            store.meta_set_key("indexed_root", &dir.to_string_lossy());
            wicked_estate_core::GraphWrite::set_file_digest(
                &mut store,
                "app/application.apx",
                &crate::source_digest(app, None),
            )
            .unwrap();
            let mut probe = FreshnessProbe::with_store(":memory:", Some(Box::new(store)));
            assert_eq!(
                check(&mut probe),
                Value::Null,
                "an escaping sidecar is not read"
            );
            let _ = std::fs::remove_file(&outside);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #372 review: a same-size edit whose mtime is restored (a timestamp-preserving copy) is
    /// still seen by a long-lived probe — the cached digest is keyed on change time and inode.
    #[cfg(unix)]
    #[test]
    fn a_same_size_edit_with_its_mtime_restored_is_still_modified() {
        let dir = std::env::temp_dir().join(format!("wicked-estate-ctime-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.rs");
        std::fs::write(&file, "fn leaf() {}\n").unwrap();
        let mut store = wicked_estate_store::SqliteStore::in_memory().unwrap();
        store.meta_set_key("indexed_root", &dir.to_string_lossy());
        wicked_estate_core::GraphWrite::set_file_digest(
            &mut store,
            "a.rs",
            &crate::file_digest(b"fn leaf() {}\n"),
        )
        .unwrap();
        let mut probe = FreshnessProbe::with_store(":memory:", Some(Box::new(store)));
        let check = |probe: &mut FreshnessProbe| {
            let mut content = json!({"rows": [{"file": "a.rs"}]});
            probe.annotate(&mut content, &mut vec![]);
            content["rows"][0]["stale"].clone()
        };
        assert_eq!(
            check(&mut probe),
            Value::Null,
            "fresh, and the digest is now cached"
        );
        let mtime = std::fs::metadata(&file).unwrap().modified().unwrap();
        std::fs::write(&file, "fn xxxx() {}\n").unwrap(); // same size
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        assert_eq!(check(&mut probe), json!("modified"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_probe_without_a_store_degrades_to_unknown() {
        let mut p = FreshnessProbe::with_store(":memory:", None);
        let mut content = json!({"dependents": [{"file": "a.rs"}]});
        let mut diags = vec![wicked_estate_retrieve::STALENESS_PLACEHOLDER.to_string()];
        p.annotate(&mut content, &mut diags);
        assert!(
            !diags
                .iter()
                .any(|d| d == wicked_estate_retrieve::STALENESS_PLACEHOLDER)
        );
        assert!(diags.iter().any(|d| d.contains("unknown")), "{diags:?}");
        assert_eq!(content["freshness"]["commits_behind"], Value::Null);
    }
}
