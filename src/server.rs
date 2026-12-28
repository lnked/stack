mod integrations;
mod web;
use super::{Claim, Dependency, Error, Failure, NewTask, Owner, Task};
use super::{Limit, Priority, Project, Reclaim, Removal, RemovalResult};
use axum::routing::get;
use axum::{
    Json, Router,
    extract::{
        Path, Query, State,
        rejection::{JsonRejection, PathRejection, QueryRejection},
    },
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    net::SocketAddrV4,
    path::PathBuf,
    sync::{Arc, Mutex},
};

#[derive(Clone)]
struct Db(Arc<Mutex<Connection>>);

pub async fn serve(addr: SocketAddrV4, path: PathBuf) -> Result<(), Error> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let db = Connection::open(path)?;
    db.execute_batch(
        "
        PRAGMA journal_mode=WAL;
        PRAGMA foreign_keys=ON;
        BEGIN IMMEDIATE;
        CREATE TABLE IF NOT EXISTS tasks (
            id INTEGER PRIMARY KEY,
            project TEXT NOT NULL,
            title TEXT NOT NULL,
            priority INTEGER NOT NULL,
            status TEXT NOT NULL DEFAULT 'queued',
            agent TEXT,
            CHECK ((status='queued' AND agent IS NULL)
                OR (status IN ('running','done') AND agent IS NOT NULL))
        );
        CREATE TABLE IF NOT EXISTS dependencies (
            task_id INTEGER NOT NULL REFERENCES tasks(id),
            depends_on INTEGER NOT NULL REFERENCES tasks(id),
            PRIMARY KEY (task_id,depends_on),
            CHECK (task_id <> depends_on)
        );
        CREATE TABLE IF NOT EXISTS paths (
            task_id INTEGER NOT NULL REFERENCES tasks(id),
            path TEXT NOT NULL,
            PRIMARY KEY (task_id,path)
        );
        CREATE TABLE IF NOT EXISTS leases (
            task_id INTEGER PRIMARY KEY REFERENCES tasks(id),
            token TEXT NOT NULL, expires_at INTEGER NOT NULL, ttl INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS reviews (
            task_id INTEGER PRIMARY KEY REFERENCES tasks(id),
            coordinator TEXT NOT NULL, version TEXT, reviewer TEXT,
            submitted INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS settings (
            project TEXT PRIMARY KEY NOT NULL, paused INTEGER NOT NULL DEFAULT 0,
            capacity INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS history (
            seq INTEGER PRIMARY KEY, task_id INTEGER NOT NULL REFERENCES tasks(id),
            time INTEGER NOT NULL DEFAULT (unixepoch()), action TEXT NOT NULL,
            agent TEXT, previous_status TEXT, status TEXT NOT NULL, version TEXT
        );
        CREATE INDEX IF NOT EXISTS task_events ON history(task_id,seq);
        INSERT INTO history(task_id,action,agent,status)
            SELECT id,'snapshot',agent,status FROM tasks t
            WHERE NOT EXISTS(SELECT 1 FROM history WHERE task_id=t.id);
        CREATE VIEW IF NOT EXISTS task_state AS
            SELECT t.*, r.coordinator,r.version,r.reviewer,l.expires_at,
              coalesce(l.expires_at<=unixepoch(),0) AS expired,
              CASE WHEN r.submitted=1 AND t.status='running'
                   THEN CASE WHEN r.reviewer IS NULL THEN 'review' ELSE 'reviewing' END
                   ELSE t.status END AS phase
            FROM tasks t LEFT JOIN reviews r ON r.task_id=t.id LEFT JOIN leases l ON l.task_id=t.id;
        CREATE TABLE IF NOT EXISTS removed_tasks (
            task_id INTEGER PRIMARY KEY REFERENCES tasks(id)
        );
        CREATE VIEW IF NOT EXISTS queue_tasks AS
            SELECT * FROM task_state WHERE id NOT IN (SELECT task_id FROM removed_tasks);
        CREATE INDEX IF NOT EXISTS running ON tasks(project) WHERE status='running';
        CREATE INDEX IF NOT EXISTS queue ON tasks(project,priority DESC,id) WHERE status='queued';
    ",
    )?;
    integrations::init(&db)?;
    let startup = crate::update::startup(&db)?;
    db.execute_batch("COMMIT")?;
    let app = Router::new()
        .merge(integrations::routes())
        .merge(web::routes())
        .route("/history", get(history))
        .route("/settings", get(settings))
        .route("/pause", post(pause))
        .route("/resume", post(resume))
        .route("/limit", post(limit))
        .route("/review-next", post(review_next))
        .route("/tasks/{id}/priority", post(priority))
        .route("/tasks/{id}/reclaim", post(reclaim))
        .route("/tasks/{id}/heartbeat", post(heartbeat))
        .route("/tasks/{id}/submit", post(submit))
        .route("/tasks/{id}/approve", post(approve))
        .route("/tasks/{id}/rework", post(rework))
        .route("/tasks", post(add).get(list))
        .route("/tasks/{id}/dependencies", post(depend))
        .route("/remove", post(remove))
        .route("/next", post(next))
        .route("/tasks/{id}/done", post(done))
        .route("/tasks/{id}/release", post(release))
        .fallback(|| async { ApiError(StatusCode::NOT_FOUND, "unknown route") })
        .method_not_allowed_fallback(|| async {
            ApiError(StatusCode::METHOD_NOT_ALLOWED, "method not allowed")
        })
        .layer(axum::middleware::from_fn(
            move |req: axum::extract::Request, next: axum::middleware::Next| {
                web::guard(req, next, addr)
            },
        ))
        .with_state(Db(Arc::new(Mutex::new(db))));
    if let Some(channel) = startup {
        channel.committed()?;
    }
    eprintln!("Listening on http://{addr}");
    axum::serve(listener, app).await?;
    Ok(())
}

struct ApiError(StatusCode, &'static str);
type ApiResult<T> = Result<T, ApiError>;

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.0,
            Json(Failure {
                error: self.1.into(),
            }),
        )
            .into_response()
    }
}
fn invalid(message: &'static str) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, message)
}
fn internal(error: impl std::fmt::Display) -> ApiError {
    eprintln!("Database error: {error}");
    ApiError(StatusCode::INTERNAL_SERVER_ERROR, "database error")
}

