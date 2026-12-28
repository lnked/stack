"""Exercise the installer in disposable homes. Requires a free loopback port 7878."""

import json
import os
import signal
import socket
import subprocess
import tempfile
import time
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


class SetupTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory(prefix="stack test ")
        self.addCleanup(tmp.cleanup)
        self.home = Path(tmp.name)
        self.data = self.home / ".local/share/stackq"
        self.cli = self.home / ".local/bin/stackq"
        self.addCleanup(self.stop)
        self.env = dict(os.environ, HOME=tmp.name)
        self.env.setdefault("RUSTUP_HOME", str(Path.home() / ".rustup"))
        self.env.setdefault("CARGO_HOME", str(Path.home() / ".cargo"))
        self.env["PATH"] = self.env["CARGO_HOME"] + "/bin:" + self.env["PATH"]

    def install(self, error=None, *args):
        result = subprocess.run(
            ["bash", "setup.sh", *args],
            cwd=ROOT,
            env=self.env,
            check=False,
            capture_output=True,
            text=True,
        )
        if error is None:
            self.assertEqual(result.returncode, 0, result.stderr)
        else:
            self.assertNotEqual(result.returncode, 0)
            self.assertIn(error, result.stderr)

    def call(self, *args):
        return json.loads(
            subprocess.check_output([self.cli, "--json", *args], env=self.env)
        )

    def pid(self):
        return int((self.data / "server.pid").read_text())

    def stop(self):
        path = self.data / "server.pid"
        if path.is_symlink() or not path.is_file():
            return
        value = path.read_text().strip()
        if not value.isdecimal() or not 1 < int(value) < 2**31:
            return
        pid = int(value)
        command = subprocess.run(
            ["ps", "-ww", "-p", str(pid), "-o", "command="],
            check=False,
            capture_output=True,
            text=True,
        ).stdout.strip()
        if command == f"{self.data}/stackq serve --db {self.data}/stack.db":
            os.kill(pid, signal.SIGTERM)
            for _ in range(100):
                try:
                    os.kill(pid, 0)
                except ProcessLookupError:
                    return
                time.sleep(0.05)
            self.fail("Test server did not exit")

    def test_install_repeat_restart(self):
        with socket.socket() as probe:
            probe.bind(("127.0.0.1", 7878))
        self.install()
        self.assertEqual(self.call("skill", "status")["status"], "absent")
        first = self.pid()
        self.assertEqual(self.call("list"), [])
        task = self.call("add", "demo", "Check setup")
        self.install(None, "--with-skill")
        self.assertEqual(self.call("skill", "status")["status"], "installed")
        self.assertEqual(self.pid(), first)
        self.assertEqual(self.call("list"), [task])
        self.stop()
        self.install()
        self.assertNotEqual(self.pid(), first)
        self.assertEqual(self.call("list"), [task])

    def test_old_server_requires_upgrade(self):
        # Model a managed, live installation without touching the user's port.
        self.data.mkdir(parents=True)
        (self.data / ".stackq-v1").write_text("stackq")
        (self.data / "server.pid").write_text(str(os.getpid()))
        self.addCleanup((self.data / "server.pid").unlink, missing_ok=True)
        binary = self.data / "stackq"
        binary.write_text('#!/bin/sh\ntest "$2" = list\n')
        binary.chmod(0o700)
        fake_ps = self.home / "ps"
        fake_ps.write_text(
            f'#!/bin/sh\necho "{binary} serve --db {self.data}/stack.db"\n'
        )
        fake_ps.chmod(0o700)
        self.env["PATH"] = str(self.home) + ":" + self.env["PATH"]
        self.install("Lease support not confirmed")
        self.assertFalse(self.cli.is_symlink())
        binary.write_text('#!/bin/sh\ntest "$2" = list || test "$2" = settings\n')
        self.install()
        self.assertEqual(self.cli.resolve(), binary.resolve())

        self.install("Upgrade to Stack", "--with-skill")
        binary.write_text(
            '#!/bin/sh\ncase "$2" in\n'
            'list|settings|--help) exit 0 ;;\n'
            f'install) exec "{ROOT}/target/debug/stackq" skill install ;;\n'
            '*) exit 1 ;;\nesac\n'
        )
        self.install(None, "--with-skill")
        for root in [".agents", ".claude"]:
            skill = self.home / root / "skills/stack/SKILL.md"
            self.assertEqual(skill.read_bytes(), (ROOT / "skills/stack/SKILL.md").read_bytes())
        self.assertEqual(self.pid(), os.getpid())

    def test_unknown_option(self):
        self.install("Usage", "--unexpected")
        self.assertFalse(self.data.exists())

    def test_preserve_command(self):
        self.cli.parent.mkdir(parents=True)
        self.cli.write_text("keep")
        self.install("Refusing to replace")
        self.assertEqual(self.cli.read_text(), "keep")

    def test_preserve_unmanaged_directory(self):
        self.data.mkdir(parents=True)
        binary = self.data / "stackq"
        binary.write_text("keep")
        self.install("Refusing to use unmanaged directory")
        self.assertEqual(binary.read_text(), "keep")

    def test_reject_links_and_concurrent_setup(self):
        self.data.mkdir(parents=True)
        (self.data / ".stackq-v1").write_text("stackq")
        witness = self.home / "witness"
        witness.write_text("keep")
        for name in ["server.pid", "server.log", "stack.db", "stack.db-wal", "stackq"]:
            path = self.data / name
            path.symlink_to(witness)
            self.install("Unsafe installation path")
            self.assertEqual(witness.read_text(), "keep")
            path.unlink()
        (self.data / "setup.lock").mkdir()
        self.install("Setup already running")


if __name__ == "__main__":
    unittest.main()
