"""Run after cargo build --locked. Never uses the live database or GitHub."""

import json
import plistlib
import socket
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
TOOLS = ROOT / "tools"
sys.path.insert(0, str(TOOLS))
import github_sync
from local_api import request

BIN = ROOT / "target/debug/stackq"


class Tools(unittest.TestCase):
    def test_plist(self):
        config = plistlib.loads((ROOT / "docs/local.stackq.plist").read_bytes())
        binary, command, flag, database = config["ProgramArguments"]
        self.assertEqual((command, flag), ("serve", "--db"))
        for path in (
            binary,
            database,
            config["StandardOutPath"],
            config["StandardErrorPath"],
        ):
            self.assertTrue(Path(path).is_absolute())
        self.assertTrue(database.endswith("/stackq/stack.db"))

    def test_slot(self):
        with tempfile.TemporaryDirectory() as home:
            env = {"HOME": home, "PATH": "/usr/bin:/bin"}
            prefix = [sys.executable, TOOLS / "heavy.py", "--"]
            test = [
                *prefix,
                sys.executable,
                "-c",
                "import os;print(os.environ['CODEX_HEAVY_OWNER'])",
            ]
            with subprocess.Popen(
                [*prefix, sys.executable, "-c", "print('ready',flush=True);input()"],
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                env=env,
            ) as first:
                self.assertEqual(first.stdout.readline(), b"ready\n")
                with subprocess.Popen(test, env=env, stdout=subprocess.PIPE) as second:
                    with self.assertRaises(subprocess.TimeoutExpired):
                        second.wait(0.3)
                    first.kill()
                    first.wait()
                    self.assertEqual(
                        second.communicate(timeout=5)[0].strip(),
                        str(second.pid).encode(),
                    )
            self.assertEqual(
                subprocess.run(
                    [*prefix, "/usr/bin/false"], check=False, env=env
                ).returncode,
                1,
            )
            launcher = Path(home) / ".local/bin/codex-heavy"
            launcher.parent.mkdir(parents=True)
            launcher.write_text(
                '#!/bin/sh\ntest "$1" = -- || exit 2\nshift\nexport CODEX_HEAVY_OWNER=fake\nexec "$@"\n'
            )
            launcher.chmod(0o700)
            self.assertEqual(subprocess.check_output(test, env=env), b"fake\n")
            self.assertEqual(
                subprocess.check_output(
                    test, env={**env, "CODEX_HEAVY_OWNER": "existing"}
                ),
                b"existing\n",
            )

    def test_proposals_and_remote_opt_in(self):
        def connection(nodes):
            return {"totalCount": len(nodes), "nodes": nodes}

        issue = {
            "number": 7,
            "title": "Test",
            "labels": connection([{"name": "docs"}, {"name": "bug"}]),
            "blockedBy": connection(
                [
                    {
                        "number": 4,
                        "state": "OPEN",
                        "repository": {"nameWithOwner": "example/demo"},
                    }
                ]
            ),
            "closedByPullRequestsReferences": connection(
                [{"url": "https://github.com/example/demo/pull/8"}]
            ),
        }
        config = ROOT / "docs/projects.example.json"
        proposal = github_sync.proposal(
            issue, "example/demo", json.loads(config.read_text())["demo"], True
        )
        self.assertEqual(
            (proposal["paths"], proposal["priority"], proposal["requires"]),
            (["docs"], 10, [4]),
        )
        for flags, expected in [
            ([], 0),
            (["--apply"], 0),
            (["--close-completed"], 0),
            (["--apply", "--close-completed"], 1),
        ]:
            with (
                patch.object(
                    sys, "argv", ["sync", "demo", "--config", str(config), *flags]
                ),
                patch.object(github_sync, "snapshot", return_value=[issue]),
                patch.object(
                    github_sync,
                    "request",
                    return_value=[
                        {"number": 7, "task": {"status": "done"}, "action": "unchanged"}
                    ],
                ),
                patch.object(subprocess, "run") as remote,
                patch("builtins.print"),
            ):
                github_sync.main()
                self.assertEqual(remote.call_count, expected)
        with self.assertRaises(ValueError):
            github_sync.proposal(issue, "another/repo", {}, True)
        self.assertNotIn(
            "requires", github_sync.proposal(issue, "another/repo", {}, False)
        )


