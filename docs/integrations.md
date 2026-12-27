# Local tools

[Setup](../README.md) · [Leases and review](queue.md)

The Python tools use Python 3.10+ and the standard library. Run them from the repository root. Start the server first for the HTTP clients. Pass `--port N` to match a nondefault server port.

## Dashboard

Open [Stack](http://127.0.0.1:7878/) on the server computer. Select a project or status, search by title, ID or agent, and use **Refresh** to reload tasks and history. **Pause** stops new assignments in a project. **Resume** permits them again. Change a queued task’s priority with **Save**.

The server binds to IPv4 loopback. Use the literal address above. Browser writes require the matching origin and a custom header. The API accepts local command-line clients without an origin. This is a trusted single-user service. Keep it off public interfaces, proxies and tunnels.

## GitHub and coordinator

Install and authenticate the GitHub CLI with read access to the configured repositories. Copy [projects.example.json](projects.example.json) outside Git. Set each project’s repository and optional label mappings. Never put access tokens in the file.

```sh
python3 tools/github_sync.py demo --config ~/projects.json
python3 tools/github_sync.py demo --config ~/projects.json --coordinate
python3 tools/github_sync.py demo --config ~/projects.json --coordinate --apply
```

By default, the command previews importing open issues and linked pull request URLs. The server runs the proposal in a transaction and rolls it back. IDs in previews can change. Inspect the JSON lines before applying. Each binding uses project, repository and issue number. Repeating an import refreshes queued titles. When the title still matches, the import can refresh PR links even after assignment or completion. A link change requires a subsequent unchanged sync before outbound closure. Conflicting edits and manually entered references such as `example/demo#42 Fix build` report `conflict`. Resolve these manually. Closed issues disappearing from the snapshot never delete or complete tasks.

With `--coordinate`, the highest matching label priority wins. Path labels contribute a union of project-relative paths. GitHub blockers become dependencies within the same repository. Missing or cross-repository open blockers, truncated relations, cycles and invalid paths stop the batch. Planning only changes untouched queued tasks once. Existing priorities, dependencies, paths and active assignments are preserved. Review untrusted issue text before executing work.

To preview closing open GitHub issues linked to completed local tasks, add `--close-completed`. Only combining that flag with `--apply` enables external writes. Use this only with authorization. Each successful close is independent of the local transaction. After a partial failure, preview again and retry the remaining open issues. The tool never merges pull requests.

## MCP for Codex

Add a server to your Codex config with absolute paths appropriate to your machine.

```toml
[mcp_servers.stack]
command = "/usr/bin/python3"
args = ["/Users/alice/projects/stack/tools/stack_mcp.py", "--port", "7878"]
```

The [stdio MCP server](https://modelcontextprotocol.io/specification/2025-06-18/basic/lifecycle) provides `list`, `history`, `add`, `next`, `heartbeat`, `release` and `done` through the same HTTP service as the CLI. Select the explicit project or the Git origin’s owner/repository. Use a unique session ID for `agent`. For example, call `list` with `{"project":"example/demo"}`. Only on assignment, call `next` once with `{"project":"example/demo","agent":"session-42"}`. Save the returned ID and lease privately. Renew before expiration. Use those same values for completion or release. Use the CLI for review submissions. Do not claim twice through different clients.

## Heavy commands

```sh
python3 tools/heavy.py -- cargo test --locked -j1 -- --test-threads=1
```

Wrap the foreground command once. The wrapper delegates to `codex-heavy` when available and runs nested commands directly when `CODEX_HEAVY_OWNER` is set. Otherwise it waits on the per-user advisory lock at `~/.local/state/codex-heavy/slot.lock`. Waiting commands do not change task ownership or queue order. The OS releases the lock when the last process holding the descriptor exits, including after a crash. Keep the command in the foreground and avoid daemons that inherit open descriptors. The fallback serializes jobs without checking memory pressure. It does not persist waiting processes across a reboot.

## Optional macOS login service

Run `bash setup.sh` once. Verify the background process as described in the README and stop it before using launchd. Confirm that port 7878 is free. The example uses the installed executable and the same persistent database. Replace every `/Users/alice` in the copied file with your absolute home directory. Do not put shell variables in the plist.

```sh
mkdir -p "$HOME/Library/LaunchAgents"
file="$HOME/Library/LaunchAgents/local.stackq.plist"
cp -i docs/local.stackq.plist "$file"
# Edit the copied file before continuing.
plutil -lint "$file"
launchctl bootstrap "gui/$(id -u)" "$file"
launchctl print "gui/$(id -u)/local.stackq"
~/.local/bin/stackq --json list
tail -n 20 "$HOME/.local/share/stackq/launch.err"
```

The service starts at login. Standard output goes to `launch.log` and errors to `launch.err` in the data directory. Issues such as port conflicts appear in the error log. To stop it for this login, run the first command below. To remove autostart, also run the second. Both leave the database and logs in place.

```sh
launchctl bootout "gui/$(id -u)/local.stackq"
rm -i "$HOME/Library/LaunchAgents/local.stackq.plist"
```

For upgrades, unload the service before running setup. Stop the process started by setup before bootstrapping launchd again. The PID file from setup does not track the launchd process.