impl From<rusqlite::Error> for ApiError {
    fn from(error: rusqlite::Error) -> Self {
        internal(error)
    }
}

impl Db {
    async fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Connection) -> ApiResult<T> + Send + 'static,
    ) -> ApiResult<T> {
        let db = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let mut conn = db.lock().map_err(internal)?;
            f(&mut conn)
        })
        .await
        .map_err(internal)?
    }

    async fn write<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Connection) -> ApiResult<T> + Send + 'static,
    ) -> ApiResult<T> {
        self.run(move |conn| {
            // Acquire the write lock before checking status or walking dependencies.
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let result = f(&tx)?;
            tx.commit()?;
            Ok(result)
        })
        .await
    }
}

fn task(conn: &Connection, row: &Row<'_>) -> rusqlite::Result<Task> {
    let id: i64 = row.get("id")?;
    Ok(Task {
        id,
        depends_on: conn
            .prepare_cached(
                "SELECT depends_on FROM dependencies WHERE task_id=?1 ORDER BY depends_on",
            )?
            .query_map([id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?,
        paths: conn
            .prepare_cached("SELECT path FROM paths WHERE task_id=?1 ORDER BY path")?
            .query_map([id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?,
        project: row.get("project")?,
        title: row.get("title")?,
        priority: row.get("priority")?,
        status: row.get("phase")?,
        lease: None,
        expires_at: row.get("expires_at")?,
        expired: row.get("expired")?,
        review: row.get::<_, Option<String>>("coordinator")?.is_some(),
        coordinator: row.get("coordinator")?,
        version: row.get("version")?,
        reviewer: row.get("reviewer")?,
        agent: row.get("agent")?,
    })
}
fn validate(value: &str) -> ApiResult<()> {
    let unsafe_char = |c: char| {
        c.is_control()
            || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    };
    if value.trim().is_empty() || value.chars().any(unsafe_char) {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "expected nonblank single-line text",
        ));
    }
    Ok(())
}

fn normalize_path(path: &str) -> ApiResult<String> {
    validate(path)?;
    if path.starts_with('/') {
        return Err(invalid("expected a project-relative path"));
    }
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => (),
            ".." => {
                parts.pop().ok_or_else(|| invalid("path escapes project"))?;
            }
            _ => parts.push(part),
        }
    }
    Ok(if parts.is_empty() {
        ".".into()
    } else {
        parts.join("/")
    })
}

