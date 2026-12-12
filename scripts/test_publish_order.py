"""publish.sh CRATES order: every internal dependency a published crate must resolve on crates.io
is itself published, earlier in the list.

`cargo publish` keeps a dependency in the uploaded manifest when it carries a `version`, and then
resolves it against crates.io. That includes `[dev-dependencies]`: a path-only dev-dependency is
stripped, but one with `version = "..."` stays. v0.40.0-rc.1 stopped part-way because
wicked-estate-knowledge's dev-dependency `wicked-estate-memory = { path, version }` was published
before wicked-estate-memory existed on crates.io (knowledge was listed first).

The dependency graph comes from `cargo metadata --no-deps` (the same source publish.sh uses), so
`workspace = true` pins, renamed and target-specific dependencies are seen as cargo sees them.
"Internal" means a path dependency, found by following path dependencies from the workspace (so a
vendored grammar is internal whether or not CRATES lists it). Whether a dev-dependency carries a
version is read from its source manifest, since metadata reports both a path-only entry and an
explicit `version = "*"` as the requirement "*".
"""

from pathlib import Path
import json
import re
import subprocess
import tomllib
import unittest
from unittest import mock


ROOT = Path(__file__).resolve().parents[1]


def crates_order():
    script = (ROOT / "scripts/publish.sh").read_text()
    return re.search(r"^CRATES=\(\n(.*?)\n\)", script, re.MULTILINE | re.DOTALL)[1].split()


def metadata(manifest=None):
    cmd = ["cargo", "metadata", "--no-deps", "--format-version", "1"]
    if manifest:
        cmd += ["--manifest-path", str(manifest)]
    out = subprocess.run(cmd, cwd=ROOT, text=True, capture_output=True, check=True, timeout=180)
    return json.loads(out.stdout)


def publishable(pkg):
    """cargo metadata gives `publish = false` as an empty list (publish.sh's own rule)."""
    pub = pkg.get("publish")
    return not (isinstance(pub, list) and not pub)


def kept_on_publish(dep):
    """True when `cargo publish` keeps this dependency and so must find it on crates.io.

    Normal and build dependencies are always kept. A dev-dependency is kept only when its manifest
    entry carries a version (`explicit_version`, set from the source manifest); a path-only one is
    stripped from the package.
    """
    if dep.get("kind") == "dev":
        return bool(dep.get("explicit_version"))
    return True


def order_violations(order, packages):
    """(crate, dependency, reason) for every kept internal dependency of a published crate that is
    not a published crate listed before it. `packages` maps name -> cargo-metadata package entry;
    a dependency is internal when it is a path dependency."""
    position = {name: i for i, name in enumerate(order)}
    bad = []
    for crate in order:
        pkg = packages.get(crate)
        if pkg is None or not publishable(pkg):
            continue  # publish.sh skips it; nothing of it is uploaded
        for dep in pkg["dependencies"]:
            name = dep["name"]
            if not dep.get("path") or not kept_on_publish(dep):
                continue
            target = packages.get(name)
            if name == crate:
                bad.append((crate, name, "kept self-dependency"))
            elif name not in position:
                bad.append((crate, name, "not in CRATES"))
            elif target is not None and not publishable(target):
                bad.append((crate, name, "publish = false"))
            elif position[name] > position[crate]:
                bad.append((crate, name, "listed after"))
    return bad


def _entry_has_version(entry, workspace_deps, key):
    if isinstance(entry, str):
        return True
    if not isinstance(entry, dict):
        return False
    if "version" in entry:
        return True
    if entry.get("workspace"):
        if key not in workspace_deps:
            # Fail loudly rather than guess: the entry inherits from a workspace table this check
            # did not read (for example a vendored grammar's own workspace).
            raise AssertionError(f"workspace = true dependency {key} has no [workspace.dependencies] entry here")
        return _entry_has_version(workspace_deps[key], {}, key)
    return False


def mark_explicit_versions(pkg, workspace_deps):
    """Set `explicit_version` on each dev-dependency from the package's own manifest."""
    manifest = tomllib.loads(Path(pkg["manifest_path"]).read_text())
    tables = [manifest.get("dev-dependencies", {})]
    tables += [t.get("dev-dependencies", {}) for t in manifest.get("target", {}).values()]
    for dep in pkg["dependencies"]:
        if dep.get("kind") != "dev":
            continue
        key = dep.get("rename") or dep["name"]
        entries = [t[key] for t in tables if key in t]
        if not entries:
            raise AssertionError(f"{pkg['name']}: dev-dependency {key} not found in its manifest")
        dep["explicit_version"] = any(_entry_has_version(e, workspace_deps, key) for e in entries)


def workspace_packages():
    """name -> package for the workspace members plus every package reached through a path
    dependency outside the workspace (the vendored grammars), each from its own manifest."""
    meta = metadata()
    packages = {p["name"]: p for p in meta["packages"]}
    queue = list(packages.values())
    while queue:
        pkg = queue.pop()
        for dep in pkg["dependencies"]:
            if dep.get("path") and dep["name"] in packages:
                # One name, one package: a second local crate under the same name would let the
                # wrong package's position stand in for the one cargo actually uses.
                recorded = Path(packages[dep["name"]]["manifest_path"]).parent.resolve()
                if Path(dep["path"]).resolve() != recorded:
                    raise AssertionError(
                        f"{pkg['name']} depends on {dep['name']} at {dep['path']}, "
                        f"but {dep['name']} is already the package at {recorded}"
                    )
            elif dep.get("path"):
                found = [p for p in metadata(Path(dep["path"]) / "Cargo.toml")["packages"]
                         if p["name"] == dep["name"]]
                if len(found) != 1:
                    raise AssertionError(f"no single package {dep['name']} at {dep['path']}")
                packages[dep["name"]] = found[0]
                queue.append(found[0])
    root = tomllib.loads((ROOT / "Cargo.toml").read_text())
    workspace_deps = root.get("workspace", {}).get("dependencies", {})
    for pkg in packages.values():
        mark_explicit_versions(pkg, workspace_deps)
    return packages


