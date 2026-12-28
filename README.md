# Stack

**English** · [Русский](readme/ru.md)

Stack is a local task queue for people and agents working across multiple projects. One server stores tasks in SQLite. Use the `stackq` CLI or the HTTP API to manage them. Run `stackq list` to see all projects or `stackq list demo` to see just the `demo` queue.

[Leases, limits, review and history](docs/queue.md) · [Dashboard, GitHub, MCP and launchd](docs/integrations.md)

## Ask an agent to set up Stack

On macOS or Linux, send this prompt to an agent with terminal access.

> Set up the task queues from https://github.com/lnked/stack. Read AGENTS.md and README.md, install the dependencies, start the server, and check the task list. Install the Stack skill for future chats and check its status. Leave my personal instructions unchanged.

The agent needs access to the repository and permission to install software. [AGENTS.md](AGENTS.md) covers setup and configuration for future chats. Once Stack is running, try asking “Show me the tasks for example/docs” or “Claim the next task for example/docs.”

### Set up the background server yourself

Run `bash setup.sh` from the repository root. The script builds Stack, installs `stackq` in `~/.local/bin`, and starts the server in the background. Run `~/.local/bin/stackq list` to check the connection. Add `~/.local/bin` to your `PATH` if needed.

If the server is already running, the script checks it and preserves the queue. It leaves your agent instructions unchanged.

The database (`stack.db`), log (`server.log`), and process ID (`server.pid`) live in `~/.local/share/stackq/`.

