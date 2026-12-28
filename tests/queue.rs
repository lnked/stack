use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader},
    net::TcpListener,
    path::Path,
    process::{Child, Command, Output, Stdio},
    sync::Barrier,
    thread,
};
const BIN: &str = env!("CARGO_BIN_EXE_stackq");

struct Server {
    child: Child,
    port: String,
}
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    fn start(dir: &Path) -> Self {
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
            .to_string();
        let child = Command::new(BIN)
            .args(["serve", "--port", &port, "--db"])
            .arg(dir.join("queue.db"))
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut server = Server { child, port };
        let mut line = String::new();
        BufReader::new(server.child.stderr.as_mut().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(
            line.trim(),
            format!("Listening on http://127.0.0.1:{}", server.port)
        );
        server
    }
    fn run(&self, args: &[&str]) -> Output {
        Command::new(BIN)
            .args(["--port", &self.port])
            .args(args)
            .output()
            .unwrap()
    }

    fn cli(&self, args: &[&str]) -> Value {
        let output = self.run(&[args, &["--json"]].concat());
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn text(&self, args: &[&str]) -> String {
        let output = self.run(args);
        assert!(output.status.success(), "{output:?}");
        assert!(output.stderr.is_empty());
        String::from_utf8(output.stdout).unwrap()
    }

    fn error(&self, args: &[&str]) -> String {
        json_error(self.run(&[args, &["--json"]].concat()))
    }
}

fn lease(t: &Value) -> &str {
    t["lease"].as_str().unwrap()
}

fn public(mut t: Value) -> Value {
    t.as_object_mut().unwrap().remove("lease");
    t
}

fn json_error(output: Output) -> String {
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty());
    let response: Value = serde_json::from_slice(&output.stderr).unwrap();
    response["error"].as_str().unwrap().to_owned()
}

#[test]
fn priority_ownership_and_restart() {
    let dir = tempfile::tempdir().unwrap();
    let s = Server::start(dir.path());
    let project = "A & Б";
    let low = s.cli(&["add", project, "low", "--priority", "-1"]);
    let first = s.cli(&["add", project, "first"]);
    let second = s.cli(&["add", project, "second"]);
    let other = s.cli(&["add", "B", "other", "--priority", "10"]);
    assert_eq!(s.cli(&["list", project]), json!([first, second, low]));
    assert_eq!(s.cli(&["list"]), json!([other, first, second, low]));
    let claim = s.cli(&["next", project, "--agent", "x"]);
    assert_eq!(claim["id"], first["id"]);
    assert_eq!(claim["status"], "running");
    assert_eq!(claim["agent"], "x");
    drop(s);
    let s = Server::start(dir.path());
    assert_eq!(s.cli(&["list", project])[0], public(claim.clone()));
    let id = first["id"].to_string();
    for action in ["done", "release"] {
        assert!(
            s.error(&[action, &id, "--agent", "y"])
                .contains("not running")
        );
    }
    assert_eq!(
        s.cli(&["release", &id, "--agent", "x", "--lease", lease(&claim)]),
        first
    );
    let second_claim = s.cli(&["next", project, "--agent", "y"]);
    assert_eq!(second_claim["id"], first["id"]);
    let done = s.cli(&["done", &id, "--agent", "y", "--lease", lease(&second_claim)]);
    assert_eq!(done["status"], "done");
    assert_eq!(done["agent"], "y");
    for action in ["done", "release"] {
        assert!(
            s.error(&[action, &id, "--agent", "y"])
                .contains("not running")
        );
    }
    assert_eq!(s.cli(&["list", project])[0], done);
    assert_eq!(
        s.cli(&["next", project, "--agent", "z"])["id"],
        second["id"]
    );
    assert_eq!(s.cli(&["next", project, "--agent", "z"])["id"], low["id"]);
    assert!(s.cli(&["next", project, "--agent", "z"]).is_null());
    assert_eq!(s.cli(&["list", "B"]), json!([other]));
}

