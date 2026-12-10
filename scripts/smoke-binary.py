#!/usr/bin/env python3
"""Install smoke test for a prebuilt wicked-estate archive (wicked-estate#360).

    smoke-binary.py <unpacked-archive-dir> <expected-version> [--exec-prefix "<cmd …>"]
                    [--postgres-url <postgres://…>]

One script for every OS (python3 is on every hosted runner; shell variants would drift).
Against the binaries in <unpacked-archive-dir> it checks:

  1. `wicked-estate --version` prints exactly `wicked-estate <version>` (the #200 contract);
  2. `wicked-estate index` on the committed polyglot fixture (scripts/smoke-fixture: Rust,
     TypeScript, Python, and VBScript from a vendored C grammar) succeeds, and `stats --json`
     reports nodes and `calls` edges — bundled SQLite, the grammars and path handling on this OS;
  3. `blast-radius` of a known symbol returns its known dependent;
  4. `wicked-estate-mcp` answers `initialize` then `tools/list` over stdin with exactly the tool
     count AGENTS.md states ("N tools across 3 domains") — the one constant this reads.
  5. neither binary carries the recorded-SQL codegraph hook (`--features codegraph-fixture`, test
     builds only, estate#595): its `CODEGRAPH-FIXTURE:` marker is not in the file.
  6. `wicked-estate` is built with the Postgres backend (estate#703): `stats --db postgres://…`
     against a port nothing listens on fails to CONNECT, instead of refusing the scheme.
     No output of that failed connect carries the probe URL's password.
  7. with `--postgres-url`, steps 2 and 3 run again against that live server: `index`, `stats`
     and `blast-radius` on `postgres://`, and no output carries the URL's password (as written
     or percent-decoded; the URL must carry one of at least 12 characters).

`--exec-prefix` runs every binary through a wrapper — e.g.
`docker run --rm -i -v <dir>:<dir> -w <dir> rockylinux:8` — so the same checks prove a clean
container with no Rust toolchain can start the binary (the glibc-floor check). The fixture and
work directory are created under <unpacked-archive-dir>, so one bind mount covers both.

Exit status 0 = installable; anything else names the failed step.
"""
import json
import os
import re
import shlex
import shutil
import subprocess
import sys
from pathlib import Path
from urllib.parse import unquote, urlsplit

HERE = Path(__file__).resolve().parent
REPO = HERE.parent
FIXTURE = HERE / "smoke-fixture"
EXE = ".exe" if os.name == "nt" else ""


# The marker the recorded-SQL hook prints; a binary that holds it can take codegraph's facts from
# injected SQL. Read in chunks with an overlap, so a marker across a chunk boundary is found.
FIXTURE_MARKER = b"CODEGRAPH-FIXTURE:"
# What a build without the `postgres` feature says for a postgres:// spec (wicked-estate-store
# open_store / open_store_ext).
NO_POSTGRES_FEATURE = "requires the 'postgres' feature"
# Nothing listens on port 1: a build with the feature fails to connect. sqlx retries a refused
# connect until its pool's acquire timeout (30 s at its defaults), then reports a pool timeout.
# The password is made up; the probe checks that a failed connect does not print it.
# The spec names a schema: a Postgres spec without one is refused before any connect.
POSTGRES_PROBE = "postgres://smoke:probe-password-703@127.0.0.1:1/smoke?schema=smoke"  # ggignore: made-up test value
# The CLI's error exit. A wrapper failure (docker: 125), a panic (101) or a usage error (2) is not
# the store failing to connect.
CLI_ERROR_EXIT = 1
# How a refused connect ends: the pool timeout above, or the I/O error naming the refusal.
CONNECT_FAILURES = (
    "pool timed out while waiting for an open connection",
    "connection refused",
    "actively refused",
)
# A shorter password also occurs in ordinary output, so the leak check would mean nothing.
MIN_PASSWORD = 12
READ_CHUNK = 1 << 20


