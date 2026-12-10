"""estate#595: the shipped binaries carry no recorded-SQL codegraph hook.

The hook (`--features codegraph-fixture`, test builds only) prints `CODEGRAPH-FIXTURE:` whenever
it stands recorded SQL in for a codegraph run; smoke-binary.py fails an archive whose binaries
contain that marker.
"""
import importlib.util
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("smoke_binary", HERE / "smoke-binary.py")
smoke = importlib.util.module_from_spec(spec)
spec.loader.exec_module(smoke)


class RecordedHookMarker(unittest.TestCase):
    def write(self, d: str, name: str, data: bytes) -> Path:
        p = Path(d) / name
        p.write_bytes(data)
        return p

    def test_a_binary_with_the_marker_is_named(self):
        with tempfile.TemporaryDirectory() as d:
            clean = self.write(d, "a", b"\x7fELF ... CODEGRAPH-FAILED: ... \x00")
            hooked = self.write(d, "b", b"\x7fELF ... " + smoke.FIXTURE_MARKER + b" recorded\x00")
            self.assertEqual(smoke.with_recorded_hook([clean, hooked]), [hooked])

    def test_the_marker_is_found_across_a_read_boundary(self):
        with tempfile.TemporaryDirectory() as d:
            pad = b"x" * (smoke.READ_CHUNK - 5)
            hooked = self.write(d, "c", pad + smoke.FIXTURE_MARKER + b"\x00")
            self.assertEqual(smoke.with_recorded_hook([hooked]), [hooked])

    def test_clean_binaries_pass(self):
        with tempfile.TemporaryDirectory() as d:
            clean = self.write(d, "d", b"CODEGRAPH-SKIPPED: CODEGRAPH-OFF:")
            self.assertEqual(smoke.with_recorded_hook([clean]), [])


class PostgresProbe(unittest.TestCase):
    """estate#703: `stats --db postgres://…` on a closed port tells a build with the Postgres
    backend from one without it."""

    def test_a_build_without_the_feature_is_named(self):
        # The text wicked-estate-store's open_store prints without the feature.
        stderr = "Error: invalid argument: postgres backend requires the 'postgres' feature (ADR-003)\n"
        self.assertIn("without the postgres feature", smoke.postgres_compiled_in(1, stderr))

    def test_a_connect_failure_passes(self):
        # What the 0.40.0 x86_64-linux release build with the feature printed for POSTGRES_PROBE.
        stderr = "Error: storage error: pool timed out while waiting for an open connection\n"
        self.assertIsNone(smoke.postgres_compiled_in(1, stderr))

    def test_success_on_a_closed_port_fails(self):
        self.assertIn("succeeded", smoke.postgres_compiled_in(0, ""))

    def test_an_unrelated_error_fails(self):
        self.assertIsNotNone(smoke.postgres_compiled_in(2, "error: unexpected argument '--db'\n"))


if __name__ == "__main__":
    unittest.main()