fn add_dependency(conn: &Connection, id: i64, dependency: i64) -> ApiResult<()> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM queue_tasks WHERE id=?1)",
        [dependency],
        |r| r.get(0),
    )?;
    if !exists {
        return Err(ApiError(StatusCode::NOT_FOUND, "dependency not found"));
    }
    let cycle: bool = conn.query_row(
        "WITH RECURSIVE ancestors(id) AS (
            VALUES (?1)
            UNION
            SELECT d.depends_on FROM dependencies d JOIN ancestors a ON d.task_id=a.id
        ) SELECT EXISTS(SELECT 1 FROM ancestors WHERE id=?2)",
        [dependency, id],
        |r| r.get(0),
    )?;
    if cycle {
        return Err(ApiError(StatusCode::CONFLICT, "dependency cycle"));
    }
    conn.execute(
        "INSERT INTO dependencies(task_id,depends_on) VALUES (?1,?2) ON CONFLICT DO NOTHING",
        [id, dependency],
    )?;
    Ok(())
}

fn read_task(conn: &Connection, id: i64) -> ApiResult<Task> {
    conn.query_one("SELECT * FROM queue_tasks WHERE id=?1", [id], |row| {
        task(conn, row)
    })
    .optional()?
    .ok_or(ApiError(StatusCode::NOT_FOUND, "task not found"))
}

async fn add(
    State(db): State<Db>,
    body: Result<Json<NewTask>, JsonRejection>,
) -> ApiResult<(StatusCode, Json<Task>)> {
    let Json(input) = body.map_err(|_| {
        invalid("expected JSON with string project, string title, optional integer priority, integer array depends_on and string array paths")
    })?;
    validate(&input.project)?;
    validate(&input.title)?;
    if input.review != input.coordinator.is_some() {
        return Err(invalid("review and coordinator must be set together"));
    }
    if let Some(name) = &input.coordinator {
        validate(name)?;
    }
    let paths = input
        .paths
        .iter()
        .map(|p| normalize_path(p))
        .collect::<ApiResult<Vec<_>>>()?;
    let created = db
        .write(move |tx| {
            tx.execute(
                "INSERT INTO tasks(project,title,priority) VALUES (?1,?2,?3)",
                params![input.project, input.title, input.priority],
            )?;
            let id = tx.last_insert_rowid();
            for dependency in input.depends_on {
                add_dependency(tx, id, dependency)?;
            }
            for path in paths {
                tx.execute(
                    "INSERT INTO paths(task_id,path) VALUES (?1,?2) ON CONFLICT DO NOTHING",
                    params![id, path],
                )?;
            }
            if let Some(name) = &input.coordinator {
                tx.execute(
                    "INSERT INTO reviews(task_id,coordinator) VALUES(?1,?2)",
                    params![id, name],
                )?;
            }
            record(tx, id, "add", input.coordinator.as_deref())
        })
        .await?;
    Ok((StatusCode::CREATED, Json(created)))
}