def with_recorded_hook(binaries: list[Path]) -> list[Path]:
    hooked = []
    for b in binaries:
        tail = b""
        with open(b, "rb") as f:
            while chunk := f.read(READ_CHUNK):
                if FIXTURE_MARKER in tail + chunk:
                    hooked.append(b)
                    break
                tail = chunk[-(len(FIXTURE_MARKER) - 1):]
    return hooked


def postgres_compiled_in(returncode: int, stderr: str) -> str | None:
    """None when `stats --db POSTGRES_PROBE` shows the Postgres backend tried to connect, else why not."""
    low = stderr.lower()
    if returncode == 0:
        return "stats on a port nothing listens on succeeded"
    if NO_POSTGRES_FEATURE.lower() in low:
        return "the binary is built without the postgres feature"
    if returncode != CLI_ERROR_EXIT:
        return f"exit {returncode} is not the CLI's error exit ({CLI_ERROR_EXIT})"
    if "storage error:" not in low or not any(c in low for c in CONNECT_FAILURES):
        return "the error is not the store failing to connect"
    return None


def url_passwords(url: str) -> list[str]:
    """Every spelling of the URL's password a leak could show: as written and percent-decoded."""
    password = urlsplit(url).password or ""
    return sorted({password, unquote(password)} - {""})


def leaked(passwords: list[str], *texts: str) -> bool:
    return any(p in t for p in passwords for t in texts)


def redacted(text: str, passwords: list[str]) -> str:
    for p in passwords:
        text = text.replace(p, "<password>")
    return text


def fail(step: str, detail: str) -> None:
    print(f"SMOKE FAIL [{step}]: {detail}", file=sys.stderr)
    sys.exit(1)


def expected_tool_count() -> int:
    text = (REPO / "AGENTS.md").read_text(encoding="utf-8")
    m = re.search(r"(\d+) tools across 3 domains", text)
    if not m:
        fail("setup", "AGENTS.md states no 'N tools across 3 domains' count")
    return int(m.group(1))