#[test]
fn concurrent_claims_are_unique_and_isolated_by_project() {
    let dir = tempfile::tempdir().unwrap();
    let s = Server::start(dir.path());
    for project in ["A", "A", "A", "B"] {
        s.cli(&["add", project, "task"]);
    }
    let projects = ["A", "B", "A", "B", "A", "B", "A", "B"];
    let barrier = Barrier::new(projects.len());
    let mut winners = thread::scope(|scope| {
        let handles: Vec<_> = projects
            .into_iter()
            .enumerate()
            .map(|(i, project)| {
                let (s, barrier) = (&s, &barrier);
                scope.spawn(move || {
                    let agent = i.to_string();
                    barrier.wait();
                    let result = s.cli(&["next", project, "--agent", &agent]);
                    if !result.is_null() {
                        assert_eq!(result["project"], project);
                        assert_eq!(result["agent"], agent);
                        assert_eq!(result["status"], "running");
                    }
                    result
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .filter(|task| !task.is_null())
            .collect::<Vec<_>>()
    });
    winners.sort_by_key(|task| task["id"].as_i64().unwrap());
    assert_eq!(winners.len(), 4);
    assert_eq!(
        s.cli(&["list"]),
        json!(winners.into_iter().map(public).collect::<Vec<_>>())
    );
}

#[tokio::test]
async fn invalid_requests_leave_the_queue_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let s = Server::start(dir.path());
    s.cli(&["add", "A", "title"]);
    let before = s.cli(&["list"]);
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    for (path, body, status, expected) in [
        (
            "tasks",
            json!({"project":"A","title":"x","paths":["../out"]}),
            400,
            "escapes",
        ),
        (
            "tasks",
            json!({"project":"A","title":"x","depends_on":[1,99]}),
            404,
            "dependency not found",
        ),
        (
            "tasks",
            json!({"project":"A","title":"x","depends_on":[2]}),
            409,
            "cycle",
        ),
        (
            "tasks/1/dependencies",
            json!({"depends_on":[1]}),
            400,
            "integer",
        ),
        (
            "tasks/1/dependencies",
            json!({"depends_on":1}),
            409,
            "cycle",
        ),
        (
            "tasks/99/dependencies",
            json!({"depends_on":1}),
            404,
            "task not found",
        ),
        ("tasks", json!({"project":"A","title":" "}), 400, "nonblank"),
        (
            "tasks",
            json!({"project":"A","title":"\u{1b}[2J"}),
            400,
            "nonblank",
        ),
        (
            "tasks",
            json!({"project":"A","title":"x","agent":"x"}),
            400,
            "integer priority",
        ),
        ("tasks", json!({"project":"","title":"ok"}), 400, "nonblank"),
        (
            "tasks",
            json!({"project":"A","title":"ok","priority":1.5}),
            400,
            "integer priority",
        ),
        ("remove", json!({}), 400, "expected"),
        ("remove", json!({"all":false}), 400, "all=true"),
        ("remove", json!({"all":true,"project":"A"}), 400, "expected"),
        ("remove", json!({"project":" "}), 400, "nonblank"),
        ("remove", json!({"id":99}), 404, "task not found"),
        ("next", json!({"project":"A","agent":""}), 400, "nonblank"),
        (
            "next",
            json!({"project":"A\u{202e}","agent":"x"}),
            400,
            "nonblank",
        ),
        ("tasks/1/release", json!({"agent":"x\ny"}), 400, "nonblank"),
        (
            "tasks/bad/done",
            json!({"agent":"x"}),
            400,
            "integer task ID",
        ),
        (
            "next",
            json!({"project":"A"}),
            400,
            "string project and string agent",
        ),
        ("tasks/1/release", json!({}), 400, "string agent"),
        (
            "tasks/100/release",
            json!({"agent":"x"}),
            404,
            "task not found",
        ),
        ("tasks/1/done", json!({"agent":"x"}), 409, "not running"),
    ] {
        let response = client
            .post(format!("http://127.0.0.1:{}/{path}", s.port))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), status);
        assert!(
            response.json::<Value>().await.unwrap()["error"]
                .as_str()
                .unwrap()
                .contains(expected)
        );
    }
    for (path, status, expected) in [
        ("tasks?project=%20", 400, "nonblank"),
        ("tasks?project=A&project=B", 400, "query parameter"),
        ("tasks?unknown=x", 400, "query parameter"),
        ("no-such-route", 404, "unknown route"),
        ("next", 405, "method not allowed"),
    ] {
        let response = client
            .get(format!("http://127.0.0.1:{}/{path}", s.port))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), status);
        assert!(
            response.json::<Value>().await.unwrap()["error"]
                .as_str()
                .unwrap()
                .contains(expected)
        );
    }
    assert_eq!(s.cli(&["list"]), before);
}