- **Stop** — Run `ps -p "$(cat ~/.local/share/stackq/server.pid)" -o command=`. Only run `kill PID` after confirming that the PID belongs to your `stackq serve` process. Replace `PID` with the number from `server.pid`.
- **Manual upgrade** — Stop the server, [back up the database](docs/queue.md#upgrade-and-rollback), update the clone, and run `bash setup.sh` again.
- **After a reboot** — Update the clone before rerunning `bash setup.sh`. The script rebuilds from that clone and can overwrite a newer CLI. For optional login startup, see [launchd](docs/integrations.md#optional-macos-login-service). Queues stay local to each computer.

## Optional agent skill

With **0.4.0 or later**, run `bash setup.sh --with-skill` to include the [Stack skill](skills/stack/SKILL.md). This also works with a running setup server. Plain `bash setup.sh` skips the skill. For an existing installation, run the following from any directory.

```sh
stackq skill install
stackq --json skill status
```

Codex, Cursor and Gemini CLI share `~/.agents/skills/stack`. Claude Code gets an identical copy in `~/.claude/skills/stack`. Start a new chat and ask “Show my Stack queue” or “Work through this project's queue until nothing is available or you hit a blocker.” No agent settings or personal instruction files are edited. If you previously added a Stack block to your instructions, check it for outdated commands that omit the lease.

- `stackq skill update` refreshes existing managed copies from the installed CLI. `stackq update` does this automatically, including on retry. It never opts you in. Check `skill_error` in JSON if the CLI upgraded but the skill did not.
- `stackq skill status` reports `absent`, `partial`, `outdated` or `installed`. Repeat `stackq skill install` to restore a missing copy. On conflict, inspect both directories and move your custom files to a safe location before retrying. Stack refuses to replace modified or unmanaged skills.
- `stackq skill uninstall` removes both managed copies and leaves the queue intact. All four commands accept `--json` before `skill`.

**Upgrading from 0.3.0?** Run `stackq update`, check `stackq --version`, then opt in once with `stackq skill install`. For earlier versions, follow the upgrade steps below first.

## Update the CLI and server

On macOS and Linux, run these commands from any directory.

```sh
stackq update
stackq --version
```

Starting with 0.2.0, `stackq update` compares the installed version with the package version on [Stack’s main branch](https://github.com/lnked/stack/tree/main). If the installed version is current or newer, the executable stays in place. For scripts, use `stackq --json update`.

The updater needs network access, Git, Rust with Cargo, a C compiler and write access to the installation directory. It creates a temporary checkout under your home directory, builds a newer version with the locked dependencies and checks the executable before replacing it. Run the installed copy. The updater refuses to replace a development build inside a Git checkout. Your working copy and the `~/.local/bin/stackq` link stay intact. If the download, build or validation fails, the previous version remains available.

Starting with **0.3.0**, when a newer version is available, the updater also restarts a running server installed by `setup.sh`. It checks the PID, command, port, log and database before stopping it. Allow a short interruption while Stack [backs up the queue and restarts](docs/queue.md#upgrade-and-rollback). JSON output includes `restarted` and the backup path in `backup` (otherwise `false` and `null`).

**Coming from 0.2.0?** Run `stackq update` to replace the executable, then `stackq update --restart` once with 0.3.0 or later to update your running setup server. This flag forces a backup and restart even when the CLI is current. The first command already discarded the 0.2.0 executable, so automatic recovery can only relaunch the installed version.

A stopped server stays stopped. For Cargo, direct launches and launchd, manage the server and [backup](docs/queue.md#upgrade-and-rollback) yourself. If ownership is uncertain, check `server.pid` and `server.log` before retrying. The updater never changes login settings. Keep your clone current before rerunning `setup.sh`.

**Coming from 0.1.0?** That version has no `update` command. Upgrade once using your original installation method from an up-to-date clone. For a managed installation, use the server upgrade steps above. For Cargo, run `cargo install --path . --locked --force` from the clone.

## Run the server in the foreground

You'll need Git, stable [Rust with Cargo](https://rustup.rs/), and a C compiler to build SQLite. Install the Xcode Command Line Tools on macOS or `build-essential` on Debian or Ubuntu.

```sh
git clone https://github.com/lnked/stack.git
cd stack
cargo install --path . --locked
stackq serve --db "$HOME/stack.db"
```

If your shell can't find `stackq`, run `export PATH="$HOME/.cargo/bin:$PATH"`. To run Stack without installing it, use `cargo build --locked` and invoke `./target/debug/stackq` from the repository root.

## Share a queue between agents

Leave the server running and open a second terminal. Adding the first task creates the project.

```sh
stackq add demo "Write the guide"
stackq add demo "Fix search" --priority 10
stackq add docs "Check links" --priority 20
stackq list
stackq list demo
```

Now have two agents claim tasks from the same project.

```sh
stackq next demo --agent alice
stackq next demo --agent bob
stackq list demo
```

Alice gets “Fix search” and Bob gets “Write the guide.” The task in `docs` stays in its own queue. Stack picks the highest-priority available task first and breaks ties by taking the oldest task. Priority defaults to 0.

Each call to `next` immediately claims a task if one is available. Use `list` to inspect the queue without claiming anything.

To finish a task or return it to the queue, use the IDs from `next` and set `ALICE_LEASE` and `BOB_LEASE` to the respective lease tokens. These IDs assume you started with an empty database.

```sh
stackq done 2 --agent alice --lease "$ALICE_LEASE"
stackq release 1 --agent bob --lease "$BOB_LEASE"
stackq --json list demo
```

| Status | Meaning |
| --- | --- |
| `queued` | Waiting for an agent. The task may be blocked. |
| `running` | Claimed by an agent until `done` or `release`. |
| `review` | Waiting for review |
| `reviewing` | Claimed by a reviewer |
| `done` | Complete and still visible in the list. |

Use a unique session name. Renew the lease with `heartbeat`. If an agent stops working and its lease expires, follow the [recovery procedure](docs/queue.md).

## Dependencies and paths

This example starts with an empty database and creates a chain of three tasks.

```sh
stackq add demo "Update the API" --path src/api
stackq add demo "Test the API" --depends-on 1 --path src/api/tests
stackq add demo "Prepare the release" --path docs --path CHANGELOG.md
stackq depend 3 2
```

Task 2 waits for task 1. The command `depend 3 2` makes task 3 wait for task 2. You can add dependencies only to `queued` tasks. Repeat `--depends-on ID` to specify multiple prerequisites. IDs are unique across the database, so dependencies can span projects.

Every prerequisite must exist and reach `done` before an agent can claim the dependent task. Running `release` keeps dependencies intact. Stack rejects cycles, including self-dependencies. If task creation fails, Stack rolls back the entire operation.

Use `--path` to specify a file or directory relative to the project root. Stack compares paths by name, respecting case, without reading the filesystem or resolving symlinks. Use `/` as the separator. Stack normalizes repeated separators, `.`, and internal `..` segments. It rejects absolute paths and paths that escape the project root. The path `.` overlaps every specified path in the project. Tasks without paths reserve nothing.

Claiming a task reserves all its paths in one atomic operation. While it is `running`, other tasks in the same project must wait if their paths overlap. For example, `src/api` overlaps `src` and `src/api/tests`, but is separate from `src/api2`. Reservations survive server restarts. Both `done` and `release` free the paths. Claiming a released task reserves its paths again.

`next` ranks only available tasks by priority and age. If all tasks are blocked, it returns the same result as an empty queue. You can still see every task with `list`.

## Removing tasks

Use `stackq remove 42` to remove one task by ID, `stackq clear demo` to clear project `demo`, or `stackq clear --all` to clear the entire stack. Check your selection with `stackq list` first. See [restrictions and history](docs/queue.md#removing-tasks).

## Server and data

The server listens on `127.0.0.1:7878`. To change the port, use the same option on both sides, for example `stackq --port 8787 serve --db "$HOME/stack.db"` and `stackq --port 8787 list`.

Press Ctrl+C to stop a foreground server. Use the same database file when you restart it. Without `--db`, the server uses `stack.db` in its working directory. SQLite may create companion files ending in `-wal` and `-shm` in WAL mode.

**Use Stack only in a trusted local environment.** Keep each lease private. Stack checks the lease and agent name, but local clients can choose any name. There is no authentication. Keep the port private, avoid proxies and tunnels, and keep secrets out of task titles.

## HTTP API

```sh
curl -sS -H 'Content-Type: application/json' -d '{"project":"demo","title":"Update the example","priority":30}' http://127.0.0.1:7878/tasks
curl -sS 'http://127.0.0.1:7878/tasks?project=demo'
curl -sS -H 'Content-Type: application/json' -d '{"project":"demo","agent":"worker-3"}' http://127.0.0.1:7878/next
```

| Method and path | Request | Result |
| --- | --- | --- |
| `POST /tasks` | `project`, `title`. Optional fields include `priority`, `depends_on` (array of IDs), and `paths` (array of strings). | Created task, HTTP 201 |
| `POST /tasks/{id}/dependencies` | `{"depends_on": 1}` | Task with the new dependency |
| `POST /remove` | `{"id":42}`, `{"project":"demo"}` or `{"all":true}` | Count of removed tasks, e.g. `{"removed":1}` |
| `GET /tasks` | No body. Optional query parameter `?project=demo`. | Array of tasks |
| `POST /next` | `project`, `agent` | Claimed task or `null` if none is available |
| `POST /tasks/{id}/done` | `agent`, `lease` | Completed task |
| `POST /tasks/{id}/release` | `agent`, `lease` | Task returned to the queue |

With a fresh database, the last request above returns the following task.

```json
{"id":1,"project":"demo","title":"Update the example","priority":30,"status":"running","agent":"worker-3","lease":"<example>","expires_at":1800000000}
```

Responses include `depends_on` and `paths` as sorted arrays of unique values and omit empty arrays. An invalid path returns HTTP 400. A missing ID returns 404. A dependency cycle, wrong owner, or invalid task state returns 409.

For scripts, use `stackq --json next demo --agent worker-3`. If no task is available, the CLI prints `null` and exits successfully. On error, it writes to stderr and exits with a nonzero status.

## Development

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
python3 tests/adapters.py
```

[Project issues](https://github.com/lnked/stack/issues)

The installer test requires Python 3 and a free port 7878. Run `python3 tests/setup.py` to start a server in a temporary home directory, verify that repeated setup preserves tasks and protects unrelated files, and stop the test server. If you have `codex-heavy`, run `~/.local/bin/codex-heavy -- python3 tests/setup.py` because the test overrides `HOME`.