def _pkg(name, deps=(), publish=None):
    return {"name": name, "publish": publish, "dependencies": list(deps)}


def _dep(name, kind=None, path=True, explicit_version=True):
    return {"name": name, "kind": kind, "path": f"/x/{name}" if path else None,
            "explicit_version": explicit_version}


def _packages(*pkgs):
    return {p["name"]: p for p in pkgs}


class OrderRuleTests(unittest.TestCase):
    """The rule itself, on cargo-metadata-shaped entries."""

    def test_a_versioned_dev_dependency_must_come_first(self):
        packages = _packages(_pkg("a", [_dep("b", "dev")]), _pkg("b"))
        self.assertEqual(order_violations(["a", "b"], packages), [("a", "b", "listed after")])
        self.assertEqual(order_violations(["b", "a"], packages), [])

    def test_a_path_only_dev_dependency_is_stripped_and_ignored(self):
        packages = _packages(_pkg("a", [_dep("b", "dev", explicit_version=False)]), _pkg("b"))
        self.assertEqual(order_violations(["a", "b"], packages), [])

    def test_normal_and_build_dependencies_must_come_first(self):
        packages = _packages(_pkg("a", [_dep("b"), _dep("c", "build")]), _pkg("b"), _pkg("c"))
        self.assertEqual(
            order_violations(["a", "b", "c"], packages),
            [("a", "b", "listed after"), ("a", "c", "listed after")],
        )

    def test_an_internal_dependency_missing_from_the_list_is_a_violation(self):
        packages = _packages(_pkg("a", [_dep("b")]), _pkg("b"))
        self.assertEqual(order_violations(["a"], packages), [("a", "b", "not in CRATES")])

    def test_a_dependency_publish_sh_skips_cannot_satisfy_it(self):
        packages = _packages(_pkg("a", [_dep("b")]), _pkg("b", publish=[]))
        self.assertEqual(order_violations(["b", "a"], packages), [("a", "b", "publish = false")])

    def test_a_skipped_crate_has_no_publish_constraints(self):
        packages = _packages(_pkg("a", [_dep("b")], publish=[]), _pkg("b"))
        self.assertEqual(order_violations(["a", "b"], packages), [])

    def test_a_kept_self_dependency_is_a_violation(self):
        packages = _packages(_pkg("a", [_dep("a", "dev")]))
        self.assertEqual(order_violations(["a"], packages), [("a", "a", "kept self-dependency")])

    def test_registry_dependencies_are_ignored(self):
        packages = _packages(_pkg("a", [_dep("serde", path=False), _dep("tempfile", "dev", path=False)]))
        self.assertEqual(order_violations(["a"], packages), [])

    def test_explicit_version_is_read_from_the_manifest_entry(self):
        ws = {"w": {"path": "w", "version": "1"}, "p": {"path": "p"}}
        self.assertTrue(_entry_has_version("1.0", ws, "x"))
        self.assertTrue(_entry_has_version({"path": "b", "version": "*"}, ws, "b"))
        self.assertFalse(_entry_has_version({"path": "b"}, ws, "b"))
        self.assertTrue(_entry_has_version({"workspace": True}, ws, "w"))
        self.assertFalse(_entry_has_version({"workspace": True}, ws, "p"))

    def test_an_unresolvable_workspace_entry_fails_loudly(self):
        with self.assertRaises(AssertionError):
            _entry_has_version({"workspace": True}, {}, "missing")


class GraphDiscoveryTests(unittest.TestCase):
    def test_a_second_local_package_under_one_name_fails_loudly(self):
        member = {"name": "m", "manifest_path": "/ws/m/Cargo.toml", "publish": None, "dependencies": []}
        user = {"name": "u", "manifest_path": "/ws/u/Cargo.toml", "publish": None,
                "dependencies": [{"name": "m", "kind": None, "path": "/elsewhere/m"}]}
        with mock.patch(__name__ + ".metadata", return_value={"packages": [member, user]}):
            with self.assertRaises(AssertionError) as caught:
                workspace_packages()
        self.assertIn("already the package", str(caught.exception))


class PublishShOrderTests(unittest.TestCase):
    """The real CRATES list against the real workspace."""

    def test_every_kept_internal_dependency_is_published_first(self):
        order = crates_order()
        packages = workspace_packages()
        # Not vacuous: the graph holds the vendored grammars, and knowledge keeps its versioned
        # dev-dependency on memory (the rc.1 failure).
        self.assertTrue(any(n.startswith("wicked-estate-tree-sitter-") for n in packages))
        knowledge_dev = [d for d in packages["wicked-estate-knowledge"]["dependencies"]
                         if d["name"] == "wicked-estate-memory" and d.get("kind") == "dev"]
        self.assertTrue(knowledge_dev and all(kept_on_publish(d) for d in knowledge_dev))
        bad = order_violations(order, packages)
        self.assertEqual(
            bad, [],
            "scripts/publish.sh CRATES publishes a crate before an internal dependency that "
            "`cargo publish` must resolve on crates.io (crate, dependency, reason): "
            f"{bad}",
        )


if __name__ == "__main__":
    unittest.main()
