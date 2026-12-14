"""Automated local HTTP contract tests for scripts/install/install.sh."""

from contextlib import contextmanager
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import io
import os
from pathlib import Path
import shutil
import stat
import subprocess
import tarfile
import tempfile
import threading
import unittest


REPO_ROOT = Path(__file__).resolve().parents[2]
INSTALL_SH = REPO_ROOT / "scripts" / "install" / "install.sh"
BINARIES = ("tandrio", "tandrio-acp-helper", "tandrio-acp-workspace")


def host_target() -> str:
    sys_name = os.uname().sysname
    machine = os.uname().machine
    if sys_name == "Darwin":
        if machine in ("arm64", "aarch64"):
            return "aarch64-apple-darwin"
        if machine in ("x86_64", "amd64"):
            return "x86_64-apple-darwin"
    elif sys_name == "Linux":
        if machine in ("x86_64", "amd64"):
            return "x86_64-unknown-linux-gnu"
        if machine in ("aarch64", "arm64"):
            return "aarch64-unknown-linux-gnu"
    raise unittest.SkipTest(f"unsupported test host {sys_name}/{machine}")


def build_release_bundle(tag: str, target: str) -> tuple[bytes, str]:
    stage = f"tandrio-{tag}-{target}"
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w:gz") as tf:
        for name in BINARIES:
            if name == "tandrio":
                body = (
                    '#!/bin/sh\nif [ "${1:-}" = "--version" ]; then echo "tandrio '
                    + tag.removeprefix("v")
                    + '"; fi\n'
                ).encode("utf-8")
            else:
                body = b"#!/bin/sh\nexit 0\n"
            info = tarfile.TarInfo(f"{stage}/{name}")
            info.size = len(body)
            info.mode = 0o755
            tf.addfile(info, io.BytesIO(body))
    archive_bytes = buf.getvalue()
    digest = hashlib.sha256(archive_bytes).hexdigest()
    return archive_bytes, digest


@contextmanager
def release_server(routes: dict[str, bytes], redirects: dict[str, str]):
    class Handler(BaseHTTPRequestHandler):
        def do_HEAD(self):
            if self.path in redirects:
                self.send_response(302)
                self.send_header("Location", redirects[self.path])
                self.end_headers()
                return
            if self.path in routes:
                self.send_response(200)
                self.send_header("Content-Length", str(len(routes[self.path])))
                self.end_headers()
                return
            self.send_error(404)

        def do_GET(self):
            if self.path in redirects:
                self.send_response(302)
                self.send_header("Location", redirects[self.path])
                self.end_headers()
                return
            if self.path in routes:
                payload = routes[self.path]
                self.send_response(200)
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)
                return
            self.send_error(404)

        def log_message(self, format, *args):
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        host, port = server.server_address
        yield f"http://{host}:{port}"
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=2)


class InstallScriptTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.install_dir = self.root / "bin"

    def run_installer(self, args: list[str], extra_env: dict[str, str] | None = None):
        env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "HOME": str(self.root),
        }
        if extra_env:
            env.update(extra_env)
        return subprocess.run(
            ["sh", str(INSTALL_SH), *args],
            env=env,
            capture_output=True,
            text=True,
            timeout=30,
        )

    def test_shell_syntax_valid(self):
        res_sh = subprocess.run(["sh", "-n", str(INSTALL_SH)], capture_output=True, text=True)
        self.assertEqual(res_sh.returncode, 0, res_sh.stderr)
        if shutil.which("bash"):
            res_bash = subprocess.run(
                ["bash", "-n", str(INSTALL_SH)], capture_output=True, text=True
            )
            self.assertEqual(res_bash.returncode, 0, res_bash.stderr)

    def test_help_flag(self):
        res = self.run_installer(["--help"])
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertIn("--version", res.stdout)
        self.assertIn("--dir", res.stdout)
        self.assertIn("--source", res.stdout)

    def test_install_pinned_version_verifies_sha256_and_installs_all_three_binaries(self):
        target = host_target()
        tag = "v0.1.0"
        archive_name = f"tandrio-{tag}-{target}.tar.gz"
        archive_bytes, digest = build_release_bundle(tag, target)
        sums = f"{digest}  {archive_name}\n".encode("utf-8")

        with release_server(
            {f"/{tag}/{archive_name}": archive_bytes, f"/{tag}/SHA256SUMS.txt": sums},
            {},
        ) as base_url:
            res = self.run_installer(
                ["--version", "0.1.0", "--dir", str(self.install_dir)],
                {"TANDRIO_RELEASE_BASE_URL": base_url},
            )

        self.assertEqual(res.returncode, 0, res.stderr)
        for name in BINARIES:
            path = self.install_dir / name
            self.assertTrue(path.is_file(), f"missing {path}")
            self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o755)
        ver = subprocess.run(
            [str(self.install_dir / "tandrio"), "--version"],
            capture_output=True,
            text=True,
            check=True,
        )
        self.assertEqual(ver.stdout.strip(), "tandrio 0.1.0")

    def test_install_resolves_latest_via_redirect(self):
        target = host_target()
        tag = "v0.2.3"
        archive_name = f"tandrio-{tag}-{target}.tar.gz"
        archive_bytes, digest = build_release_bundle(tag, target)
        sums = f"{digest} *{archive_name}\n".encode("utf-8")

        with release_server(
            {
                f"/releases/tag/{tag}": b"ok",
                f"/{tag}/{archive_name}": archive_bytes,
                f"/{tag}/SHA256SUMS.txt": sums,
            },
            {"/latest": f"/releases/tag/{tag}"},
        ) as base_url:
            res = self.run_installer(
                ["--dir", str(self.install_dir)],
                {"TANDRIO_RELEASE_BASE_URL": base_url},
            )

        self.assertEqual(res.returncode, 0, res.stderr)
        ver = subprocess.run(
            [str(self.install_dir / "tandrio"), "--version"],
            capture_output=True,
            text=True,
            check=True,
        )
        self.assertEqual(ver.stdout.strip(), "tandrio 0.2.3")

    def test_install_rejects_mismatched_sha256(self):
        target = host_target()
        tag = "v0.1.0"
        archive_name = f"tandrio-{tag}-{target}.tar.gz"
        archive_bytes, _digest = build_release_bundle(tag, target)
        bad_sums = f"{'0' * 64}  {archive_name}\n".encode("utf-8")

        with release_server(
            {f"/{tag}/{archive_name}": archive_bytes, f"/{tag}/SHA256SUMS.txt": bad_sums},
            {},
        ) as base_url:
            res = self.run_installer(
                ["--version", tag, "--dir", str(self.install_dir)],
                {"TANDRIO_RELEASE_BASE_URL": base_url},
            )

        self.assertNotEqual(res.returncode, 0)
        self.assertIn("SHA-256 mismatch", res.stderr)
        self.assertFalse(self.install_dir.exists())

    def test_install_rejects_missing_checksum_entry(self):
        target = host_target()
        tag = "v0.1.0"
        archive_name = f"tandrio-{tag}-{target}.tar.gz"
        archive_bytes, digest = build_release_bundle(tag, target)
        other_sums = f"{digest}  tandrio-{tag}-other-target.tar.gz\n".encode("utf-8")

        with release_server(
            {f"/{tag}/{archive_name}": archive_bytes, f"/{tag}/SHA256SUMS.txt": other_sums},
            {},
        ) as base_url:
            res = self.run_installer(
                ["--version", tag, "--dir", str(self.install_dir)],
                {"TANDRIO_RELEASE_BASE_URL": base_url},
            )

        self.assertNotEqual(res.returncode, 0)
        self.assertIn("was not found in SHA256SUMS.txt", res.stderr)
        self.assertFalse(self.install_dir.exists())

    def test_install_rejects_invalid_version_traversal(self):
        res = self.run_installer(
            ["--version", "../evil", "--dir", str(self.install_dir)],
            {"TANDRIO_RELEASE_BASE_URL": "http://127.0.0.1:1"},
        )
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("invalid version/tag", res.stderr)

    def test_install_rejects_unsupported_platform(self):
        res = self.run_installer(
            ["--version", "v0.1.0", "--dir", str(self.install_dir)],
            {"TANDRIO_RELEASE_BASE_URL": "http://127.0.0.1:1", "TANDRIO_OS": "FreeBSD"},
        )
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("unsupported operating system", res.stderr)

    def test_install_rejects_unconfigured_placeholder_repo(self):
        for bad_repo in ("<owner>/tandrio", "../bad"):
            res = self.run_installer(
                ["--repo", bad_repo, "--version", "v0.1.0", "--dir", str(self.install_dir)]
            )
            self.assertNotEqual(res.returncode, 0, bad_repo)
            self.assertIn("GitHub repository is not configured", res.stderr)


if __name__ == "__main__":
    unittest.main()
