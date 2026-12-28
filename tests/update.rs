//! Run only disposable copies. Fake tools intercept the network and build at the process boundary.
use serde_json::Value;
use std::{
    fs::{self, File},
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Command, Output},
};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_stackq");
const CURRENT: &str = env!("CARGO_PKG_VERSION");

fn script(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

struct Home {
    home: TempDir,
    cli: PathBuf,
    target: PathBuf,
}

impl Home {
    fn new(managed: bool) -> Self {
        let home = tempfile::Builder::new()
            .prefix("stack update ")
            .tempdir_in("/tmp")
            .unwrap();
        let base = home.path();
        for dir in [
            ".local/bin",
            ".local/share/stackq",
            ".cargo/bin",
            "work/.git",
            "tools",
        ] {
            fs::create_dir_all(base.join(dir)).unwrap();
        }
        let data = base.join(".local/share/stackq");
        let target = if managed {
            data.join("stackq")
        } else {
            base.join(".cargo/bin/stackq")
        };
        fs::copy(BIN, &target).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
        let cli = if managed {
            fs::write(data.join(".stackq-v1"), "stackq\n").unwrap();
            let link = base.join(".local/bin/stackq");
            symlink(&target, &link).unwrap();
            link
        } else {
            target.clone()
        };
        fs::write(data.join("stack.db"), "untouched").unwrap();
        script(
            &base.join("tools/git"),
            r#"
test -z "${GIT_DIR:-}" && test -z "${GIT_CONFIG_COUNT:-}" || exit 10
test "$GIT_CONFIG_GLOBAL" = /dev/null
test "$GIT_CONFIG_NOSYSTEM" = 1
test "$(cd .. && pwd -P)" = "$(cd "$HOME" && pwd -P)"
test "$(ls -ld . | cut -c1-10)" = drwx------
case "$*" in
  *"clone --template= --depth 1 --single-branch --branch main https://github.com/lnked/stack.git source") ;;
  *) exit 11 ;;
esac
test "$MODE" != offline || exit 12
mkdir source
if [ "$MODE" = skill ]; then
    mkdir -p source/skills/stack
    printf 'new skill' > source/skills/stack/SKILL.md
fi
"#,
        );
        script(
            &base.join(".cargo/bin/cargo"),
            r#"
test "$(cd ../.. && pwd -P)" = "$(cd "$HOME" && pwd -P)"
if [ "$1" = metadata ]; then
    printf '{"packages":[{"name":"stackq","version":"%s"}]}' "$AVAILABLE"
    exit 0
fi
test "$*" = "build --release --locked -j1 --bin stackq --target-dir $8"
touch "$HOME/built"
test "$MODE" != fail-build || exit 13
if [ "$MODE" = race ]; then
    printf foreign > "$HOME/foreign"
    mv "$HOME/foreign" "$DEST"
fi
mkdir -p "$8/release"
cp "$HOME/candidate" "$8/release/stackq"
"#,
        );
        script(
            &base.join("candidate"),
            r#"
case "$1" in
  --version)
    if [ "$(cd "$(dirname "$0")" && pwd -P)" = "$(cd "$(dirname "$DEST")" && pwd -P)" ]; then
        if [ "$MODE" = rollback ]; then exit 1; fi
        if [ "$MODE" = final-race ]; then
            printf replacement > "$HOME/replacement"
            mv "$HOME/replacement" "$DEST"
        fi
    fi
    if [ "$MODE" = bad-version ]; then echo "stackq 0.0.0"; else echo "stackq $AVAILABLE"; fi ;;
  --help) test "$MODE" != bad-help; echo 'Usage: stackq [OPTIONS] <COMMAND>' ;;
  *) exit 2 ;;
