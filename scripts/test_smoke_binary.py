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

    def test_a_bare_url_schema_refusal_fails(self):
        # What the CLI (built with the feature) prints for a Postgres spec without ?schema=
        # (estate#731): it refuses the spec before any connect, so the probe must not pass.
        stderr = ("Error: invalid argument: a Postgres store spec must name its schema: append "
                  "?schema=<name> to the URL (one team database holds one schema per store and "
                  "repo; the naming rule is estate_<kind> or estate_<kind>__<repo>_<hash>)\n")
        self.assertEqual(smoke.postgres_compiled_in(1, stderr),
                         "the error is not the store failing to connect")

    def test_the_probe_names_a_schema(self):
        # Without one the CLI refuses the probe before connecting (the test above).
        self.assertIn("?schema=", smoke.POSTGRES_PROBE)

    def test_a_refused_io_error_passes(self):
        stderr = ("Error: storage error: error communicating with database: "
                  "Connection refused (os error 111)\n")
        self.assertIsNone(smoke.postgres_compiled_in(1, stderr))

    def test_success_on_a_closed_port_fails(self):
        self.assertIn("succeeded", smoke.postgres_compiled_in(0, ""))

    def test_failures_that_are_not_the_store_connecting_fail(self):
        cases = [
            (2, "error: unexpected argument '--db'\n"),
            # The wrapper never started the binary.
            (125, "docker: Cannot connect to the Docker daemon at unix:///var/run/docker.sock.\n"),
            (101, "thread 'main' panicked at src/main.rs: connection pool\n"),
            (1, "Error: storage error: attempted to acquire a connection on a closed pool\n"),
            (1, "Error: storage error: error with configuration: invalid port number\n"),
            (1, "Error: invalid argument: postgres connection string not understood\n"),
            (1, "Error: invalid argument: POSTGRES backend REQUIRES THE 'POSTGRES' FEATURE\n"),
        ]
        for rc, stderr in cases:
            self.assertIsNotNone(smoke.postgres_compiled_in(rc, stderr), stderr)

    def test_the_probe_carries_a_password_to_check(self):
        self.assertTrue(smoke.url_passwords(smoke.POSTGRES_PROBE))


class PasswordLeaks(unittest.TestCase):
    """The live-Postgres steps fail on the URL's password in any output, in either spelling."""

    URL = "postgres://wicked:smoke%40pass-703x@127.0.0.1:55432/db?sslmode=require"

    def test_both_spellings_are_checked(self):
        self.assertEqual(smoke.url_passwords(self.URL), ["smoke%40pass-703x", "smoke@pass-703x"])

    def test_a_bare_or_decoded_password_is_a_leak(self):
        pw = smoke.url_passwords(self.URL)
        self.assertTrue(smoke.leaked(pw, "", "connect options: password=smoke@pass-703x"))
        self.assertTrue(smoke.leaked(pw, "url smoke%40pass-703x", ""))
        self.assertFalse(smoke.leaked(pw, "indexed . (postgres://…)", ""))

    def test_redaction_covers_both_spellings(self):
        pw = smoke.url_passwords(self.URL)
        self.assertEqual(smoke.redacted("a smoke@pass-703x b smoke%40pass-703x", pw),
                         "a <password> b <password>")

    def test_no_password_gives_nothing_to_check(self):
        self.assertEqual(smoke.url_passwords("postgres://u@h/db?password=x"), [])


class Usage(unittest.TestCase):
    """--postgres-url needs a value carrying a password the leak check can tell apart."""

    def run_smoke(self, *args):
        import subprocess, sys
        return subprocess.run([sys.executable, str(HERE / "smoke-binary.py"), "dir", "1.0.0", *args],
                              capture_output=True, text=True, timeout=60)

    def test_bad_postgres_urls_are_usage_errors(self):
        for args in (["--postgres-url"], ["--postgres-url", ""],
                     ["--postgres-url", "postgres://wicked:wicked@127.0.0.1:5432/db"],
                     ["--postgres-url", "postgres://u@127.0.0.1/db?password=long-enough-pass"]):
            out = self.run_smoke(*args)
            self.assertEqual(out.returncode, 1, args)
            self.assertIn("SMOKE FAIL [usage]", out.stderr, args)


if __name__ == "__main__":
    unittest.main()
