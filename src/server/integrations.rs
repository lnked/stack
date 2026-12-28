//! Import structured GitHub metadata only. Credentials and remote writes stay in the client.
use super::*;
use serde_json::{Value, json};

pub(super) fn init(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "
    CREATE TABLE IF NOT EXISTS github_issues (
        project TEXT NOT NULL, repo TEXT NOT NULL, number INTEGER NOT NULL,
        task_id INTEGER NOT NULL UNIQUE REFERENCES tasks(id),
        title TEXT NOT NULL, prs TEXT NOT NULL, planned INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY(project,repo,number)
    );
    CREATE TRIGGER IF NOT EXISTS github_manual_priority AFTER UPDATE OF priority ON tasks
    BEGIN UPDATE github_issues SET planned=1 WHERE task_id=NEW.id; END;
    ",
    )
}

pub(super) fn routes() -> Router<Db> {
    Router::new().route("/github", post(sync))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Batch {
    project: String,
    repo: String,
    #[serde(default)]
    apply: bool,
    #[serde(default)]
    coordinate: bool,
    issues: Vec<Issue>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Issue {
    number: i64,
    title: String,
    #[serde(default)]
    prs: Vec<String>,
    #[serde(default)]
    priority: i64,
    #[serde(default)]
    paths: Vec<String>,
    #[serde(default)]
    requires: Vec<i64>,
}

async fn sync(
    State(db): State<Db>,
    body: Result<Json<Batch>, JsonRejection>,
) -> ApiResult<Json<Vec<Value>>> {
    let Json(mut batch) = body.map_err(|_| invalid("expected GitHub issue batch"))?;
    validate(&batch.project)?;
    validate(&batch.repo)?;
    batch.repo.make_ascii_lowercase();
    let mut numbers = std::collections::HashSet::new();
    for issue in &batch.issues {
        validate(&issue.title)?;
        if issue.number <= 0 || !numbers.insert(issue.number) {
            return Err(invalid("invalid or duplicate issue number"));
        }
        for pr in &issue.prs {
            validate(pr)?
        }
    }
    db.write(move |conn| {
        // Run exactly the same constraints and cycle checks for preview and apply.
        conn.execute_batch("SAVEPOINT import_batch")?;
        let result = import(conn, &batch)?;
        if !batch.apply {
            conn.execute_batch("ROLLBACK TO import_batch")?;
        }
        conn.execute_batch("RELEASE import_batch")?;
        Ok(Json(result))
    })
    .await
}

fn linked(conn: &Connection, b: &Batch, number: i64) -> ApiResult<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT task_id FROM github_issues WHERE project=?1 AND repo=?2 AND number=?3",
            params![b.project, b.repo, number],
            |r| r.get(0),
        )
        .optional()?)
}

fn import(conn: &Connection, b: &Batch) -> ApiResult<Vec<Value>> {
    let mut entries = Vec::new();
    for i in &b.issues {
        let title = format!("{}#{} {}", b.repo, i.number, i.title);
        let prs = serde_json::to_string(&i.prs).map_err(internal)?;
        let (id, action) = if let Some(id) = linked(conn, b, i.number)? {
            let task = read_task(conn, id)?;
            let (old, links): (String, String) = conn.query_one(
                "SELECT title,prs FROM github_issues WHERE task_id=?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            if task.title != old {
                (id, "conflict")
            } else if old == title && links == prs {
                (id, "unchanged")
            } else if old == title {
                // A PR is often opened after assignment. Only refresh the link metadata.
                conn.execute(
                    "UPDATE github_issues SET prs=?1 WHERE task_id=?2",
                    params![prs, id],
                )?;
                record(conn, id, "github-links", None)?;
                (id, "links")
            } else if task.status != "queued" {
                (id, "conflict")
            } else {
                conn.execute("UPDATE tasks SET title=?1 WHERE id=?2", params![title, id])?;
                conn.execute(
                    "UPDATE github_issues SET title=?1,prs=?2 WHERE task_id=?3",
                    params![title, prs, id],
                )?;
                record(conn, id, "github-update", None)?;
                (id, "update")
            }
        } else {
            // Existing manually entered references must not be silently adopted or duplicated.
            let prefix = format!("{}#{}", b.repo, i.number);
            let existing = conn
                .query_row(
                    "SELECT id FROM queue_tasks WHERE project=?1
                 AND (lower(title)=?2 OR instr(lower(title),?2||' ')=1)
                 ORDER BY id LIMIT 1",
                    params![b.project, prefix],
                    |r| r.get::<_, i64>(0),
                )
                .optional()?;
            if let Some(id) = existing {
                (id, "conflict")
            } else {
                conn.execute(
                    "INSERT INTO tasks(project,title,priority) VALUES(?1,?2,0)",
                    params![b.project, title],
                )?;
                let id = conn.last_insert_rowid();
                conn.execute("INSERT INTO github_issues(project,repo,number,task_id,title,prs) VALUES(?1,?2,?3,?4,?5,?6)",params![b.project,b.repo,i.number,id,title,prs])?;
                record(conn, id, "github-import", None)?;
                (id, "create")
            }
        };
        entries.push((i, id, action));
    }
    let mut result = Vec::new();
    for (i, id, action) in entries {
        let task = read_task(conn, id)?;
        let mut plan = "skipped";
        if b.coordinate && action != "conflict" && task.status == "queued" {
            let planned: bool = conn.query_one(
                "SELECT planned FROM github_issues WHERE task_id=?1",
                [id],
                |r| r.get(0),
            )?;
            if planned
                || task.priority != 0
                || !task.depends_on.is_empty()
                || !task.paths.is_empty()
            {
                plan = "preserved";
            } else {
                let deps = i
                    .requires
                    .iter()
                    .map(|n| linked(conn, b, *n))
                    .collect::<ApiResult<Option<Vec<_>>>>()?;
                if let Some(deps) = deps {
                    for dep in deps {
                        add_dependency(conn, id, dep)?;
                    }
                    for path in &i.paths {
                        conn.execute(
                            "INSERT INTO paths(task_id,path) VALUES(?1,?2) ON CONFLICT DO NOTHING",
                            params![id, normalize_path(path)?],
                        )?;
                    }
                    conn.execute(
                        "UPDATE tasks SET priority=?1 WHERE id=?2",
                        params![i.priority, id],
                    )?;
                    record(conn, id, "coordinate", None)?;
                    plan = "proposed";
                } else {
                    return Err(conflict("missing dependency in coordinated import"));
                }
            }
        }
        let prs: Option<String> = conn
            .query_row(
                "SELECT prs FROM github_issues WHERE task_id=?1",
                [id],
                |r| r.get(0),
            )
            .optional()?;
        let links: Vec<String> =
            serde_json::from_str(prs.as_deref().unwrap_or("[]")).map_err(internal)?;
        result.push(json!({"number":i.number,"action":action,"plan":plan,"prs":links,"task":read_task(conn,id)?}));
    }
    Ok(result)
}