esac
"#,
        );
        script(
            &base.join(".local/bin/codex-heavy"),
            r#"
test "$1" = --
shift
touch "$HOME/heavy"
exec "$@"
"#,
        );
        Self { home, cli, target }
    }
    fn cmd(&self, mode: &str, version: &str) -> Command {
        let root = self.home.path();
        let mut command = Command::new(&self.cli);
        command
            .current_dir(root.join("work"))
            .env_clear()
            .env("HOME", root)
            .env(
                "PATH",
                format!(".:{}:/usr/bin:/bin", root.join("tools").display()),
            )
            .env("MODE", mode)
            .env("AVAILABLE", version)
            .env("DEST", &self.target)
            .env("GIT_CONFIG_COUNT", "5")
            .env("GIT_DIR", root.join("work/.git"));
        command
    }
    fn update(&self, mode: &str, version: &str) -> Output {
        self.cmd(mode, version)
            .args(["--json", "update"])
            .output()
            .unwrap()
    }
    fn unchanged(&self, inode: u64) {
        assert_eq!(self.target.metadata().unwrap().ino(), inode);
        assert_eq!(
            self.cmd("", CURRENT)
                .arg("--version")
                .output()
                .unwrap()
                .stdout,
            format!("stackq {CURRENT}\n").as_bytes()
        );
    }
}

fn error(out: Output) -> String {
    assert!(!out.status.success(), "{out:?}");
    let v: Value = serde_json::from_slice(&out.stderr).unwrap();
    v["error"].as_str().unwrap().to_owned()
}

#[test]
fn current_or_older_version_does_not_build_or_replace() {
    let h = Home::new(true);
    let ino = h.target.metadata().unwrap().ino();
    for version in [CURRENT, CURRENT, "0.1.9"] {
        let out = h.update("", version);
        assert!(out.status.success(), "{out:?}");
        let result: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(result["updated"], false);
        assert_eq!(result["current"], CURRENT);
        assert_eq!(result["version"], CURRENT);
        assert_eq!(result["available"], version);
        h.unchanged(ino);
    }
    assert!(!h.home.path().join("built").exists());
    assert!(!h.home.path().join("heavy").exists());
}

#[test]
fn updates_symlink_target_and_cargo_binary_without_touching_user_data() {
    for managed in [true, false] {
        let h = Home::new(managed);
        let mut cmd = h.cmd("", "0.10.0");
        if !managed {
            cmd.env("CODEX_HEAVY_OWNER", "1");
        }
        let out = cmd.arg("update").output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(text.contains(CURRENT) && text.ends_with("stackq 0.10.0\n"));
        assert_eq!(h.home.path().join("heavy").exists(), managed);
        if managed {
            assert_eq!(h.cli.read_link().unwrap(), h.target);
        }
        assert_eq!(
            h.cmd("", "0.10.0")
                .arg("--version")
                .output()
                .unwrap()
                .stdout,
            b"stackq 0.10.0\n"
        );
        assert_eq!(h.target.metadata().unwrap().mode() & 0o777, 0o755);
        assert_eq!(
            fs::read_to_string(h.home.path().join(".local/share/stackq/stack.db")).unwrap(),
            "untouched"
        );
        assert_eq!(fs::read_dir(h.home.path().join("work")).unwrap().count(), 1);
    }
}

#[test]
fn failed_download_build_validation_or_final_check_retains_installed_executable() {
    let h = Home::new(true);
    let ino = h.target.metadata().unwrap().ino();
    for (mode, why) in [
        ("offline", "download"),
        ("fail-build", "build"),
        ("bad-version", "--version"),
        ("bad-help", "--help"),
        ("rollback", "--version"),
    ] {
        let message = error(h.update(mode, "1.0.0"));
        assert!(message.contains(why), "{mode}: {message}");
        h.unchanged(ino);
    }
    assert!(error(h.update("", "1.0.0-rc")).contains("stable"));
    h.unchanged(ino);
}

#[test]
fn refuses_concurrent_update_changed_files_and_unsafe_permissions() {
    let h = Home::new(true);
    let ino = h.target.metadata().unwrap().ino();
    let locked = File::open(&h.target).unwrap();
    locked.try_lock().unwrap();
    assert!(error(h.update("", "1.0.0")).contains("lock"));
    drop(locked);
    let dir = h.target.parent().unwrap();
    fs::set_permissions(dir, fs::Permissions::from_mode(0o777)).unwrap();
    assert!(error(h.update("", "1.0.0")).contains("unsafe"));
    fs::set_permissions(dir, fs::Permissions::from_mode(0o555)).unwrap();
    if !rustix::process::geteuid().is_root() {
        assert!(error(h.update("", "1.0.0")).contains("setup directory"));
    }
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    h.unchanged(ino);
    assert!(error(h.update("race", "1.0.0")).contains("changed"));
    assert_eq!(fs::read(&h.target).unwrap(), b"foreign");
}

