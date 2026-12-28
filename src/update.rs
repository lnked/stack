//! Install the CLI independently of the user's checkout.
mod managed;
use super::Error;
use managed::Server;
pub(super) use managed::startup;
use rustix::fs::{CWD, RenameFlags, renameat_with};
use serde_json::{Value, json};
use std::net::SocketAddrV4;
use std::{
    env,
    fs::{self, File, Metadata},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const SOURCE: &str = "https://github.com/lnked/stack.git";
const CURRENT: &str = env!("CARGO_PKG_VERSION");

fn stable(version: &str) -> Result<[u64; 3], Error> {
    let mut parts = version.split('.');
    let mut result = [0; 3];
    for n in &mut result {
        let part = parts.next().unwrap_or_default();
        if part.is_empty()
            || (part.len() > 1 && part.starts_with('0'))
            || !part.bytes().all(|b| b.is_ascii_digit())
        {
            return Err("expected a stable X.Y.Z version".into());
        }
        *n = part.parse()?;
    }
    if parts.next().is_some() {
        return Err("expected a stable X.Y.Z version".into());
    }
    Ok(result)
}

fn execute(cmd: &mut Command, cwd: &Path, step: &str) -> Result<Vec<u8>, Error> {
    // Don't inherit a caller's repository, transport overrides or Git trace logs.
    for (key, _) in env::vars_os() {
        if key.as_encoded_bytes().starts_with(b"GIT_") {
            cmd.env_remove(key);
        }
    }
    let path = env::var_os("PATH").unwrap_or_default();
    let cargo_bin = env::var_os("HOME").map(|h| PathBuf::from(h).join(".cargo/bin"));
    let paths = cargo_bin
        .into_iter()
        .chain(env::split_paths(&path))
        .filter(|p| p.is_absolute());
    let output = cmd
        .current_dir(cwd)
        .env("PATH", env::join_paths(paths)?)
        .env("PWD", cwd)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("{step}: {e}"))?;
    if !output.status.success() {
        // Child diagnostics may include credentials, local paths and arbitrary text.
        return Err(format!("{step} failed ({})", output.status).into());
    }
    Ok(output.stdout)
}

fn download(root: &Path) -> Result<String, Error> {
    use std::os::unix::process::CommandExt;
    let mut git = Command::new("git");
    unsafe {
        // SAFETY: umask is async-signal-safe and applies only to the child.
        // Keep the downloaded skill private even with a group-sharing umask.
        git.pre_exec(|| {
            libc::umask(0o077);
            Ok(())
        });
    }
    execute(
        git.args([
            "-c",
            "http.followRedirects=false",
            "clone",
            "--template=",
            "--depth",
            "1",
            "--single-branch",
            "--branch",
            "main",
            SOURCE,
            "source",
        ]),
        root,
        "download official main with git",
    )?;
    let output = execute(
        Command::new("cargo").args([
            "metadata",
            "--offline",
            "--locked",
            "--no-deps",
            "--format-version",
            "1",
        ]),
        &root.join("source"),
        "read Cargo.toml",
    )?;
    let metadata: Value = serde_json::from_slice(&output)?;
    let package = &metadata["packages"][0];
    if package["name"] != "stackq" || metadata["packages"].as_array().is_none_or(|p| p.len() != 1) {
        return Err("unexpected package in Cargo.toml".into());
    }
    Ok(package["version"]
        .as_str()
        .ok_or("missing package version")?
        .to_owned())
}

fn build(root: &Path) -> Result<PathBuf, Error> {
    let target = root.join("build");
    let heavy = env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/bin/codex-heavy"));
    let mut cmd = if let Some(wrapper) = heavy.filter(|p| {
        p.is_absolute()
            && p.metadata()
                .is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0)
            && env::var_os("CODEX_HEAVY_OWNER").is_none_or(|v| v.is_empty())
    }) {
        let mut cmd = Command::new(wrapper);
        cmd.args(["--", "cargo"]);
        cmd
    } else {
        Command::new("cargo")
    };
    execute(
        cmd.args([
            "build",
            "--release",
            "--locked",
            "-j1",
            "--bin",
            "stackq",
            "--target-dir",
        ])
        .arg(&target),
        &root.join("source"),
        "build stackq with cargo",
    )?;
    Ok(target.join("release/stackq"))
}

