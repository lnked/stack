use serde_json::Value;
use std::{
    fs::{self, File},
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    process::Command,
};

const CONTENT: &str = include_str!("../skills/stack/SKILL.md");
const SHARED: &str = ".agents/skills/stack";
const CLAUDE: &str = ".claude/skills/stack";

fn skill(home: &Path, action: &str, expected: &str) {
    let output = Command::new(env!("CARGO_BIN_EXE_stackq"))
        .env("HOME", home)
        .args(["--json", "skill", action])
        .output()
        .unwrap();
    if expected == "error" {
        assert!(!output.status.success(), "{output:?}");
        let result: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert!(result["error"].is_string());
    } else {
        assert!(output.status.success(), "{output:?}");
        let result: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(result["status"], expected);
        assert_eq!(result["paths"].as_array().unwrap().len(), 2);
    }
}

#[test]
fn offline_lifecycle_and_partial_recovery() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    for action in ["status", "update", "uninstall"] {
        skill(home, action, "absent");
    }
    assert_eq!(home.read_dir().unwrap().count(), 0);
    let dotfiles = home.join("dotfiles");
    fs::create_dir(&dotfiles).unwrap();
    symlink(&dotfiles, home.join(".agents")).unwrap();
    fs::write(dotfiles.join("AGENTS.md"), "keep").unwrap();
    for action in ["install", "install", "status", "update"] {
        skill(home, action, "installed");
    }
    for root in [SHARED, CLAUDE] {
        let path = home.join(root);
        assert!(!path.is_symlink());
        assert_eq!(fs::read_to_string(path.join("SKILL.md")).unwrap(), CONTENT);
    }
    let missing = home.join(CLAUDE);
    fs::rename(&missing, home.join("saved")).unwrap();
    skill(home, "status", "partial");
    skill(home, "update", "partial");
    assert!(!missing.exists());
    skill(home, "install", "installed");
    assert!(missing.is_dir());
    skill(home, "uninstall", "absent");
    skill(home, "uninstall", "absent");
    assert!(!home.join(SHARED).exists() && !missing.exists());
    assert_eq!(
        fs::read_to_string(dotfiles.join("AGENTS.md")).unwrap(),
        "keep"
    );
}

#[test]
fn conflicts_block_both_destinations_and_preserve_foreign_data() {
    for case in [
        "edit",
        "extra",
        "missing",
        "marker",
        "symbolic",
        "hard",
        "unmanaged",
        "lock",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        skill(home, "install", "installed");
        let claude = home.join(CLAUDE);
        let document = claude.join("SKILL.md");
        let marker = claude.join(".stackq-skill-v1");
        let witness = home.join("witness");
        fs::write(&witness, "keep").unwrap();
        let lock = File::open(home).unwrap();
        match case {
            "extra" => fs::write(claude.join("foreign"), "keep").unwrap(),
            "edit" => fs::write(&document, "keep").unwrap(),
            "missing" => fs::remove_file(&document).unwrap(),
            "marker" => fs::write(&marker, "keep").unwrap(),
            "unmanaged" => fs::remove_file(&marker).unwrap(),
            "lock" => lock.try_lock().unwrap(),
            _ => {
                fs::remove_file(&document).unwrap();
                if case == "hard" {
                    fs::hard_link(&witness, &document).unwrap();
                } else {
                    symlink(&witness, &document).unwrap();
                }
            }
        }
        for action in ["status", "update", "uninstall", "install"] {
            skill(home, action, "error");
        }
        assert_eq!(
            fs::read_to_string(home.join(SHARED).join("SKILL.md")).unwrap(),
            CONTENT
        );
        assert!(claude.exists());
        assert_eq!(fs::read_to_string(&witness).unwrap(), "keep");
        if case == "edit" {
            assert_eq!(fs::read_to_string(document).unwrap(), "keep");
        }
    }
}

#[test]
fn rejects_unsafe_roots_and_directory_links_before_installation() {
    let other = tempfile::tempdir().unwrap();
    for path in [
        ".agents",
        ".claude",
        ".agents/skills",
        ".claude/skills",
        SHARED,
        CLAUDE,
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let link = tmp.path().join(path);
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink(other.path(), &link).unwrap();
        skill(tmp.path(), "install", "error");
        assert!(link.is_symlink());
        assert_eq!(other.path().read_dir().unwrap().count(), 0);
    }
    let tmp = tempfile::tempdir().unwrap();
    let unsafe_dir = tmp.path().join(".claude");
    fs::create_dir(&unsafe_dir).unwrap();
    fs::set_permissions(&unsafe_dir, fs::Permissions::from_mode(0o777)).unwrap();
    skill(tmp.path(), "install", "error");
    assert!(!tmp.path().join(SHARED).exists());
}

#[test]
fn shared_and_claude_roots_must_be_distinct() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    fs::create_dir(home.join(".claude")).unwrap();
    symlink(".claude", home.join(".agents")).unwrap();
    skill(home, "install", "error");
    assert!(!home.join(CLAUDE).exists());
    fs::remove_file(home.join(".agents")).unwrap();
    skill(home, "install", "installed");
    fs::rename(home.join(".agents"), home.join("saved")).unwrap();
    symlink(".claude", home.join(".agents")).unwrap();
    for action in ["install", "status", "update", "uninstall"] {
        skill(home, action, "error");
    }
    assert_eq!(
        fs::read_to_string(home.join(CLAUDE).join("SKILL.md")).unwrap(),
        CONTENT
    );
}
