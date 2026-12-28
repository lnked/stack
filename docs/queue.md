# Scheduling and recovering tasks

[Русский](queue.ru.md) · [Setup](../README.md)

## Leases

`stackq --json next demo --agent worker-1 --ttl 900` returns a task or `null`. Save the task ID, agent and private `lease` from the claim. Only the claim response includes the token. Use a unique agent per session. `ttl` is in seconds, from 1 to 86400, with a default of 3600. Renew well before `expires_at` (Unix seconds). A heartbeat resets the deadline to server time plus the original TTL.

```sh
stackq heartbeat 1 --agent worker-1 --lease "$LEASE"
stackq done 1 --agent worker-1 --lease "$LEASE"
```

Use `release` instead of `done` to return unfinished work. A lost token cannot be retrieved with `list`. An expired assignment stays visible as `expired` and holds its slot and paths. Stop work on a rejected renewal. Check that the owner has stopped, then run `stackq reclaim 1 --agent operator --expires-at "$OBSERVED_DEADLINE"` with the exact expired deadline from `list`. A changed or live assignment cannot be reclaimed. A new claim always has a new lease, even with the same agent name.

## Project controls

```sh
stackq pause demo
stackq priority 1 -2
stackq limit 2 --project demo
stackq limit 4
stackq settings
stackq resume demo
stackq next --any --agent worker-2
```

Priority changes apply only to queued tasks. Pausing a project or reducing its limit preserves existing assignments. Limits count running workers and active reviewers. Zero removes a limit. The global limit has a null project in settings. Both claim commands select the highest priority and then lowest ID across eligible tasks, optionally restricted to one project. They skip paused or full queues.

## Independent review

In a fresh database, start with three distinct session names. Replace the lease variables with the tokens from the corresponding claims and use an immutable revision identifier.

```sh
stackq add demo "Update guide" --review --coordinator lead
stackq next demo --agent author
stackq submit 1 --agent author --lease "$WORK" --version v1
stackq review-next demo --agent reader
stackq rework 1 --agent reader --lease "$CHECK" --version v1
stackq next demo --agent author
stackq submit 1 --agent author --lease "$NEW_WORK" --version v2
stackq review-next demo --agent reader
stackq approve 1 --agent reader --lease "$NEW_CHECK" --version v2
```

The coordinator cannot claim the task. Anyone who has claimed work on it cannot review it, and vice versa. These checks rely on honest session names in a trusted local environment. Stack cannot verify the actual contents of a revision. A required review blocks `done`. Submitting moves work to `review`, retaining paths and blocking dependents while freeing a worker slot. A review claim moves it to `reviewing`. The `agent` remains the author and `reviewer` identifies the reviewer. Releasing or reclaiming a review returns that version to `review`. Rework returns the task to `queued` and requires a previously unused version. Only approval of the claimed version completes it.

## Removing tasks

`stackq remove 42` removes one task, `stackq clear demo` clears the group of tasks in project `demo`, and `stackq clear --all` clears the whole stack. Clear requires a project or an explicit `--all`. With `--json`, the result is a count such as `{"removed":2}`. An empty group returns zero. An unknown ID returns HTTP 404.

Only `queued` and `done` tasks can be removed. The entire operation fails with HTTP 409 if the selection includes assigned work, a lease (even expired), a pending or active review, or a task required by another task outside the selection.

Removed tasks disappear from lists and claims. History records a `remove` event with status `removed`. IDs are never reused. Pauses and limits stay in place. Removal drops local GitHub bindings. A later import can recreate an open issue with a new ID. There is no undo command. To roll back to an older version, restore the backup as described below.

## History and HTTP

`stackq history demo --id 1` shows events in commit order. Both filters are optional. A task change and its event commit together. The log includes Unix seconds, project, task ID, agent when supplied, action, previous and current status, and version. It omits leases, titles, paths and request bodies. Keep secrets out of names and version identifiers.

| Endpoint | JSON fields or query |
| --- | --- |
| POST /tasks | Add `review: true` together with `coordinator` for required review |
| POST /next, /review-next | `agent`, either `project` or `any: true`, optional `ttl` |
| POST /tasks/{id}/heartbeat, /tasks/{id}/done, /tasks/{id}/release | `agent`, `lease` |
| POST /tasks/{id}/submit, /tasks/{id}/approve, /tasks/{id}/rework | `agent`, `lease`, `version` |
| POST /tasks/{id}/reclaim | `agent`, `expires_at` |
| POST /tasks/{id}/priority | Integer `priority`, optional `agent` |
| POST /pause, /resume | `project`, optional `agent` |
| POST /limit | Nonnegative integer `limit`, optional `project` and `agent` |
| POST /remove | Exactly one of `id`, `project` or `all: true` |
| GET /settings | No parameters |
| GET /history | Optional query parameters `project` and `id` |

## Upgrade and rollback

For a running setup.sh server, pause clients and any other writers and run `stackq update` (0.3.0+). Stack builds and verifies the replacement before stopping the server. It then uses SQLite to save and check a standalone snapshot including committed WAL changes in `~/.local/share/stackq/backup-*/stack.db`. Keep the printed path private. No old WAL or SHM files belong with this snapshot. Backups remain until you remove them.

The new process binds the port and checks the queue before committing startup SQL. A failed startup before commit rolls back that transaction. On failure Stack attempts to restore and restart the previous executable if the installation is unchanged. If Stack cannot make a backup, the server stays stopped. Make a manual backup before restarting it. After commit Stack never overwrites the live queue with a snapshot. Check the reported error, PID and log before any manual recovery.

For manual upgrades, stop all writers. Keep an offline backup of the stopped database including any WAL files. Upgrade server and clients together. Startup adds tables and a view and records a snapshot for existing tasks. Already running legacy tasks can still be finished or released once by the original agent without a lease. Every subsequent claim requires a lease.

Older binaries ignore reservations or review state they do not recognize. Never run old and new servers against the same database. For rollback, stop all clients and the server, keep the current database separately, then restore the complete pre-upgrade backup and matching binaries. Reconcile later changes before accepting work again.