fn verify(path: &Path, version: &str, cwd: &Path) -> Result<(), Error> {
    let output = execute(
        Command::new(path).arg("--version"),
        cwd,
        "verify stackq --version",
    )?;
    if output != format!("stackq {version}\n").as_bytes() {
        return Err(format!("unexpected stackq --version, expected {version}").into());
    }
    Ok(())
}

fn same_file(path: &Path, original: &Metadata) -> bool {
    path.symlink_metadata().is_ok_and(|m| {
        m.is_file()
            && m.dev() == original.dev()
            && m.ino() == original.ino()
            && m.uid() == original.uid()
            && m.mode() == original.mode()
            && m.nlink() == 1
            && m.len() == original.len()
            && m.mtime() == original.mtime()
            && m.mtime_nsec() == original.mtime_nsec()
    })
}

// Coordinate with setup.sh as well as other instances of this updater.
struct SetupLock(PathBuf);
impl Drop for SetupLock {
    fn drop(&mut self) {
        let _ = fs::remove_dir(&self.0);
    }
}

fn install(
    path: &Path,
    original: &Metadata,
    root: &Path,
    version: Option<&str>,
    restart: bool,
    addr: SocketAddrV4,
) -> Result<Option<PathBuf>, Error> {
    let dir = path.parent().ok_or("missing installation directory")?;
    if dir.ancestors().any(|d| d.join(".git").exists()) {
        return Err("refusing to update an executable inside a Git checkout".into());
    }
    let owner = rustix::process::geteuid().as_raw();
    let folder = dir.metadata()?;
    if path.file_name().is_none_or(|n| n != "stackq")
        || original.uid() != owner
        || original.mode() & 0o6022 != 0
        || folder.uid() != owner
        || folder.mode() & 0o022 != 0
        || !same_file(path, original)
    {
        return Err("refusing to replace an unsafe or changed installation".into());
    }
    let built = version.map(|_| build(root)).transpose()?;
    let data = root.parent().unwrap().join(".local/share/stackq");
    let managed = data.canonicalize().is_ok_and(|d| d == dir);
    if managed && !data.symlink_metadata()?.is_dir() {
        return Err("unsafe setup directory".into());
    }
    let _setup = if managed || dir.join(".stackq-v1").is_file() {
        let lock = dir.join("setup.lock");
        fs::create_dir(&lock).map_err(|e| format!("cannot lock setup directory: {e}"))?;
        Some(SetupLock(lock))
    } else {
        None
    };
    let mut server = if managed {
        Server::find(dir, addr)?
    } else {
        None
    };
    if restart && server.is_none() {
        return Err("no running setup.sh server to restart".into());
    }
    let (Some(built), Some(version)) = (built, version) else {
        let server = server.as_mut().ok_or("missing managed server")?;
        return server
            .upgrade(path, original)
            .map(Some)
            .map_err(|e| server.recover(path, original, e));
    };
    if !built.symlink_metadata()?.is_file() {
        return Err("invalid build artifact".into());
    }
    // Stage on the destination filesystem. Close the writer before executing on Linux.
    let staging = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .prefix(".stackq-update-")
        .tempdir_in(dir)
        .map_err(|e| format!("cannot stage update in installation directory: {e}"))?;
    let candidate = staging.path().join("stackq");
    fs::copy(built, &candidate)?;
    fs::set_permissions(
        &candidate,
        fs::Permissions::from_mode(original.mode() & 0o777),
    )?;
    let staged = File::open(&candidate)?;
    staged.sync_all()?;
    let expected = staged.metadata()?;
    staged
        .try_lock()
        .map_err(|e| format!("cannot lock staged executable: {e}"))?;
    verify(&candidate, version, root)?;
    let help = execute(
        Command::new(&candidate).arg("--help"),
        root,
        "verify stackq --help",
    )?;
    if !String::from_utf8_lossy(&help).contains("Usage: stackq") {
        return Err("unexpected stackq --help".into());
    }
    if !same_file(path, original) || !same_file(&candidate, &expected) {
        return Err("installation changed during update".into());
    }
    // Exchange preserves the displaced inode until the actual installed CLI passes.
    let exchange = || renameat_with(CWD, path, CWD, &candidate, RenameFlags::EXCHANGE);
    exchange().map_err(|e| format!("cannot atomically exchange executables: {e}"))?;
    // A concurrent installer might have changed either side during the
    // exchange or while --version was running. Never drop an unknown file.
    let installed = || same_file(&candidate, original) && same_file(path, &expected);
    let preserve = |reason: &str| -> Error {
        format!(
            "{reason}; update conflict, files retained in {}",
            staging.keep().display()
        )
        .into()
    };
    if !installed() {
        return Err(preserve("installation changed during exchange"));
    }
    let result = verify(path, version, root);
    if !installed() {
        return Err(preserve("installation changed during final verification"));
    }
    let result = result.and_then(|_| {
        server
            .as_mut()
            .map(|s| s.upgrade(path, &expected))
            .transpose()
    });
    if let Err(error) = result {
        if !installed() {
            return Err(preserve(&format!(
                "{error}; installation changed during restart"
            )));
        }
        if exchange().is_err() || !same_file(path, original) || !same_file(&candidate, &expected) {
            return Err(preserve(&format!("{error}; could not confirm rollback")));
        }
        return Err(match server {
            Some(mut s) => s.recover(path, original, error),
            None => error,
        });
    }
    result
}