#[test]
fn rejects_shared_or_checkout_home_before_downloading() {
    let h = Home::new(false);
    let ino = h.target.metadata().unwrap().ino();
    let dir = h.home.path();
    fs::set_permissions(dir, fs::Permissions::from_mode(0o777)).unwrap();
    assert!(error(h.update("", "1.0.0")).contains("unsafe HOME"));
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::create_dir(dir.join(".git")).unwrap();
    assert!(error(h.update("", "1.0.0")).contains("unsafe HOME"));
    assert!(!dir.join("built").exists());
    h.unchanged(ino);
}

#[test]
fn replacement_during_final_check_keeps_both_replacement_and_backup() {
    let h = Home::new(true);
    let ino = h.target.metadata().unwrap().ino();
    let message = error(h.update("final-race", "1.0.0"));
    assert!(
        message.contains("changed during final verification"),
        "{message}"
    );
    assert_eq!(fs::read(&h.target).unwrap(), b"replacement");
    let backup = Path::new(message.split_once("files retained in ").unwrap().1).join("stackq");
    assert_eq!(backup.metadata().unwrap().ino(), ino);
}

struct Running {
    h: Home,
    port: String,
    original: u32,
}

impl Running {
    fn new() -> Self {
        Self::start(Home::new(true))
    }
    fn start(h: Home) -> Self {
        let dir = h.target.parent().unwrap();
        let db = dir.join("stack.db");
        fs::remove_file(&db).unwrap();
        let log = File::create(dir.join("server.log")).unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
            .to_string();
        let mut server = Command::new(&h.target)
            .args(["--port", &port, "serve", "--db"])
            .arg(db)
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        let original = server.id();
        std::thread::spawn(move || server.wait().unwrap());
        fs::write(dir.join("server.pid"), format!("{original}\n")).unwrap();
        let running = Self { h, port, original };
        for _ in 0..100 {
            if running.call(&["list"]).status.success() {
                assert!(running.call(&["add", "demo", "preserved"]).status.success());
                return running;
            }
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
        panic!("test server failed to start")
    }

    fn call(&self, args: &[&str]) -> Output {
        Command::new(BIN)
            .args(["--json", "--port", &self.port])
            .args(args)
            .output()
            .unwrap()
    }

    fn update(&self, version: &str, restart: bool) -> Output {
        let mut cmd = self.h.cmd("", version);
        cmd.args(["--json", "--port", &self.port, "update"]);
        if restart {
            cmd.arg("--restart");
        }
        cmd.output().unwrap()
    }

    fn pid(&self) -> u32 {
        fs::read_to_string(self.h.target.with_file_name("server.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }

    fn check(&self) {
        let out = self.call(&["list"]);
        assert!(out.status.success(), "{out:?}");
        let tasks: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(tasks[0]["title"], "preserved");
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        for id in [self.original, self.pid()] {
            let ps = Command::new("/bin/ps")
                .args(["-ww", "-p", &id.to_string(), "-o", "command="])
                .output()
                .unwrap();
            let args = String::from_utf8_lossy(&ps.stdout);
            let db = self.h.target.with_file_name("stack.db");
            if args.trim_end().ends_with(&format!(
                " --port {} serve --db {}",
                self.port,
                db.display()
            )) {
                let pid = rustix::process::Pid::from_raw(id as i32).unwrap();
                let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
            }
        }
    }
}

#[test]
fn restart_current_server_snapshots_wal_and_preserves_queue() {
    let running = Running::new();
    let dir = running.h.target.parent().unwrap();
    assert!(dir.join("stack.db-wal").metadata().unwrap().len() > 0);
    let unchanged = running.update(CURRENT, false);
    assert!(unchanged.status.success());
    assert_eq!(running.pid(), running.original);
    let out = running.update(CURRENT, true);
    assert!(out.status.success(), "{out:?}");
    assert_ne!(running.pid(), running.original);
    running.check();
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["updated"], false);
    assert_eq!(result["restarted"], true);
    let backup = Path::new(result["backup"].as_str().unwrap());
    assert_eq!(backup.metadata().unwrap().mode() & 0o777, 0o600);
    assert_eq!(
        backup.parent().unwrap().metadata().unwrap().mode() & 0o777,
        0o700
    );
    let db = rusqlite::Connection::open(backup).unwrap();
    assert_eq!(
        db.query_row("SELECT title FROM tasks", [], |row| row.get::<_, String>(0))
            .unwrap(),
        "preserved"
    );
    assert!(!running.h.home.path().join("built").exists());
    let lock = dir.join("caller.lock");
    let file = File::create(&lock).unwrap();
    file.try_lock().unwrap();
    let mut cmd = running.h.cmd("", CURRENT);
    // Pass an inherited lock to the updater as a heavy-job launcher would.
    use std::os::{fd::AsRawFd, unix::process::CommandExt};
    let fd = file.as_raw_fd();
    unsafe {
        // SAFETY: file stays open across fork and fcntl is async-signal-safe.
        cmd.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let again = cmd
        .args(["--port", &running.port, "update", "--restart"])
        .output()
        .unwrap();
    assert!(again.status.success(), "{again:?}");
    drop(file);
    File::open(lock).unwrap().try_lock().unwrap();
    running.check();
}

#[test]
fn upgrade_restarts_server_and_rolls_back_failed_startup() {
    for success in [false, true] {
        let running = Running::new();
        let ino = running.h.target.metadata().unwrap().ino();
        if success {
            script(
                &running.h.home.path().join("candidate"),
                &format!(
                    r#"
case "$1" in
    --version) echo 'stackq 1.0.0' ;;
    *) exec "{BIN}" "$@" ;;
esac"#
                ),
            );
        }
        let out = running.update("1.0.0", false);
        if success {
            assert!(out.status.success(), "{out:?}");
            let result: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(result["updated"], true);
            assert_eq!(result["restarted"], true);
            assert!(Path::new(result["backup"].as_str().unwrap()).is_file());
        } else {
            let message = error(out);
            assert!(
                message.contains("previous executable restarted"),
                "{message}"
            );
            running.h.unchanged(ino);
        }
        assert_ne!(running.pid(), running.original);
        running.check();
    }
}

#[test]
fn refuse_unrelated_pid_changed_marker_unsafe_files_and_wrong_port() {
    let running = Running::new();
    let dir = running.h.target.parent().unwrap();
    let pidfile = dir.join("server.pid");
    fs::write(&pidfile, std::process::id().to_string()).unwrap();
    assert!(error(running.update(CURRENT, true)).contains("PID"));
    fs::write(&pidfile, running.original.to_string()).unwrap();
    fs::write(dir.join(".stackq-v1"), "foreign").unwrap();
    assert!(error(running.update(CURRENT, true)).contains("marker"));
    fs::write(dir.join(".stackq-v1"), "stackq\n").unwrap();
    symlink(dir.join("stack.db"), dir.join("stack.db-journal")).unwrap();
    assert!(error(running.update(CURRENT, true)).contains("unsafe"));
    fs::remove_file(dir.join("stack.db-journal")).unwrap();
    let out = running
        .h
        .cmd("", CURRENT)
        .args(["--json", "--port", "1", "update", "--restart"])
        .output()
        .unwrap();
    assert!(error(out).contains("PID"));
    running.check();
    assert_eq!(running.pid(), running.original);
}

#[test]
fn managed_server_under_linked_share_directory() {
    let h = Home::new(true);
    let share = h.home.path().join(".local/share");
    let actual = h.home.path().join("other share");
    fs::rename(&share, &actual).unwrap();
    symlink(actual, share).unwrap();
    let running = Running::start(h);
    let out = running.update(CURRENT, true);
    assert!(out.status.success(), "{out:?}");
    assert_ne!(running.original, running.pid());
    running.check();
}

#[test]
fn restart_never_migrates_without_a_backup() {
    for version in [CURRENT, "1.0.0"] {
        let running = Running::new();
        let ino = running.h.target.metadata().unwrap().ino();
        let cmd = running.h.cmd("", version);
        // Limit only the updater's file size so VACUUM INTO cannot finish.
        let mut shell = Command::new("/bin/sh");
        shell
            .env_clear()
            .envs(cmd.get_envs().filter_map(|(k, v)| v.map(|v| (k, v))));
        let out = shell
            .args(["-c", r#"trap '' XFSZ; ulimit -f 4; exec "$@""#, "update"])
            .arg(cmd.get_program())
            .args(["--port", &running.port, "--json", "update", "--restart"])
            .output()
            .unwrap();
        let message = error(out);
        assert!(message.contains("back up manually"), "{message}");
        assert_eq!(running.original, running.pid());
        assert!(!running.call(&["list"]).status.success());
        running.h.unchanged(ino);
    }
}

#[test]
fn startup_transaction_requires_confirmation_and_preserves_committed_work() {
    use std::{
        io::{Read, Write},
        os::{fd::OwnedFd, unix::net::UnixStream},
    };
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("stack.db");
    for commit in [false, true] {
        let (mut parent, child) = UnixStream::pair().unwrap();
        parent
            .set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
            .to_string();
        let mut server = Command::new(BIN)
            .args(["--port", &port, "serve", "--db"])
            .arg(&path)
            .stdin(OwnedFd::from(child))
            .env("STACKQ_UPDATE_STARTUP", "1")
            .spawn()
            .unwrap();
        let mut byte = [0];
        parent.read_exact(&mut byte).unwrap();
        assert_eq!(byte, [b'R']);
        if commit {
            parent.write_all(b"C").unwrap();
            parent.read_exact(&mut byte).unwrap();
            assert_eq!(byte, [b'K']);
            drop(parent);
            assert!(
                Command::new(BIN)
                    .args(["--port", &port, "add", "test", "committed"])
                    .output()
                    .unwrap()
                    .status
                    .success()
            );
            server.kill().unwrap();
        } else {
            drop(parent);
        }
        assert!(!server.wait().unwrap().success());
        let db = rusqlite::Connection::open(&path).unwrap();
        if commit {
            assert_eq!(
                db.query_row("SELECT title FROM tasks", [], |row| row.get::<_, String>(0))
                    .unwrap(),
                "committed"
            );
        } else {
            assert!(!db.table_exists(None, "tasks").unwrap());
        }
    }
}

#[test]
fn refresh_only_after_success_and_retry_from_current_binary() {
    let h = Home::new(true);
    let skill = h.home.path().join(".agents/skills/stack/SKILL.md");
    assert!(h.update("", CURRENT).status.success());
    assert!(!skill.exists());
    assert!(
        h.cmd("", CURRENT)
            .args(["skill", "install"])
            .output()
            .unwrap()
            .status
            .success()
    );
    let original = fs::read(&skill).unwrap();
    assert!(error(h.update("rollback", "1.0.0")).contains("--version"));
    assert_eq!(fs::read(&skill).unwrap(), original);
    use std::os::unix::process::CommandExt;
    let mut cmd = h.cmd("skill", "1.0.0");
    unsafe {
        // SAFETY: umask is async-signal-safe and isolated to this child.
        cmd.pre_exec(|| {
            libc::umask(0o002);
            Ok(())
        });
    }
    let out = cmd.args(["--json", "update"]).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["skill"], "installed", "{result}");
    assert_eq!(fs::read(&skill).unwrap(), b"new skill");
    let other = h.home.path().join(".claude/skills/stack/SKILL.md");
    assert_eq!(fs::read(&other).unwrap(), b"new skill");
    // Run the real CLI again to simulate a retry after a CLI-only upgrade.
    let retry = || {
        Command::new(BIN)
            .envs(
                h.cmd("", CURRENT)
                    .get_envs()
                    .filter_map(|(k, v)| v.map(|v| (k, v))),
            )
            .args(["--json", "update"])
            .output()
            .unwrap()
    };
    assert!(retry().status.success());
    assert_eq!(fs::read(&skill).unwrap(), original);
    fs::write(&other, "custom").unwrap();
    let out = retry();
    assert!(out.status.success(), "{out:?}");
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(result["skill_error"].as_str().unwrap().contains("conflict"));
    assert_eq!(fs::read(&other).unwrap(), b"custom");
}
