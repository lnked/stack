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
    assert_eq!(s.cli(&["list", project])[0], claim);
    let id = first["id"].to_string();
    for action in ["done", "release"] {
        assert!(
            s.error(&[action, &id, "--agent", "y"])
                .contains("not running")
        );
    }
    assert_eq!(s.cli(&["release", &id, "--agent", "x"]), first);
    assert_eq!(s.cli(&["next", project, "--agent", "y"])["id"], first["id"]);
    let done = s.cli(&["done", &id, "--agent", "y"]);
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
    assert_eq!(s.cli(&["list"]), json!(winners));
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
    s.cli(&["next", "A", "--agent", "x"]);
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
    for args in [
        ["next", "A", "--agent", "y"],
        ["done", "1", "--agent", "x"],
        ["release", "1", "--agent", "x"],
    ] {
        assert_eq!(s.error(&args), "database error");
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
    assert_eq!(next()["id"], 4);
    assert!(next().is_null());
    assert_eq!(s.cli(&["next", "B", "--agent", "b"])["id"], 1);
    assert!(s.error(&["depend", "1", "4"]).contains("not queued"));
    assert!(next().is_null());
    s.cli(&["release", "1", "--agent", "b"]);
    assert!(next().is_null());
    s.cli(&["next", "B", "--agent", "b"]);
    s.cli(&["done", "1", "--agent", "b"]);
    assert!(s.error(&["depend", "1", "4"]).contains("not queued"));
    assert_eq!(next()["id"], 2);
    s.cli(&["done", "2", "--agent", "a"]);
    assert_eq!(next()["id"], 3);
    assert!(next().is_null());
    s.cli(&["done", "4", "--agent", "a"]);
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
    assert_eq!(s.cli(&["next", "A", "--agent", "a"])["id"], 1);
    drop(s);
    let s = Server::start(dir.path());
    let next = || s.cli(&["next", "A", "--agent", "b"]);
    for path in ["src", "docs/file", "src/lib", ".", "src/library"] {
        s.cli(&["add", "A", "other", "--path", path, "--priority", "1"]);
    }
    s.cli(&["add", "B", "other", "--path", "src"]);
    assert_eq!(s.cli(&["next", "B", "--agent", "b"])["id"], 7);
    assert_eq!(next()["id"], 6);
    s.cli(&["done", "6", "--agent", "b"]);
    for action in ["release", "done"] {
        s.error(&[action, "1", "--agent", "b"]);
        assert!(next().is_null());
    }
    assert_eq!(s.cli(&["release", "1", "--agent", "a"]), task);
    assert_eq!(next()["id"], 2);
    assert_eq!(next()["id"], 3);
    assert!(next().is_null());
    s.cli(&["done", "2", "--agent", "b"]);
    assert_eq!(next()["id"], 4);
    s.cli(&["done", "3", "--agent", "b"]);
    s.cli(&["done", "4", "--agent", "b"]);
    assert_eq!(next()["id"], 5);
    assert!(next().is_null());
    s.cli(&["done", "5", "--agent", "b"]);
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