fn source_directory() -> Result<tempfile::TempDir, Error> {
    // Cargo walks parent directories for .cargo/config.toml. Never build below
    // a shared temporary directory or the checkout the caller happens to be in.
    let home = PathBuf::from(env::var_os("HOME").ok_or("missing HOME")?);
    if !home.is_absolute() {
        return Err("expected an absolute HOME".into());
    }
    let home = home.canonicalize()?;
    let metadata = home.metadata()?;
    if !metadata.is_dir()
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.mode() & 0o022 != 0
        || home.ancestors().any(|d| d.join(".git").exists())
    {
        return Err("unsafe HOME for update build".into());
    }
    Ok(tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .prefix(".stackq-source-")
        .tempdir_in(home)?)
}

pub(super) fn run(json_output: bool, restart: bool, addr: SocketAddrV4) -> Result<(), Error> {
    let path = env::current_exe()?.canonicalize()?;
    let file = File::open(&path)?;
    let original = file.metadata()?;
    #[cfg(target_os = "linux")]
    {
        let running = fs::metadata("/proc/self/exe")?;
        if running.dev() != original.dev() || running.ino() != original.ino() {
            return Err("installed executable has changed".into());
        }
    }
    file.try_lock()
        .map_err(|e| format!("cannot lock stackq for update: {e}"))?;
    let root = source_directory()?;
    let available = download(root.path())?;
    let updated = stable(&available)? > stable(CURRENT)?;
    if !json_output {
        println!("Current: {CURRENT}\nAvailable: {available}");
    }
    let backup = if updated || restart {
        install(
            &path,
            &original,
            root.path(),
            updated.then_some(available.as_str()),
            restart,
            addr,
        )?
    } else {
        None
    };
    let version = if updated { available.as_str() } else { CURRENT };
    // Refresh only after a successful upgrade. On retry the installed CLI
    // supplies its own payload. A skill conflict must not hide a server backup.
    let source = root.path().join("source");
    let skill = super::skill::refresh(updated.then_some(source.as_path()));
    if json_output {
        println!(
            "{}",
            json!({"current":CURRENT,"available":available,"updated":updated,"version":version,"restarted":backup.is_some(),"backup":backup,"skill":skill.as_ref().ok(),"skill_error":skill.as_ref().err().map(|e|e.to_string())})
        );
    } else {
        if let Some(backup) = backup {
            println!("Server restarted. Backup: {}", backup.display());
        }
        match skill {
            Ok("absent") => {}
            Ok(status) => println!("Stack skill: {status}"),
            Err(e) => eprintln!("Stack skill update failed: {e}"),
        }
        println!("stackq {version}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn stable_numeric_versions_only() {
        use super::stable;
        assert!(stable("0.10.0").unwrap() > stable("0.9.9").unwrap());
        for v in [
            "",
            "01.0.0",
            "0.1",
            "1.2.3.4",
            "1.0.0-beta",
            "1.0.0+build",
            "1.0.+1",
        ] {
            assert!(stable(v).is_err());
        }
    }
}
