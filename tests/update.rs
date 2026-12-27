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
