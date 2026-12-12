"""publish.sh CRATES order: every internal dependency a published crate must resolve on crates.io
comes earlier in the list.

`cargo publish` keeps a dependency in the uploaded manifest when it carries a `version`, and then
resolves it against crates.io. That includes `[dev-dependencies]`: a path-only dev-dependency is
stripped, but one with `version = "..."` stays. v0.40.0-rc.1 stopped part-way because
wicked-estate-knowledge's dev-dependency `wicked-estate-memory = { path, version }` was published
before wicked-estate-memory existed on crates.io (knowledge was listed first).

The dependency graph comes from `cargo metadata --no-deps` (the same source publish.sh uses), so
`workspace = true` pins, renamed and target-specific dependencies are all seen as cargo sees them.
"""

from pathlib import Path
import json
import re
import subprocess
import unittest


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


def resolved_on_publish(dep):
    """True when `cargo publish` keeps this dependency and so must find it on crates.io.

    Normal and build dependencies always need a version to publish. A dev-dependency is kept only
    when it carries one; path-only dev-dependencies (req "*") are stripped from the package.
    """
    if dep.get("kind") == "dev":
        return dep.get("req", "*") != "*"
    return True


def order_violations(order, packages):
    """(crate, dependency, kind) triples where the dependency is internal, kept by publish, and
    not listed before the crate. `packages` is cargo-metadata `packages` entries."""
    internal = {p["name"] for p in packages}
    position = {name: i for i, name in enumerate(order)}
    by_name = {p["name"]: p for p in packages}
    bad = []
    for crate in order:
        pkg = by_name.get(crate)
        if pkg is None:
            continue
        for dep in pkg["dependencies"]:
            name = dep["name"]
            if name not in internal or name == crate or not resolved_on_publish(dep):
                continue
            if position.get(name, len(order)) >= position[crate]:
                bad.append((crate, name, dep.get("kind") or "normal"))
    return bad


def _dep(name, kind=None, req="^1.0.0"):
    return {"name": name, "kind": kind, "req": req}


class OrderRuleTests(unittest.TestCase):
    """The rule itself, on cargo-metadata-shaped entries."""

    def test_a_versioned_dev_dependency_must_come_first(self):
        packages = [
            {"name": "a", "dependencies": [_dep("b", "dev")]},
            {"name": "b", "dependencies": []},
        ]
        self.assertEqual(order_violations(["a", "b"], packages), [("a", "b", "dev")])
        self.assertEqual(order_violations(["b", "a"], packages), [])

    def test_a_path_only_dev_dependency_is_stripped_and_ignored(self):
        packages = [
            {"name": "a", "dependencies": [_dep("b", "dev", req="*")]},
            {"name": "b", "dependencies": []},
        ]
        self.assertEqual(order_violations(["a", "b"], packages), [])

    def test_normal_and_build_dependencies_must_come_first(self):
        packages = [
            {"name": "a", "dependencies": [_dep("b"), _dep("c", "build")]},
            {"name": "b", "dependencies": []},
            {"name": "c", "dependencies": []},
        ]
        self.assertEqual(
            order_violations(["a", "b", "c"], packages),
            [("a", "b", "normal"), ("a", "c", "build")],
        )

    def test_an_internal_dependency_missing_from_the_list_is_a_violation(self):
        packages = [
            {"name": "a", "dependencies": [_dep("b")]},
            {"name": "b", "dependencies": []},
        ]
        self.assertEqual(order_violations(["a"], packages), [("a", "b", "normal")])

    def test_third_party_dependencies_are_ignored(self):
        packages = [{"name": "a", "dependencies": [_dep("serde"), _dep("tempfile", "dev")]}]
        self.assertEqual(order_violations(["a"], packages), [])


class PublishShOrderTests(unittest.TestCase):
    """The real CRATES list against the real workspace."""

    def test_every_kept_internal_dependency_is_published_first(self):
        order = crates_order()
        packages = list(metadata()["packages"])
        member_names = {p["name"] for p in packages}
        # The vendored grammars are excluded from the workspace; read each one's own manifest.
        for crate in order:
            if crate.startswith("wicked-estate-tree-sitter-") and crate not in member_names:
                suffix = crate.removeprefix("wicked-estate-tree-sitter-")
                manifest = ROOT / f"crates/wicked-estate-extract/vendor/tree-sitter-{suffix}/Cargo.toml"
                packages += [p for p in metadata(manifest)["packages"] if p["name"] == crate]
        self.assertIn("wicked-estate-knowledge", order)
        self.assertIn("wicked-estate-memory", order)
        bad = order_violations(order, packages)
        self.assertEqual(
            bad, [],
            "scripts/publish.sh CRATES publishes a crate before an internal dependency that "
            "`cargo publish` must resolve on crates.io (crate, dependency, kind): "
            f"{bad}",
        )


if __name__ == "__main__":
    unittest.main()
