use super::{Claim, Error, Failure, NewTask, Owner, Task};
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
use rusqlite::{Connection, OptionalExtension, Row, params};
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
        CREATE INDEX IF NOT EXISTS queue ON tasks(project,priority DESC,id) WHERE status='queued';
    ",
    )?;
    let app = Router::new()
        .route("/tasks", post(add).get(list))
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

impl Db {
    async fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> ApiResult<T> {
        let db = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let conn = db.lock().map_err(internal)?;
            f(&conn).map_err(internal)
        })
        .await
        .map_err(internal)?
    }
}

fn task(row: &Row<'_>) -> rusqlite::Result<Task> {
    Ok(Task {
        id: row.get("id")?,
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

async fn add(
    State(db): State<Db>,
    body: Result<Json<NewTask>, JsonRejection>,
) -> ApiResult<(StatusCode, Json<Task>)> {
    let Json(input) = body.map_err(|_| {
        invalid("expected JSON with string project, string title and optional integer priority")
    })?;
    validate(&input.project)?;
    validate(&input.title)?;
    let created = db
        .run(move |conn| {
            conn.query_one(
                "INSERT INTO tasks(project,title,priority) VALUES (?1,?2,?3) RETURNING *",
                params![input.project, input.title, input.priority],
                task,
            )
        })
        .await?;
    Ok((StatusCode::CREATED, Json(created)))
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
        statement.query_map([filter.project], task)?.collect()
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
    db.run(move |conn| {
        conn.query_one(
            "UPDATE tasks SET status='running',agent=?1 WHERE id=(
            SELECT id FROM tasks WHERE project=?2 AND status='queued'
            ORDER BY priority DESC,id LIMIT 1
        ) RETURNING *",
            params![input.agent, input.project],
            task,
        )
        .optional()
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
    db.run(move |conn| {
        let updated = conn
            .query_one(
                "UPDATE tasks SET status=?1,agent=CASE WHEN ?1='done' THEN agent END
             WHERE id=?2 AND status='running' AND agent=?3 RETURNING *",
                params![status, id, owner.agent],
                task,
            )
            .optional()?;
        if let Some(updated) = updated {
            return Ok(Ok(Json(updated)));
        }
        let exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM tasks WHERE id=?1)",
            [id],
            |row| row.get(0),
        )?;
        Ok(Err(if exists {
            ApiError(StatusCode::CONFLICT, "task is not running under this agent")
        } else {
            ApiError(StatusCode::NOT_FOUND, "task not found")
        }))
    })
    .await?
}