async fn depend(
    State(db): State<Db>,
    id: Id,
    body: Result<Json<Dependency>, JsonRejection>,
) -> ApiResult<Json<Task>> {
    let Path(id) = id.map_err(|_| invalid("expected integer task ID"))?;
    let Json(input) = body.map_err(|_| invalid("expected JSON with integer depends_on"))?;
    db.write(move |tx| {
        if read_task(tx, id)?.status != "queued" {
            return Err(ApiError(StatusCode::CONFLICT, "task is not queued"));
        }
        add_dependency(tx, id, input.depends_on)?;
        record(tx, id, "depend", None).map(Json)
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Filter {
    project: Option<String>,
}

async fn list(
    State(db): State<Db>,
    query: Result<Query<Filter>, QueryRejection>,
) -> ApiResult<Json<Vec<Task>>> {
    let Query(filter) = query.map_err(|_| invalid("expected optional project query parameter"))?;
    if let Some(project) = &filter.project {
        validate(project)?;
    }
    db.run(move |conn| {
        let mut statement = conn.prepare(
            "SELECT * FROM queue_tasks WHERE ?1 IS NULL OR project=?1 ORDER BY priority DESC,id",
        )?;
        Ok(statement
            .query_map([filter.project], |row| task(conn, row))?
            .collect::<rusqlite::Result<_>>()?)
    })
    .await
    .map(Json)
}

async fn remove(State(db): State<Db>, body: Body<Removal>) -> ApiResult<Json<RemovalResult>> {
    let Json(scope) = body.map_err(|_| invalid("expected id, project or all=true"))?;
    db.write(move |c| {
        // Freeze the scope before deleting links or hiding tasks. DDL rolls back with the write.
        c.execute_batch("CREATE TEMP TABLE removing (id INTEGER PRIMARY KEY)")?;
        let removed = match scope {
            Removal::Id(id) => {
                let count = c.execute(
                    "INSERT INTO removing SELECT id FROM queue_tasks WHERE id=?1",
                    [id],
                )?;
                if count == 0 {
                    return Err(ApiError(StatusCode::NOT_FOUND, "task not found"));
                }
                count
            }
            Removal::Project(project) => {
                validate(&project)?;
                c.execute(
                    "INSERT INTO removing SELECT id FROM queue_tasks WHERE project=?1",
                    [project],
                )?
            }
            Removal::All(true) => {
                c.execute("INSERT INTO removing SELECT id FROM queue_tasks", [])?
            }
            Removal::All(false) => return Err(invalid("expected all=true")),
        };
        let busy: bool = c.query_one(
            "SELECT EXISTS(SELECT 1 FROM queue_tasks JOIN removing USING(id)
             WHERE phase NOT IN ('queued','done') OR expires_at IS NOT NULL)",
            [],
            |r| r.get(0),
        )?;
        if busy {
            return Err(conflict("cannot remove assigned tasks or pending reviews"));
        }
        let required: bool = c.query_one(
            "SELECT EXISTS(SELECT 1 FROM dependencies
             WHERE depends_on IN removing AND task_id NOT IN removing)",
            [],
            |r| r.get(0),
        )?;
        if required {
            return Err(conflict("another task depends on a selected task"));
        }
        // Keep task IDs and projects for history and never recycle an ID.
        c.execute_batch(
            "
            INSERT INTO history(task_id,action,previous_status,status,version)
                SELECT id,'remove',phase,'removed',version FROM queue_tasks JOIN removing USING(id)
                ORDER BY id;
            DELETE FROM dependencies WHERE task_id IN removing;
            DELETE FROM paths WHERE task_id IN removing;
            DELETE FROM reviews WHERE task_id IN removing;
            DELETE FROM github_issues WHERE task_id IN removing;
            UPDATE tasks SET title='' WHERE id IN removing;
            INSERT INTO removed_tasks SELECT id FROM removing;
            DROP TABLE removing;
        ",
        )?;
        Ok(Json(RemovalResult { removed }))
    })
    .await
}

fn conflict(message: &'static str) -> ApiError {
    ApiError(StatusCode::CONFLICT, message)
}

fn record(conn: &Connection, id: i64, action: &str, agent: Option<&str>) -> ApiResult<Task> {
    let task = read_task(conn, id)?;
    conn.execute(
        "INSERT INTO history(task_id,action,agent,previous_status,status,version)
        SELECT ?1,?2,?3,h.status,?4,CASE WHEN ?2='rework' THEN h.version ELSE ?5 END
        FROM (SELECT max(seq) AS latest FROM history WHERE task_id=?1) p
        LEFT JOIN history h ON h.seq=p.latest",
        params![id, action, agent, task.status, task.version],
    )?;
    Ok(task)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryFilter {
    project: Option<String>,
    id: Option<i64>,
}

async fn history(
    State(db): State<Db>,
    query: Result<Query<HistoryFilter>, QueryRejection>,
) -> ApiResult<Json<Vec<Value>>> {
    let Query(f) = query.map_err(|_| invalid("expected project or id query parameter"))?;
    if let Some(p) = &f.project {
        validate(p)?;
    }
    db.run(move |conn| {
        let mut stmt = conn.prepare(
            "SELECT t.id,t.project,h.time,h.action,h.agent,h.previous_status,h.status,h.version
            FROM history h JOIN tasks t ON t.id=h.task_id
            WHERE (?1 IS NULL OR t.project=?1) AND (?2 IS NULL OR t.id=?2) ORDER BY h.seq",
        )?;
        let events = stmt.query_map(params![f.project, f.id], |r| {
            Ok(json!({
                "id": r.get::<_,i64>(0)?,
                "project": r.get::<_,String>(1)?,
                "time": r.get::<_,i64>(2)?,
                "action": r.get::<_,String>(3)?,
                "agent": r.get::<_,Option<String>>(4)?,
                "previous_status": r.get::<_,Option<String>>(5)?,
                "status": r.get::<_,String>(6)?,
                "version": r.get::<_,Option<String>>(7)?,
            }))
        })?;
        Ok(Json(events.collect::<rusqlite::Result<_>>()?))
    })
    .await
}

type Id = Result<Path<i64>, PathRejection>;
type Body<T> = Result<Json<T>, JsonRejection>;
fn task_id(id: Id) -> ApiResult<i64> {
    Ok(id.map_err(|_| invalid("expected integer task ID"))?.0)
}

async fn priority(State(db): State<Db>, id: Id, body: Body<Priority>) -> ApiResult<Json<Task>> {
    let id = task_id(id)?;
    let Json(input) = body.map_err(|_| invalid("expected integer priority"))?;
    if let Some(a) = &input.agent {
        validate(a)?;
    }
    db.write(move |c| {
        if read_task(c, id)?.status != "queued" {
            return Err(conflict("task is not queued"));
        }
        c.execute(
            "UPDATE tasks SET priority=?1 WHERE id=?2",
            params![input.priority, id],
        )?;
        record(c, id, "priority", input.agent.as_deref()).map(Json)
    })
    .await
}

fn setting(row: &Row<'_>) -> rusqlite::Result<Value> {
    let project: String = row.get("project")?;
    Ok(
        json!({"project":Some(project).filter(|p|!p.is_empty()),"paused":row.get::<_,bool>("paused")?,"limit":row.get::<_,u32>("capacity")?}),
    )
}

async fn settings(State(db): State<Db>) -> ApiResult<Json<Vec<Value>>> {
    db.run(|c| {
        let mut stmt = c.prepare("SELECT * FROM settings ORDER BY project")?;
        Ok(Json(
            stmt.query_map([], setting)?
                .collect::<rusqlite::Result<_>>()?,
        ))
    })
    .await
}

async fn pause(State(db): State<Db>, body: Body<Project>) -> ApiResult<Json<Value>> {
    set_pause(db, body, true).await
}
async fn resume(State(db): State<Db>, body: Body<Project>) -> ApiResult<Json<Value>> {
    set_pause(db, body, false).await
}
async fn set_pause(db: Db, body: Body<Project>, paused: bool) -> ApiResult<Json<Value>> {
    let Json(input) = body.map_err(|_| invalid("expected string project"))?;
    validate(&input.project)?;
    if let Some(a) = &input.agent {
        validate(a)?;
    }
    db.write(move |c| {
        Ok(Json(c.query_one(
            "INSERT INTO settings(project,paused) VALUES(?1,?2)
        ON CONFLICT(project) DO UPDATE SET paused=excluded.paused RETURNING *",
            params![input.project, paused],
            setting,
        )?))
    })
    .await
}

async fn limit(State(db): State<Db>, body: Body<Limit>) -> ApiResult<Json<Value>> {
    let Json(input) =
        body.map_err(|_| invalid("expected nonnegative limit and optional project"))?;
    if let Some(p) = &input.project {
        validate(p)?;
    }
    if let Some(a) = &input.agent {
        validate(a)?;
    }
    // Empty project is reserved for the global limit. Project names cannot be blank.
    db.write(move |c| {
        Ok(Json(c.query_one(
            "INSERT INTO settings(project,capacity) VALUES(?1,?2)
        ON CONFLICT(project) DO UPDATE SET capacity=excluded.capacity RETURNING *",
            params![input.project.unwrap_or_default(), input.limit],
            setting,
        )?))
    })
    .await
}

async fn next(State(db): State<Db>, body: Body<Claim>) -> ApiResult<Json<Option<Task>>> {
    claim(db, body, false).await
}
async fn review_next(State(db): State<Db>, body: Body<Claim>) -> ApiResult<Json<Option<Task>>> {
    claim(db, body, true).await
}

async fn claim(db: Db, body: Body<Claim>, review: bool) -> ApiResult<Json<Option<Task>>> {
    let Json(input) = body.map_err(|_| {
        invalid("expected JSON with string project and string agent or any=true and agent")
    })?;
    if input.project.is_some() == input.any {
        return Err(invalid("specify project or any=true"));
    }
    if let Some(p) = &input.project {
        validate(p)?;
    }
    validate(&input.agent)?;
    let ttl = input.ttl.unwrap_or(3600);
    if !(1..=86400).contains(&ttl) {
        return Err(invalid("ttl must be 1..86400 seconds"));
    }
    db.write(move |c| {
        // Pending reviews hold paths, but consume a slot only after review-next.
        let id: Option<i64> = c
            .query_row(
                "SELECT q.id FROM queue_tasks q
            WHERE (?1 IS NULL OR q.project=?1) AND q.phase=?2
            AND q.coordinator IS NOT ?3
            AND NOT EXISTS (
                SELECT 1 FROM settings s WHERE s.project IN ('',q.project)
                AND (s.paused OR (s.capacity>0 AND s.capacity<=(
                    SELECT count(*) FROM queue_tasks a WHERE a.phase IN ('running','reviewing')
                    AND (s.project='' OR a.project=s.project)
                )))
            )
            AND NOT EXISTS (
                SELECT 1 FROM history h WHERE h.task_id=q.id AND h.agent=?3
                AND h.action=CASE WHEN ?2='review' THEN 'next' ELSE 'review-next' END
            )
            AND NOT EXISTS (
                SELECT 1 FROM dependencies d JOIN queue_tasks t ON t.id=d.depends_on
                WHERE d.task_id=q.id AND t.status<>'done'
            )
            AND NOT EXISTS (
                SELECT 1 FROM paths p
                JOIN queue_tasks r ON r.project=q.project AND r.status='running' AND r.id<>q.id
                JOIN paths held ON held.task_id=r.id
                WHERE p.task_id=q.id AND (
                    p.path='.' OR held.path='.'
                    OR instr(p.path || '/', held.path || '/')=1
                    OR instr(held.path || '/', p.path || '/')=1
                )
            )
            ORDER BY q.priority DESC,q.id LIMIT 1",
                params![
                    input.project,
                    if review { "review" } else { "queued" },
                    input.agent
                ],
                |r| r.get(0),
            )
            .optional()?;
        let Some(id) = id else {
            return Ok(Json(None));
        };
        if review {
            c.execute(
                "UPDATE reviews SET reviewer=?1 WHERE task_id=?2",
                params![input.agent, id],
            )?;
        } else {
            c.execute(
                "UPDATE tasks SET status='running',agent=?1 WHERE id=?2",
                params![input.agent, id],
            )?;
        }
        let token: String = c.query_one(
            "INSERT INTO leases(task_id,token,expires_at,ttl)
            VALUES(?1,lower(hex(randomblob(24))),unixepoch()+?2,?2) RETURNING token",
            params![id, ttl],
            |r| r.get(0),
        )?;
        let mut task = record(
            c,
            id,
            if review { "review-next" } else { "next" },
            Some(&input.agent),
        )?;
        task.lease = Some(token);
        Ok(Json(Some(task)))
    })
    .await
}

fn return_work(c: &Connection, t: &Task) -> ApiResult<()> {
    match t.status.as_str() {
        "reviewing" => {
            c.execute("UPDATE reviews SET reviewer=NULL WHERE task_id=?1", [t.id])?;
        }
        "running" => {
            c.execute(
                "UPDATE tasks SET status='queued',agent=NULL WHERE id=?1",
                [t.id],
            )?;
        }
        _ => return Err(conflict("task has no active assignment")),
    }
    Ok(())
}

async fn reclaim(State(db): State<Db>, id: Id, body: Body<Reclaim>) -> ApiResult<Json<Task>> {
    let id = task_id(id)?;
    let Json(input) = body.map_err(|_| invalid("expected string agent and integer expires_at"))?;
    validate(&input.agent)?;
    db.write(move |c| {
        let t = read_task(c, id)?;
        if !t.expired || t.expires_at != Some(input.expires_at) {
            return Err(conflict("expired lease not found or changed"));
        }
        return_work(c, &t)?;
        c.execute("DELETE FROM leases WHERE task_id=?1", [id])?;
        record(c, id, "reclaim", Some(&input.agent)).map(Json)
    })
    .await
}

async fn done(State(db): State<Db>, id: Id, body: Body<Owner>) -> ApiResult<Json<Task>> {
    transition(db, id, body, "done").await
}
async fn release(State(db): State<Db>, id: Id, body: Body<Owner>) -> ApiResult<Json<Task>> {
    transition(db, id, body, "release").await
}
async fn heartbeat(State(db): State<Db>, id: Id, body: Body<Owner>) -> ApiResult<Json<Task>> {
    transition(db, id, body, "heartbeat").await
}
async fn submit(State(db): State<Db>, id: Id, body: Body<Owner>) -> ApiResult<Json<Task>> {
    transition(db, id, body, "submit").await
}
async fn approve(State(db): State<Db>, id: Id, body: Body<Owner>) -> ApiResult<Json<Task>> {
    transition(db, id, body, "approve").await
}
async fn rework(State(db): State<Db>, id: Id, body: Body<Owner>) -> ApiResult<Json<Task>> {
    transition(db, id, body, "rework").await
}

async fn transition(
    db: Db,
    id: Id,
    body: Body<Owner>,
    action: &'static str,
) -> ApiResult<Json<Task>> {
    let id = task_id(id)?;
    let Json(owner) = body.map_err(|_| invalid("expected JSON with string agent and lease"))?;
    validate(&owner.agent)?;
    if matches!(action, "submit" | "approve" | "rework") != owner.version.is_some() {
        return Err(invalid(
            "version required only for submit, approve and rework",
        ));
    }
    if let Some(v) = &owner.version {
        validate(v)?;
    }
    db.write(move |c| apply_transition(c, id, owner, action).map(Json))
        .await
}

fn apply_transition(c: &Connection, id: i64, owner: Owner, action: &str) -> ApiResult<Task> {
    let t = read_task(c, id)?;
    let assigned = match t.status.as_str() {
        "running" => t.agent.as_ref(),
        "reviewing" => t.reviewer.as_ref(),
        _ => None,
    };
    if assigned != Some(&owner.agent) {
        return Err(conflict("task is not running under this agent"));
    }
    // Only pre-upgrade running tasks have no lease. Returning one ends that exception.
    let token: Option<String> = c
        .query_row("SELECT token FROM leases WHERE task_id=?1", [id], |r| {
            r.get(0)
        })
        .optional()?;
    if token != owner.lease || t.expired {
        return Err(conflict("missing, stale or expired lease"));
    }
    match action {
        "heartbeat" if token.is_some() => {
            c.execute(
                "UPDATE leases SET expires_at=unixepoch()+ttl WHERE task_id=?1",
                [id],
            )?;
        }
        "release" => return_work(c, &t)?,
        "done" if !t.review => {
            c.execute("UPDATE tasks SET status='done' WHERE id=?1", [id])?;
        }
        "submit" if t.review && t.status == "running" => {
            let seen:bool=c.query_row("SELECT EXISTS(SELECT 1 FROM history WHERE task_id=?1 AND action='submit' AND version=?2)",
                    params![id,owner.version],|r|r.get(0))?;
            if seen {
                return Err(conflict("submit a new version after rework"));
            }
            c.execute(
                "UPDATE reviews SET submitted=1,version=?1 WHERE task_id=?2",
                params![owner.version, id],
            )?;
        }
        "approve" | "rework" if t.status == "reviewing" && t.version == owner.version => {
            if action == "approve" {
                c.execute("UPDATE tasks SET status='done' WHERE id=?1", [id])?;
            } else {
                c.execute(
                    "UPDATE reviews SET submitted=0,reviewer=NULL,version=NULL WHERE task_id=?1",
                    [id],
                )?;
                c.execute(
                    "UPDATE tasks SET status='queued',agent=NULL WHERE id=?1",
                    [id],
                )?;
            }
        }
        _ => return Err(conflict("invalid action for this assignment or version")),
    }
    if action != "heartbeat" {
        c.execute("DELETE FROM leases WHERE task_id=?1", [id])?;
    }
    record(c, id, action, Some(&owner.agent))
}