class Integration(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            self.port = sock.getsockname()[1]
        server = subprocess.Popen(
            [
                BIN,
                "serve",
                "--port",
                str(self.port),
                "--db",
                Path(directory.name) / "test.db",
            ],
            stderr=subprocess.PIPE,
        )
        self.addCleanup(server.stderr.close)
        self.addCleanup(server.wait, 5)
        self.addCleanup(server.kill)
        self.assertIn(b"Listening", server.stderr.readline())

    def cli(self, *args):
        return json.loads(
            subprocess.check_output([BIN, "--json", "--port", str(self.port), *args])
        )

    def test_import(self):
        batch = {
            "project": "demo",
            "repo": "example/demo",
            "coordinate": True,
            "issues": [
                {
                    "number": 2,
                    "title": "second",
                    "requires": [1],
                    "priority": 3,
                    "paths": ["src"],
                    "prs": ["https://github.com/example/demo/pull/5"],
                },
                {"number": 1, "title": "first"},
            ],
        }
        sync = lambda: request(self.port, "/github", batch)
        preview = sync()
        self.assertEqual(preview[0]["task"]["depends_on"], [2])
        self.assertEqual(self.cli("list"), [])
        self.assertEqual(self.cli("history"), [])
        batch["apply"] = True
        self.assertEqual(sync(), preview)
        self.assertEqual(sync()[0]["action"], "unchanged")
        self.assertEqual(len(self.cli("list")), 2)
        self.cli("priority", "1", "42")
        self.cli("next", "demo", "--agent", "dev")
        batch["issues"][1]["prs"] = ["https://github.com/example/demo/pull/9"]
        linked = sync()[1]
        self.assertEqual(linked["action"], "links")
        self.assertEqual(linked["prs"], batch["issues"][1]["prs"])
        self.assertEqual(linked["task"]["agent"], "dev")
        batch["issues"][1]["title"] = "changed"
        result = sync()
        self.assertEqual(result[1]["action"], "conflict")
        self.assertEqual(result[1]["task"]["agent"], "dev")
        self.assertEqual(result[0]["task"]["priority"], 42)
        self.assertEqual(result[0]["prs"], batch["issues"][0]["prs"])
        batch["issues"] = [
            {"number": 3, "title": "third", "requires": [4]},
            {"number": 4, "title": "fourth", "requires": [3]},
        ]
        with self.assertRaisesRegex(ValueError, "cycle"):
            sync()
        self.assertEqual(len(self.cli("list")), 2)

        batch["issues"] = [{"number": 5, "title": "missing", "requires": [99]}]
        with self.assertRaisesRegex(ValueError, "missing dependency"):
            sync()
        self.assertEqual(len(self.cli("list")), 2)

    def test_removed_issue_can_be_imported_again(self):
        batch = {
            "project": "demo",
            "repo": "example/demo",
            "apply": True,
            "issues": [{"number": 7, "title": "Test"}],
        }
        self.cli("add", "demo", "example/demo#7 Test")
        for task_id in (1, 2):
            self.cli("remove", str(task_id))
            row = request(self.port, "/github", batch)[0]
            self.assertEqual(row["action"], "create")
            self.assertEqual(row["task"]["id"], task_id + 1)
            self.assertEqual(self.cli("list"), [row["task"]])

    def test_manual_reference(self):
        self.cli("add", "demo", "Example/Demo#7 Test")
        self.cli("next", "demo", "--agent", "worker")
        rows = request(
            self.port,
            "/github",
            {
                "project": "demo",
                "repo": "EXAMPLE/Demo",
                "apply": True,
                "issues": [
                    {"number": 7, "title": "Test"},
                    {"number": 70, "title": "Other"},
                ],
            },
        )
        self.assertEqual([row["action"] for row in rows], ["conflict", "create"])
        self.assertEqual(len(self.cli("list")), 2)
        self.assertEqual(rows[0]["task"]["agent"], "worker")

    def test_browser(self):
        from http.client import HTTPConnection

        origin = f"http://127.0.0.1:{self.port}"
        for headers, status in [
            ({"Origin": "https://other.invalid", "X-Stack-Request": "dashboard"}, 403),
            ({"Origin": origin}, 403),
            ({"Host": "other.invalid"}, 403),
            ({"Origin": "null"}, 403),
            ({"Origin": origin, "X-Stack-Request": "dashboard"}, 200),
        ]:
            c = HTTPConnection("127.0.0.1", self.port, timeout=3)
            c.request(
                "POST",
                "/pause",
                '{"project":"demo"}',
                {"Content-Type": "application/json", **headers},
            )
            self.assertEqual(c.getresponse().status, status)
            c.close()
            self.assertEqual(bool(self.cli("settings")), status == 200)
        self.assertTrue(self.cli("settings")[0]["paused"])

    def test_mcp(self):
        self.cli("add", "A & Б", "task")
        mcp = subprocess.Popen(
            [sys.executable, TOOLS / "stack_mcp.py", "--port", str(self.port)],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            text=True,
        )
        self.addCleanup(mcp.stdout.close)
        self.addCleanup(mcp.wait, 5)
        self.addCleanup(mcp.stdin.close)

        def call(method, **params):
            print(
                json.dumps(
                    {"jsonrpc": "2.0", "id": 1, "method": method, "params": params}
                ),
                file=mcp.stdin,
                flush=True,
            )
            return json.loads(mcp.stdout.readline())["result"]

        self.assertIn(
            "tools",
            call("initialize", protocolVersion="2025-06-18", capabilities={})[
                "capabilities"
            ],
        )
        print('{"jsonrpc":"2.0","method":"notifications/initialized"}', file=mcp.stdin)
        self.assertTrue(call("tools/list")["tools"])

        def tool(name, **args):
            result = call("tools/call", name=name, arguments=args)
            self.assertFalse(result["isError"], result)
            return json.loads(result["content"][0]["text"])

        self.assertEqual(tool("list", project="A & Б"), self.cli("list"))
        task = tool("next", project="A & Б", agent="mcp")
        self.assertIsNone(self.cli("next", "A & Б", "--agent", "cli"))
        self.assertTrue(
            call(
                "tools/call",
                name="release",
                arguments={"id": 1, "agent": "mcp", "lease": "wrong"},
            )["isError"]
        )
        tool("heartbeat", id=1, agent="mcp", lease=task["lease"])
        self.cli("done", "1", "--agent", "mcp", "--lease", task["lease"])
        self.assertEqual(tool("list")[0]["status"], "done")


if __name__ == "__main__":
    unittest.main()