def main() -> None:
    args = sys.argv[1:]
    prefix: list[str] = []
    if "--exec-prefix" in args:
        i = args.index("--exec-prefix")
        prefix = shlex.split(args[i + 1])
        del args[i : i + 2]
    pg_url = None
    if "--postgres-url" in args:
        i = args.index("--postgres-url")
        if i + 1 >= len(args):
            fail("usage", "--postgres-url needs a value")
        pg_url = args[i + 1]
        del args[i : i + 2]
        # The leak check needs a password it can tell from ordinary output.
        if not pg_url.startswith(("postgres://", "postgresql://")) or min(
            (len(p) for p in url_passwords(pg_url)), default=0
        ) < MIN_PASSWORD:
            fail("usage", f"--postgres-url must be a postgres:// URL whose userinfo carries a "
                          f"password of at least {MIN_PASSWORD} characters")
    if len(args) != 2:
        fail("usage", "smoke-binary.py <unpacked-archive-dir> <expected-version> "
                      "[--exec-prefix CMD] [--postgres-url URL]")
    bindir = Path(args[0]).resolve()
    version = args[1].strip().lstrip("v")
    estate = bindir / f"wicked-estate{EXE}"
    mcp = bindir / f"wicked-estate-mcp{EXE}"
    for b in (estate, mcp):
        if not b.is_file():
            fail("archive", f"missing {b.name} in {bindir}")
    for doc in ("LICENSE", "NOTICE", "README.md"):
        if not (bindir / doc).is_file():
            fail("archive", f"missing {doc} in {bindir}")

    hooked = with_recorded_hook([estate, mcp])
    if hooked:
        fail("release-features", f"{[b.name for b in hooked]} carry the recorded-SQL codegraph hook "
                                 f"(--features codegraph-fixture is for test builds only)")
    print("ok  release features: no recorded-SQL codegraph hook in the binaries")

    work = bindir / "smoke-work"
    shutil.rmtree(work, ignore_errors=True)
    shutil.copytree(FIXTURE, work / "repo")
    home = work / "home"
    home.mkdir(parents=True)
    db = work / "graph.db"
    env = dict(os.environ)
    for k in ("WICKED_ESTATE_DB", "WICKED_STORE_URL", "WICKED_RUNTIME", "WICKED_OTEL_ENDPOINT"):
        env.pop(k, None)
    env["WICKED_HOME"] = str(home)
    env["WICKED_ESTATE_EMIT_PROGRAM"] = "wicked-bus-absent-smoke"
    env["WICKED_ESTATE_EMIT_DEADLETTER"] = str(work / "emit.ndjson")

    def run(binary: Path, argv: list[str], stdin: str | None = None) -> subprocess.CompletedProcess:
        if prefix:
            # A container does not inherit the host environment: `env` (coreutils, present in
            # every base image) hands the binary exactly what it reads.
            passed = [f"{k}={env[k]}" for k in (
                "WICKED_HOME", "WICKED_ESTATE_EMIT_PROGRAM", "WICKED_ESTATE_EMIT_DEADLETTER",
                "WICKED_ESTATE_DB", "WICKED_MEMORY_DB", "WICKED_KNOWLEDGE_DB", "WICKED_XEDGE_DB",
            ) if k in env]
            cmd = prefix + ["env"] + passed + [str(binary)] + argv
        else:
            cmd = [str(binary)] + argv
        try:
            return subprocess.run(
                cmd, input=stdin, capture_output=True, text=True, env=env, cwd=work, timeout=600
            )
        except subprocess.TimeoutExpired:
            # The exception's text holds the whole command, store URL and password included.
            fail("timeout", f"{binary.name} {argv[0] if argv else ''} ran past 600 s")

    # 1. version
    out = run(estate, ["--version"])
    if out.returncode != 0 or out.stdout.strip() != f"wicked-estate {version}":
        fail("version", f"exit {out.returncode}, stdout {out.stdout!r}, stderr {out.stderr[-500:]!r}")
    print(f"ok  version: {out.stdout.strip()}")

    secrets = url_passwords(pg_url) if pg_url else []

    def shown(text: str) -> str:
        return redacted(text, secrets)

    def graph_checks(spec: str, label: str) -> None:
        """Index the fixture into `spec`, then read it back: stats, every grammar, blast-radius."""
        def checked(argv: list[str]) -> subprocess.CompletedProcess:
            out = run(estate, argv)
            # estate#725: a store URL's password never reaches any output.
            if leaked(secrets, out.stdout, out.stderr):
                fail(f"{label} {argv[0]}", "the store password reached the output")
            return out

        # 2. index + stats
        out = checked(["index", str(work / "repo"), "--db", spec])
        if out.returncode != 0:
            fail(f"{label} index", shown(out.stderr[-2000:]))
        out = checked(["stats", "--json", "--db", spec])
        if out.returncode != 0:
            fail(f"{label} stats", shown(out.stderr[-2000:]))
        stats = json.loads(out.stdout)
        # `edges_by_kind` keys are the stored (JSON) spelling of the kind: `"calls"` with its quotes.
        calls = sum(v for k, v in (stats.get("edges_by_kind") or {}).items() if k.strip('"') == "calls")
        langs = {k.strip('"') for k in (stats.get("nodes_by_kind") or {})}
        if stats.get("nodes", 0) <= 0 or calls <= 0:
            fail(f"{label} stats", f"nodes={stats.get('nodes')} calls={calls}: {out.stdout[:2000]}")
        print(f"ok  {label} index: {stats['nodes']} nodes, {calls} calls edges, kinds {sorted(langs)}")
        for ext in (".rs", ".ts", ".py", ".vbs"):
            q = checked(["source", "--file", f"src/sample{ext}", "--json", "--db", spec])
            nodes = json.loads(q.stdout).get("nodes", []) if q.returncode == 0 else []
            if not any(str(n.get("kind", "")).lower() != "file" for n in nodes):
                fail(f"{label} index", f"no symbols from src/sample{ext} (grammar not loaded?): "
                                       f"{q.stdout[:500]} {shown(q.stderr[-500:])}")
        print(f"ok  {label} grammars: rust, typescript, python, vbscript (vendored C) all extracted")

        # 3. blast radius of a known symbol
        out = checked(["blast-radius", "smoke_leaf", "--json", "--db", spec])
        if out.returncode != 0:
            fail(f"{label} blast-radius", shown(out.stderr[-2000:]))
        doc = json.loads(out.stdout)
        names = {d.get("name") for d in doc.get("dependents", [])}
        if "smoke_caller" not in names:
            fail(f"{label} blast-radius", f"smoke_caller is not a dependent of smoke_leaf: {out.stdout[:2000]}")
        print(f"ok  {label} blast-radius: smoke_leaf <- smoke_caller")

    graph_checks(str(db), "sqlite")

    # 6. the Postgres backend is in the binary (estate#703)
    out = run(estate, ["stats", "--db", POSTGRES_PROBE])
    probe_secrets = url_passwords(POSTGRES_PROBE)
    if leaked(probe_secrets, out.stdout, out.stderr):
        fail("postgres", "the failed connect printed the store password")
    why = postgres_compiled_in(out.returncode, out.stderr)
    if why:
        fail("postgres", f"{why}: exit {out.returncode}, stderr {redacted(out.stderr[-1000:], probe_secrets)!r}")
    print("ok  postgres: built in (stats on a closed port fails to connect, not on the scheme)")

    # 7. a live Postgres, when one is given
    if pg_url is not None:
        graph_checks(pg_url, "postgres")

    # 4. MCP over stdio
    env["WICKED_ESTATE_DB"] = str(db)
    for k, f in (("WICKED_MEMORY_DB", "memory.db"), ("WICKED_KNOWLEDGE_DB", "knowledge.db"),
                 ("WICKED_XEDGE_DB", "xedge.db")):
        env[k] = str(home / f)
    # The handshake a real MCP client performs: initialize, the initialized notification, then
    # tools/list. Stdin closes after it; the server must then exit cleanly.
    reqs = [
        {"jsonrpc": "2.0", "id": 1, "method": "initialize",
         "params": {"protocolVersion": "2024-11-05", "capabilities": {},
                    "clientInfo": {"name": "smoke-binary", "version": version}}},
        {"jsonrpc": "2.0", "method": "notifications/initialized"},
        {"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}},
    ]
    out = run(mcp, [], stdin="".join(json.dumps(r) + "\n" for r in reqs))
    if out.returncode != 0:
        fail("mcp", f"exit {out.returncode} after stdin closed; stderr {out.stderr[-1000:]!r}")
    try:
        lines = [json.loads(l) for l in out.stdout.splitlines() if l.strip()]
    except json.JSONDecodeError as e:
        fail("mcp", f"stdout is not newline-delimited JSON-RPC ({e}): {out.stdout[:1000]!r}")
    init = next((l for l in lines if l.get("id") == 1), None)
    result = (init or {}).get("result") or {}
    if not result.get("protocolVersion") or "tools" not in (result.get("capabilities") or {}):
        fail("mcp", f"initialize did not succeed with a protocol version and a tools capability: {init}")
    listed = next((l for l in lines if l.get("id") == 2), None)
    if listed is None:
        fail("mcp", f"no tools/list response; stdout {out.stdout[:1000]!r} stderr {out.stderr[-1000:]!r}")
    tools = listed.get("result", {}).get("tools", [])
    want = expected_tool_count()
    if len(tools) != want:
        fail("mcp", f"tools/list returned {len(tools)} tools, AGENTS.md says {want}: "
                    f"{sorted(t.get('name') for t in tools)}")
    print(f"ok  mcp: initialize ({result['protocolVersion']}) + tools/list = {len(tools)} tools, exit 0")

    shutil.rmtree(work, ignore_errors=True)
    print(f"SMOKE PASS: {bindir}")


if __name__ == "__main__":
    main()