#[test]
fn external_bind_is_rejected() {
    let output = Command::new(BIN)
        .args(["serve", "--host", "0.0.0.0"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn failed_commit_rolls_back_every_mutation() {
    let dir = tempfile::tempdir().unwrap();
    let s = Server::start(dir.path());
    // Fail at commit, after SQLite has already produced the RETURNING row.
    let db = rusqlite::Connection::open(dir.path().join("queue.db")).unwrap();
    db.execute_batch(
        "
        CREATE TABLE commit_guard (
            task_id INTEGER REFERENCES tasks(id) DEFERRABLE INITIALLY DEFERRED
        );
        CREATE TRIGGER fail_commit AFTER INSERT ON tasks BEGIN
            INSERT INTO commit_guard VALUES (-1);
        END;
    ",
    )
    .unwrap();
    assert_eq!(s.error(&["add", "A", "title"]), "database error");
    assert_eq!(s.cli(&["list"]), json!([]));

    db.execute_batch("DROP TRIGGER fail_commit;").unwrap();
    s.cli(&["add", "A", "running"]);
    let t = s.cli(&["next", "A", "--agent", "x"]);
    s.cli(&["add", "A", "queued"]);
    let before = s.cli(&["list"]);
    db.execute_batch(
        "
        CREATE TRIGGER fail_commit AFTER UPDATE ON tasks BEGIN
            INSERT INTO commit_guard VALUES (-1);
        END;
    ",
    )
    .unwrap();
    let events = s.cli(&["history"]);
    for args in [
        vec!["next", "A", "--agent", "y"],
        vec!["done", "1", "--agent", "x", "--lease", lease(&t)],
        vec!["release", "1", "--agent", "x", "--lease", lease(&t)],
    ] {
        assert_eq!(s.error(&args), "database error");
        assert_eq!(s.cli(&["history"]), events);
        assert_eq!(s.cli(&["list"]), before);
    }
}

#[test]
fn text_and_json_output_represent_the_same_tasks() {
    let dir = tempfile::tempdir().unwrap();
    let s = Server::start(dir.path());
    assert_eq!(s.text(&["list"]), "No tasks.\n");
    assert_eq!(s.text(&["next", "A", "--agent", "dev"]), "No tasks.\n");
    let added = s.text(&["add", "A", "проверить CLI", "--priority", "5"]);
    assert_eq!(s.text(&["list", "A"]), added);
    let rows: Vec<Vec<_>> = added
        .lines()
        .map(|line| line.split_whitespace().collect())
        .collect();
    assert_eq!(
        rows,
        [
            vec!["ID", "PROJECT", "PRIORITY", "STATUS", "AGENT", "TITLE"],
            vec!["1", "A", "5", "queued", "-", "проверить", "CLI"],
        ]
    );
    assert_eq!(
        s.cli(&["list"]),
        json!([{
            "id":1,"project":"A","title":"проверить CLI","priority":5,"status":"queued","agent":null
        }])
    );
    let running = s.text(&["next", "A", "--agent", "dev"]);
    assert_eq!(
        running
            .lines()
            .nth(1)
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>(),
        ["1", "A", "5", "running", "dev", "проверить", "CLI"]
    );
    let failure = s.run(&["done", "1", "--agent", "other"]);
    assert_eq!(failure.status.code(), Some(1));
    assert!(failure.stdout.is_empty());
    assert_eq!(
        String::from_utf8(failure.stderr).unwrap().trim(),
        "stackq: task is not running under this agent"
    );
}

#[test]
fn unavailable_database_busy_port_and_disconnected_client() {
    let dir = tempfile::tempdir().unwrap();
    let s = Server::start(dir.path());
    let unused = dir.path().join("unused.db");
    let busy = s.run(&["serve", "--db", unused.to_str().unwrap(), "--json"]);
    assert!(!json_error(busy).is_empty());
    assert!(!unused.exists());
    let port = s.port.clone();
    drop(s);
    let bad_db = Command::new(BIN)
        .args(["--port", &port, "--json", "serve", "--db"])
        .arg(dir.path())
        .output()
        .unwrap();
    assert!(json_error(bad_db).contains("unable to open database file"));
    let disconnected = Command::new(BIN)
        .args(["list", "--port", &port, "--json"])
        .output()
        .unwrap();
    assert!(json_error(disconnected).contains(&format!("127.0.0.1:{port}")));
}

#[test]
fn dependencies_survive_restart_and_require_all_tasks_done() {
    let dir = tempfile::tempdir().unwrap();
    let s = Server::start(dir.path());
    s.cli(&["add", "B", "base"]);
    s.cli(&["add", "A", "middle", "--depends-on", "1"]);
    s.cli(&["add", "A", "last", "--priority", "5"]);
    for _ in 0..2 {
        assert_eq!(s.cli(&["depend", "3", "2"])["depends_on"], json!([2]));
    }
    assert!(s.error(&["depend", "1", "3"]).contains("cycle"));
    s.cli(&["add", "A", "free"]);
    let last = s.cli(&[
        "add",
        "A",
        "both",
        "--depends-on",
        "4",
        "--depends-on",
        "2",
        "--priority",
        "9",
    ]);
    assert_eq!(last["depends_on"], json!([2, 4]));
    drop(s);
    let s = Server::start(dir.path());
    let next = || s.cli(&["next", "A", "--agent", "a"]);
    let four = next();
    assert_eq!(four["id"], 4);
    assert!(next().is_null());
    let one = s.cli(&["next", "B", "--agent", "b"]);
    assert_eq!(one["id"], 1);
    assert!(s.error(&["depend", "1", "4"]).contains("not queued"));
    assert!(next().is_null());
    s.cli(&["release", "1", "--agent", "b", "--lease", lease(&one)]);
    assert!(next().is_null());
    let one = s.cli(&["next", "B", "--agent", "b"]);
    s.cli(&["done", "1", "--agent", "b", "--lease", lease(&one)]);
    assert!(s.error(&["depend", "1", "4"]).contains("not queued"));
    let two = next();
    assert_eq!(two["id"], 2);
    s.cli(&["done", "2", "--agent", "a", "--lease", lease(&two)]);
    assert_eq!(next()["id"], 3);
    assert!(next().is_null());
    s.cli(&["done", "4", "--agent", "a", "--lease", lease(&four)]);
    assert_eq!(next()["id"], 5);
}

#[test]
fn reservations_follow_ownership_across_restarts() {
    let dir = tempfile::tempdir().unwrap();
    let s = Server::start(dir.path());
    for path in ["", "/tmp", "a/../../b", "a\nb"] {
        s.error(&["add", "A", "bad", "--path", path]);
    }
    let task = s.cli(&[
        "add",
        "A",
        "first",
        "--path",
        "./src//x/../lib/",
        "--path",
        "src/lib",
        "--path",
        "docs",
    ]);
    assert_eq!(task["paths"], json!(["docs", "src/lib"]));
    let one = s.cli(&["next", "A", "--agent", "a"]);
    assert_eq!(one["id"], 1);
    drop(s);
    let s = Server::start(dir.path());
    let next = || s.cli(&["next", "A", "--agent", "b"]);
    for path in ["src", "docs/file", "src/lib", ".", "src/library"] {
        s.cli(&["add", "A", "other", "--path", path, "--priority", "1"]);
    }
    s.cli(&["add", "B", "other", "--path", "src"]);
    assert_eq!(s.cli(&["next", "B", "--agent", "b"])["id"], 7);
    let six = next();
    assert_eq!(six["id"], 6);
    s.cli(&["done", "6", "--agent", "b", "--lease", lease(&six)]);
    for action in ["release", "done"] {
        s.error(&[action, "1", "--agent", "b"]);
        assert!(next().is_null());
    }
    assert_eq!(
        s.cli(&["release", "1", "--agent", "a", "--lease", lease(&one)]),
        task
    );
    let two = next();
    assert_eq!(two["id"], 2);
    let three = next();
    assert_eq!(three["id"], 3);
    assert!(next().is_null());
    s.cli(&["done", "2", "--agent", "b", "--lease", lease(&two)]);
    let four = next();
    assert_eq!(four["id"], 4);
    s.cli(&["done", "3", "--agent", "b", "--lease", lease(&three)]);
    s.cli(&["done", "4", "--agent", "b", "--lease", lease(&four)]);
    let five = next();
    assert_eq!(five["id"], 5);
    assert!(next().is_null());
    s.cli(&["done", "5", "--agent", "b", "--lease", lease(&five)]);
    assert_eq!(next()["id"], 1);
}

#[test]
fn concurrent_servers_cannot_double_book_paths_or_create_cycles() {
    let dir = tempfile::tempdir().unwrap();
    let a = Server::start(dir.path());
    let b = Server::start(dir.path());
    let race = |first: &[&str], second: &[&str]| {
        let barrier = Barrier::new(2);
        thread::scope(|scope| {
            let other = scope.spawn(|| {
                barrier.wait();
                a.run(first)
            });
            barrier.wait();
            let result = b.run(second);
            [other.join().unwrap(), result]
        })
    };
    for path in ["src", "src/main.rs"] {
        a.cli(&["add", "A", "task", "--path", path]);
    }
    let claims = race(
        &["--json", "next", "A", "--agent", "a"],
        &["--json", "next", "A", "--agent", "b"],
    );
    let mut ids = Vec::new();
    for claim in claims {
        assert!(claim.status.success());
        let task: Value = serde_json::from_slice(&claim.stdout).unwrap();
        if !task.is_null() {
            ids.push(task["id"].clone());
        }
    }
    assert_eq!(ids, [json!(1)]);
    a.cli(&["add", "B", "one"]);
    a.cli(&["add", "B", "two"]);
    let results = race(
        &["--json", "depend", "3", "4"],
        &["--json", "depend", "4", "3"],
    );
    assert_eq!(results.iter().filter(|r| r.status.success()).count(), 1);
    assert_eq!(
        json_error(results.into_iter().find(|r| !r.status.success()).unwrap()),
        "dependency cycle"
    );
}

#[test]
fn leases_expire_without_silently_releasing_work() {
    let dir = tempfile::tempdir().unwrap();
    let s = Server::start(dir.path());
    s.cli(&["add", "A", "private title", "--path", "src"]);
    s.error(&["next", "A", "--agent", "x", "--ttl", "0"]);
    let first = s.cli(&["next", "A", "--agent", "x", "--ttl", "600"]);
    let db = rusqlite::Connection::open(dir.path().join("queue.db")).unwrap();
    db.execute("UPDATE leases SET expires_at=unixepoch()+20", [])
        .unwrap();
    let renewed = s.cli(&["heartbeat", "1", "--agent", "x", "--lease", lease(&first)]);
    assert!(renewed["expires_at"].as_i64() >= first["expires_at"].as_i64());
    assert!(renewed.get("lease").is_none());
    s.error(&[
        "reclaim",
        "1",
        "--agent",
        "ops",
        "--expires-at",
        &renewed["expires_at"].to_string(),
    ]);
    db.execute("UPDATE leases SET expires_at=1", []).unwrap();
    assert_eq!(s.cli(&["list"])[0]["expired"], true);
    assert!(s.error(&["remove", "1"]).contains("assigned"));
    s.cli(&["add", "A", "blocked", "--path", "src/sub"]);
    assert!(s.cli(&["next", "--any", "--agent", "x"]).is_null());
    for op in ["heartbeat", "done", "release"] {
        s.error(&[op, "1", "--agent", "x", "--lease", lease(&first)]);
    }
    s.error(&["reclaim", "1", "--agent", "ops", "--expires-at", "2"]);
    let recover = ["reclaim", "1", "--agent", "ops", "--expires-at", "1"];
    assert_eq!(s.cli(&recover)["status"], "queued");
    let second = s.cli(&["next", "A", "--agent", "x"]);
    assert_ne!(lease(&first), lease(&second));
    s.error(&recover);
    for op in ["heartbeat", "done", "release"] {
        s.error(&[op, "1", "--agent", "x", "--lease", lease(&first)]);
        s.error(&[op, "1", "--agent", "x"]);
    }
    s.cli(&["done", "1", "--agent", "x", "--lease", lease(&second)]);
    let events = s.cli(&["history", "A", "--id", "1"]);
    assert_eq!(events.as_array().unwrap().len(), 6);
    assert_eq!(events[3]["action"], "reclaim");
    assert_eq!(events[3]["previous_status"], "running");
    assert_eq!(events[3]["status"], "queued");
    assert_eq!(events[3]["agent"], "ops");
    assert!(events[3]["time"].as_i64().unwrap() > 0);
    for secret in [lease(&first), lease(&second), "private title"] {
        assert!(!events.to_string().contains(secret));
    }
    assert_eq!(s.cli(&["history", "B"]), json!([]));
}

#[test]
fn legacy_running_assignment_can_finish_or_return_once() {
    let dir = tempfile::tempdir().unwrap();
    let db = rusqlite::Connection::open(dir.path().join("queue.db")).unwrap();
    db.execute_batch("CREATE TABLE tasks (id INTEGER PRIMARY KEY,project TEXT,title TEXT,priority INTEGER,status TEXT,agent TEXT);
        INSERT INTO tasks VALUES(1,'A','old',0,'running','x'),(2,'A','other',0,'running','y');").unwrap();
    let s = Server::start(dir.path());
    assert_eq!(s.cli(&["done", "1", "--agent", "x"])["status"], "done");
    s.cli(&["release", "2", "--agent", "y"]);
    let claimed = s.cli(&["next", "A", "--agent", "y"]);
    s.error(&["done", "2", "--agent", "y"]);
    s.cli(&["done", "2", "--agent", "y", "--lease", lease(&claimed)]);
}

#[test]
fn scheduling_settings_are_durable_and_atomic_across_servers() {
    let dir = tempfile::tempdir().unwrap();
    let a = Server::start(dir.path());
    for project in ["A", "B", "A", "C"] {
        a.cli(&["add", project, "task"]);
    }
    a.cli(&["priority", "3", "10"]);
    a.cli(&["pause", "B"]);
    a.cli(&["limit", "1", "--project", "A"]);
    a.cli(&["limit", "2"]);
    drop(a);
    let a = Server::start(dir.path());
    let b = Server::start(dir.path());
    assert_eq!(a.cli(&["settings"])[2]["paused"], true);
    let next = ["next", "--any", "--agent", "worker"];
    let t = a.cli(&next);
    assert_eq!(t["id"], 3);
    b.error(&["priority", "3", "-1"]);
    assert!(b.cli(&["next", "A", "--agent", "z"]).is_null());
    assert!(b.cli(&["next", "B", "--agent", "z"]).is_null());
    b.cli(&["resume", "B"]);
    let barrier = Barrier::new(2);
    let results = thread::scope(|scope| {
        let other = scope.spawn(|| {
            barrier.wait();
            a.cli(&next)
        });
        barrier.wait();
        let second = b.cli(&next);
        [other.join().unwrap(), second]
    });
    let winners: Vec<_> = results.iter().filter(|v| !v.is_null()).collect();
    assert_eq!(winners.len(), 1);
    assert_eq!(winners[0]["id"], 2);
    a.cli(&["limit", "0"]);
    assert_eq!(a.cli(&next)["id"], 4);
    a.cli(&["limit", "0", "--project", "A"]);
    assert_eq!(a.cli(&next)["id"], 1);
}

#[test]
fn review_is_independent_versioned_and_required_before_unlocking() {
    let dir = tempfile::tempdir().unwrap();
    let s = Server::start(dir.path());
    s.error(&["add", "A", "task", "--review"]);
    s.cli(&[
        "add",
        "A",
        "task",
        "--review",
        "--coordinator",
        "c",
        "--path",
        "src",
    ]);
    s.cli(&["add", "A", "dep", "--depends-on", "1"]);
    s.cli(&["limit", "1"]);
    let next = |agent| s.cli(&["next", "A", "--agent", agent]);
    assert!(next("c").is_null());
    let first = next("x");
    s.cli(&["add", "A", "overlap", "--path", "src/lib"]);
    s.error(&["done", "1", "--agent", "x", "--lease", lease(&first)]);
    let submit = |t: &Value, v: &str| {
        s.cli(&[
            "submit",
            "1",
            "--agent",
            "x",
            "--lease",
            lease(t),
            "--version",
            v,
        ])
    };
    assert_eq!(submit(&first, "v1")["status"], "review");
    assert!(s.error(&["clear", "A"]).contains("pending reviews"));
    assert!(next("y").is_null());
    let review = |agent| s.cli(&["review-next", "--any", "--agent", agent]);
    for name in ["x", "c"] {
        assert!(review(name).is_null());
    }
    let r = review("r");
    assert_eq!(r["version"], "v1");
    assert_eq!(r["reviewer"], "r");
    assert_eq!(r["status"], "reviewing");
    assert!(s.error(&["clear", "--all"]).contains("assigned"));
    assert!(review("other").is_null());
    s.error(&[
        "approve",
        "1",
        "--agent",
        "r",
        "--lease",
        lease(&r),
        "--version",
        "v2",
    ]);
    s.cli(&[
        "rework",
        "1",
        "--agent",
        "r",
        "--lease",
        lease(&r),
        "--version",
        "v1",
    ]);
    s.cli(&["pause", "A"]);
    assert!(next("x").is_null());
    s.cli(&["resume", "A"]);
    let second = next("x");
    s.error(&[
        "submit",
        "1",
        "--agent",
        "x",
        "--lease",
        lease(&second),
        "--version",
        "v1",
    ]);
    submit(&second, "v2");
    let r2 = review("r");
    s.cli(&["release", "1", "--agent", "r", "--lease", lease(&r2)]);
    let r3 = review("r");
    s.error(&[
        "approve",
        "1",
        "--agent",
        "r",
        "--lease",
        lease(&r2),
        "--version",
        "v2",
    ]);
    let done = s.cli(&[
        "approve",
        "1",
        "--agent",
        "r",
        "--lease",
        lease(&r3),
        "--version",
        "v2",
    ]);
    assert_eq!(done["status"], "done");
    assert_eq!(done["agent"], "x");
    assert_eq!(done["version"], "v2");
    assert_eq!(next("y")["id"], 2);
    let events = s.cli(&["history", "--id", "1"]);
    assert_eq!(events[4]["version"], "v1");
    assert_eq!(events[4]["action"], "rework");
}

#[test]
fn failed_history_insert_rolls_back_assignment() {
    let dir = tempfile::tempdir().unwrap();
    let s = Server::start(dir.path());
    s.cli(&["add", "A", "task"]);
    let db = rusqlite::Connection::open(dir.path().join("queue.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER reject_event BEFORE INSERT ON history BEGIN SELECT RAISE(ABORT,'no'); END;",
    )
    .unwrap();
    assert_eq!(s.error(&["next", "A", "--agent", "x"]), "database error");
    assert_eq!(s.cli(&["list"])[0]["status"], "queued");
    db.execute_batch("DROP TRIGGER reject_event").unwrap();
    assert_eq!(s.cli(&["next", "A", "--agent", "x"])["status"], "running");
}

#[test]
fn remove_and_clear_preserve_history_settings_and_ids() {
    let dir = tempfile::tempdir().unwrap();
    let s = Server::start(dir.path());
    s.cli(&["add", "A", "first"]);
    let claim = s.cli(&["next", "A", "--agent", "x"]);
    s.cli(&["done", "1", "--agent", "x", "--lease", lease(&claim)]);
    s.cli(&[
        "add",
        "A",
        "second",
        "--depends-on",
        "1",
        "--path",
        "src",
        "--review",
        "--coordinator",
        "lead",
    ]);
    let other = s.cli(&["add", "B", "other"]);
    s.cli(&["pause", "A"]);
    s.cli(&["limit", "3"]);
    let settings = s.cli(&["settings"]);
    for args in [vec!["clear"], vec!["clear", "A", "--all"], vec!["remove"]] {
        assert_eq!(s.run(&args).status.code(), Some(2));
    }
    assert_eq!(s.cli(&["clear", "A"]), json!({"removed":2}));
    assert_eq!(s.text(&["clear", "A"]), "Removed tasks: 0\n");
    assert_eq!(s.cli(&["list"]), json!([other]));
    let events = s.cli(&["history", "A", "--id", "1"]);
    assert_eq!(events[0]["action"], "add");
    assert_eq!(events[3]["action"], "remove");
    assert_eq!(events[3]["previous_status"], "done");
    assert_eq!(events[3]["status"], "removed");
    assert_eq!(s.text(&["remove", "3"]), "Removed tasks: 1\n");
    drop(s);
    let s = Server::start(dir.path());
    assert_eq!(s.cli(&["list"]), json!([]));
    assert_eq!(s.cli(&["settings"]), settings);
    assert_eq!(s.cli(&["history", "--id", "1"]), events);
    assert!(s.cli(&["next", "--any", "--agent", "x"]).is_null());
    assert!(s.error(&["remove", "3"]).contains("not found"));
    assert!(s.error(&["priority", "3", "1"]).contains("not found"));
    assert_eq!(s.cli(&["add", "B", "new"])["id"], 4);
    s.error(&["depend", "4", "3"]);
    s.error(&["depend", "3", "4"]);
    s.error(&["add", "B", "stale", "--depends-on", "3"]);
    s.cli(&["add", "C", "last", "--depends-on", "4"]);
    assert_eq!(s.cli(&["clear", "--all"]), json!({"removed":2}));
    assert_eq!(s.cli(&["list"]), json!([]));
    assert_eq!(s.cli(&["settings"]), settings);
}

#[test]
fn removal_is_atomic_on_conflicts_and_database_failure() {
    let dir = tempfile::tempdir().unwrap();
    let s = Server::start(dir.path());
    s.cli(&["add", "A", "root", "--path", "src"]);
    s.cli(&["add", "A", "sibling"]);
    s.cli(&["add", "B", "dependent", "--depends-on", "1"]);
    let before = s.cli(&["list"]);
    let events = s.cli(&["history"]);
    assert!(s.error(&["remove", "1"]).contains("depends"));
    assert!(s.error(&["clear", "A"]).contains("depends"));
    let db = rusqlite::Connection::open(dir.path().join("queue.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER reject_remove BEFORE INSERT ON removed_tasks
        BEGIN SELECT RAISE(ABORT,'no'); END;",
    )
    .unwrap();
    assert_eq!(s.error(&["clear", "--all"]), "database error");
    assert_eq!(s.cli(&["list"]), before);
    assert_eq!(s.cli(&["history"]), events);
    db.execute_batch("DROP TRIGGER reject_remove").unwrap();
    assert_eq!(s.cli(&["remove", "3"]), json!({"removed":1}));
    let t = s.cli(&["next", "A", "--agent", "x"]);
    let running = s.cli(&["list"]);
    for args in [["remove", "1"], ["clear", "A"], ["clear", "--all"]] {
        assert!(s.error(&args).contains("assigned"));
        assert_eq!(s.cli(&["list"]), running);
    }
    s.cli(&["release", "1", "--agent", "x", "--lease", lease(&t)]);
    assert_eq!(s.cli(&["clear", "A"]), json!({"removed":2}));
}
