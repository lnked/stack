use super::{Claim, Dependency, Error, Failure, NewTask, Owner, Task};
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
        CREATE INDEX IF NOT EXISTS running ON tasks(project) WHERE status='running';
        CREATE INDEX IF NOT EXISTS queue ON tasks(project,priority DESC,id) WHERE status='queued';
    ",
    )?;
    let app = Router::new()
        .route("/tasks", post(add).get(list))
        .route("/tasks/{id}/dependencies", post(depend))
        .route("/next", post(next))
        .route("/tasks/{id}/done", post(done))
        .route("/tasks/{id}/release", post(release))
        .fallback(|| async { ApiError(StatusCode::NOT_FOUND, "unknown route") })
        .method_not_allowed_fallback(|| async {
            ApiError(StatusCode::METHOD_NOT_ALLOWED, "method not allowed")
        })
        .with_state(Db(Arc::new(Mutex::new(db))));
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
        status: row.get("status")?,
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
        "SELECT EXISTS(SELECT 1 FROM tasks WHERE id=?1)",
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
    conn.query_one("SELECT * FROM tasks WHERE id=?1", [id], |row| {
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
            read_task(tx, id)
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
        read_task(tx, id).map(Json)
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
            "SELECT * FROM tasks WHERE ?1 IS NULL OR project=?1 ORDER BY priority DESC,id",
        )?;
        Ok(statement
            .query_map([filter.project], |row| task(conn, row))?
            .collect::<rusqlite::Result<_>>()?)
    })
    .await
    .map(Json)
}

async fn next(
    State(db): State<Db>,
    body: Result<Json<Claim>, JsonRejection>,
) -> ApiResult<Json<Option<Task>>> {
    let Json(input) =
        body.map_err(|_| invalid("expected JSON with string project and string agent"))?;
    validate(&input.project)?;
    validate(&input.agent)?;
    db.write(move |conn| {
        Ok(conn
            .query_one(
                "UPDATE tasks SET status='running',agent=?1 WHERE id=(
            SELECT q.id FROM tasks q WHERE q.project=?2 AND q.status='queued'
            AND NOT EXISTS (
                SELECT 1 FROM dependencies d JOIN tasks t ON t.id=d.depends_on
                WHERE d.task_id=q.id AND t.status<>'done'
            )
            AND NOT EXISTS (
                SELECT 1 FROM paths p
                JOIN tasks r ON r.project=q.project AND r.status='running'
                JOIN paths held ON held.task_id=r.id
                WHERE p.task_id=q.id AND (
                    p.path='.' OR held.path='.'
                    OR instr(p.path || '/', held.path || '/')=1
                    OR instr(held.path || '/', p.path || '/')=1
                )
            )
            ORDER BY q.priority DESC,q.id LIMIT 1
        ) RETURNING *",
                params![input.agent, input.project],
                |row| task(conn, row),
            )
            .optional()?)
    })
    .await
    .map(Json)
}

type Id = Result<Path<i64>, PathRejection>;
type Agent = Result<Json<Owner>, JsonRejection>;
async fn done(State(db): State<Db>, id: Id, body: Agent) -> ApiResult<Json<Task>> {
    transition(db, id, body, "done").await
}
async fn release(State(db): State<Db>, id: Id, body: Agent) -> ApiResult<Json<Task>> {
    transition(db, id, body, "queued").await
}
async fn transition(db: Db, id: Id, body: Agent, status: &'static str) -> ApiResult<Json<Task>> {
    let Path(id) = id.map_err(|_| invalid("expected integer task ID"))?;
    let Json(owner) = body.map_err(|_| invalid("expected JSON with string agent"))?;
    validate(&owner.agent)?;
    db.write(move |conn| {
        let updated = conn
            .query_one(
                "UPDATE tasks SET status=?1,agent=CASE WHEN ?1='done' THEN agent END
             WHERE id=?2 AND status='running' AND agent=?3 RETURNING *",
                params![status, id, owner.agent],
                |row| task(conn, row),
            )
            .optional()?;
        if let Some(updated) = updated {
            return Ok(Json(updated));
        }
        let exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM tasks WHERE id=?1)",
            [id],
            |row| row.get(0),
        )?;
        Err(if exists {
            ApiError(StatusCode::CONFLICT, "task is not running under this agent")
        } else {
            ApiError(StatusCode::NOT_FOUND, "task not found")
        })
    })
    .await
}
