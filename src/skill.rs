//! Manage two regular copies of one skill. Pin directories with descriptors so
//! replacing an ancestor with a link cannot redirect writes or cleanup.
use super::Error;
use rustix::{
    fs::{AtFlags, Dir, Mode, OFlags, RenameFlags, mkdirat, openat, renameat_with, unlinkat},
    io::Errno,
};
use std::{
    env,
    fs::File,
    io::{Read, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

const CONTENT: &str = include_str!("../skills/stack/SKILL.md");
const DOCUMENT: &str = "SKILL.md";
const MARKER: &str = ".stackq-skill-v1";
const ROOTS: [&str; 2] = [".agents", ".claude"];

#[derive(clap::Subcommand, Clone, Copy, PartialEq)]
pub(super) enum Action {
    /// Install or repair both copies
    Install,
    /// Refresh only previously installed copies
    Update,
    /// Check both copies without changing them
    Status,
    /// Remove only unmodified Stack-managed copies
    Uninstall,
}

fn trusted(file: &File) -> Result<(), Error> {
    let m = file.metadata()?;
    if m.uid() != rustix::process::geteuid().as_raw() || m.mode() & 0o022 != 0 {
        return Err("unsafe skill ownership or permissions".into());
    }
    Ok(())
}

fn directory(parent: &File, name: &Path, create: bool) -> Result<Option<File>, Error> {
    if create
        && let Err(e) = mkdirat(parent, name, Mode::RWXU)
        && e != Errno::EXIST
    {
        return Err(e.into());
    }
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    match openat(parent, name, flags, Mode::empty()) {
        Ok(fd) => {
            let file = File::from(fd);
            trusted(&file)?;
            Ok(Some(file))
        }
        Err(Errno::NOENT) if !create => Ok(None),
        Err(e) => Err(format!(
            "unsafe or inaccessible skill directory {}: {e}",
            name.display()
        )
        .into()),
    }
}

fn parent(home: &Path, base: &File, root: &str, create: bool) -> Result<Option<File>, Error> {
    let path = home.join(root);
    // Allow a user-owned ~/.agents pointing into a personal dotfiles checkout.
    let folder = if root == ".agents" && path.is_symlink() {
        let target = path.canonicalize()?;
        if target == home.join(".claude") {
            return Err("agent skill directories coincide".into());
        }
        if path.symlink_metadata()?.uid() != rustix::process::geteuid().as_raw() || target == home {
            return Err("unsafe .agents link".into());
        }
        let mut dir = base.try_clone()?;
        for component in target
            .strip_prefix(home)
            .map_err(|_| ".agents link outside HOME")?
        {
            dir = directory(&dir, Path::new(component), false)?.ok_or("missing .agents target")?;
        }
        dir
    } else {
        let Some(dir) = directory(base, Path::new(root), create)? else {
            return Ok(None);
        };
        dir
    };
    directory(&folder, Path::new("skills"), create)
}

fn open_regular(dir: &File, name: &str) -> Result<File, Error> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = File::from(openat(dir, name, flags, Mode::empty())?);
    trusted(&file)?;
    let m = file.metadata()?;
    if !m.is_file() || m.nlink() != 1 || m.len() > 1024 * 1024 {
        return Err("unsafe skill file".into());
    }
    Ok(file)
}

fn read(dir: &File, name: &str) -> Result<String, Error> {
    let mut file = open_regular(dir, name)?;
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    Ok(text)
}

// Retain the exact previous payload, so upgrades can distinguish user edits
// from an older release without a list of historical checksums.
fn snapshot(content: &str) -> String {
    format!("stackq-skill-v1\n{content}")
}

fn inspect(parent: &File, name: &str) -> Result<Option<String>, Error> {
    let Some(dir) = directory(parent, Path::new(name), false)? else {
        return Ok(None);
    };
    for entry in Dir::read_from(&dir)? {
        let entry = entry?;
        let file = entry.file_name().to_str()?;
        if !matches!(file, "." | ".." | DOCUMENT | MARKER) {
            return Err("unexpected file in skill directory".into());
        }
    }
    let content = read(&dir, DOCUMENT)?;
    if read(&dir, MARKER)? != snapshot(&content) {
        return Err("skill has been modified".into());
    }
    Ok(Some(content))
}

fn identity(file: &File) -> Result<(u64, u64), Error> {
    let m = file.metadata()?;
    Ok((m.dev(), m.ino()))
}

// Keep descriptors for both the directory and its files until the exchange
// has been verified. Never clean up a different entry under a reused name.
struct Package {
    dir: File,
    files: Vec<(&'static str, File)>,
}

impl Package {
    fn open(parent: &File, name: &str) -> Result<Self, Error> {
        let dir = directory(parent, Path::new(name), false)?.ok_or("missing skill directory")?;
        Ok(Self {
            dir,
            files: Vec::new(),
        })
    }

    fn write(&mut self, name: &'static str, text: &str) -> Result<(), Error> {
        let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
        let mut file = File::from(openat(&self.dir, name, flags, Mode::RUSR | Mode::WUSR)?);
        self.files.push((name, file.try_clone()?));
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        Ok(())
    }

    fn verify(&self, parent: &File, name: &str) -> Result<(), Error> {
        if identity(&Self::open(parent, name)?.dir)? != identity(&self.dir)? {
            return Err("skill directory replaced".into());
        }
        for (name, file) in &self.files {
            if identity(&open_regular(&self.dir, name)?)? != identity(file)? {
                return Err("skill file replaced".into());
            }
        }
        Ok(())
    }

    fn cleanup(&self, parent: &File, name: &str, previous: Option<&str>) -> Result<(), Error> {
        self.verify(parent, name)?;
        // A writer may have kept the same inode open across the exchange.
        // Recheck the displaced payload immediately before unlinking it.
        if let Some(expected) = previous
            && inspect(parent, name)?.as_deref() != Some(expected)
        {
            return Err("displaced skill changed during installation".into());
        }
        for (file, _) in self.files.iter().rev() {
            unlinkat(&self.dir, *file, AtFlags::empty())?;
        }
        if identity(&Self::open(parent, name)?.dir)? != identity(&self.dir)? {
            return Err("skill directory replaced during cleanup".into());
        }
        unlinkat(parent, name, AtFlags::REMOVEDIR)?;
        Ok(())
    }
}

fn replace(parent: &File, old: Option<&str>, new: Option<&str>) -> Result<(), Error> {
    let stage = format!(".stackq-skill-{}", std::process::id());
    let previous = if old.is_some() {
        let mut package = Package::open(parent, "stack")?;
        for name in [MARKER, DOCUMENT] {
            package
                .files
                .push((name, open_regular(&package.dir, name)?));
        }
        Some(package)
    } else {
        None
    };
    let mut staged = if new.is_some() {
        mkdirat(parent, &stage, Mode::RWXU)?;
        Some(Package::open(parent, &stage).map_err(|e| format!("{e}; inspect {stage}"))?)
    } else {
        None
    };
    let mut publish = || -> Result<(), Error> {
        if let (Some(content), Some(package)) = (new, &mut staged) {
            package.write(MARKER, &snapshot(content))?;
            package.write(DOCUMENT, content)?;
            package.verify(parent, &stage)?;
        }
        if let Some(package) = &previous {
            package.verify(parent, "stack")?;
        }
        if inspect(parent, "stack")?.as_deref() != old || inspect(parent, &stage)?.as_deref() != new
        {
            return Err("skill changed before installation".into());
        }
        let (from, to, flags) = match (old, new) {
            (None, Some(_)) => (stage.as_str(), "stack", RenameFlags::NOREPLACE),
            (Some(_), None) => ("stack", stage.as_str(), RenameFlags::NOREPLACE),
            _ => (stage.as_str(), "stack", RenameFlags::EXCHANGE),
        };
        renameat_with(parent, from, parent, to, flags)?;
        Ok(())
    };
    if let Err(e) = publish() {
        if let Some(package) = staged
            && let Err(cleanup) = package.cleanup(parent, &stage, None)
        {
            return Err(format!("{e}; {cleanup}; inspect {stage}").into());
        }
        return Err(e);
    }
    let finish = || -> Result<(), Error> {
        if let Some(package) = staged {
            package.verify(parent, "stack")?;
        }
        if inspect(parent, "stack")?.as_deref() != new {
            return Err("skill changed during installation".into());
        }
        if let Some(package) = previous {
            package.cleanup(parent, &stage, old)?;
        }
        Ok(())
    };
    finish().map_err(|e| format!("{e}; inspect stack and {stage} in the skills directory").into())
}

fn manage(action: Action, source: Option<&Path>) -> Result<&'static str, Error> {
    let home = PathBuf::from(env::var_os("HOME").ok_or("missing HOME")?);
    if !home.is_absolute() || home.is_symlink() {
        return Err("unsafe HOME".into());
    }
    let home = home.canonicalize()?;
    let base = File::open(&home)?;
    trusted(&base)?;
    base.try_lock()
        .map_err(|e| format!("cannot lock skill installation: {e}"))?;
    let mut copies = Vec::new();
    for root in ROOTS {
        let dir = parent(&home, &base, root, false)?;
        let old = dir
            .as_ref()
            .map(|d| inspect(d, "stack"))
            .transpose()
            .map_err(|e| format!("conflict in ~/{root}/skills/stack: {e}"))?
            .flatten();
        copies.push((root, dir, old));
    }
    if action != Action::Install && copies.iter().all(|(_, _, old)| old.is_none()) {
        return Ok("absent");
    }
    let downloaded;
    let content = if let Some(path) = source {
        let source = File::open(path)?;
        let skills = directory(&source, Path::new("skills"), false)?.ok_or("missing skills")?;
        let stack = directory(&skills, Path::new("stack"), false)?.ok_or("missing Stack skill")?;
        downloaded = read(&stack, DOCUMENT)?;
        &downloaded
    } else {
        CONTENT
    };
    if action == Action::Install {
        for (root, dir, _) in &mut copies {
            if dir.is_none() {
                *dir = parent(&home, &base, root, true)?;
            }
        }
    }
    if let (Some(a), Some(b)) = (&copies[0].1, &copies[1].1)
        && identity(a)? == identity(b)?
    {
        return Err("agent skill directories coincide".into());
    }
    let mut status = "installed";
    for (root, dir, old) in copies {
        if action != Action::Install && old.is_none() {
            status = "partial";
            continue;
        }
        if action == Action::Status {
            if old.as_deref() != Some(content) && status != "partial" {
                status = "outdated";
            }
            continue;
        }
        let new = (action != Action::Uninstall).then_some(content);
        if old.as_deref() != new {
            replace(&dir.ok_or("missing skills directory")?, old.as_deref(), new).map_err(|e| {
                format!("~/{root}/skills/stack: {e}; check stackq skill status and retry")
            })?;
        }
    }
    Ok(if action == Action::Uninstall {
        "absent"
    } else {
        status
    })
}

pub(super) fn refresh(source: Option<&Path>) -> Result<&'static str, Error> {
    manage(Action::Update, source)
}

pub(super) fn run(action: Action, json: bool) -> Result<(), Error> {
    let status = manage(action, None)?;
    let paths = ROOTS.map(|r| format!("~/{r}/skills/stack"));
    if json {
        println!("{}", serde_json::json!({"status":status,"paths":paths}));
    } else {
        println!("Stack skill: {status} ({})", paths.join(", "));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn preflight_failure_removes_stage_and_cleanup_rejects_replaced_directory() {
        let root = tempfile::tempdir().unwrap();
        let parent = File::open(root.path()).unwrap();
        fs::create_dir(root.path().join("stack")).unwrap();
        assert!(replace(&parent, None, Some(CONTENT)).is_err());
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
        let mut original = Package::open(&parent, "stack").unwrap();
        original.write(DOCUMENT, "original").unwrap();
        fs::rename(root.path().join("stack"), root.path().join("saved")).unwrap();
        fs::create_dir(root.path().join("stack")).unwrap();
        let foreign = root.path().join("stack/SKILL.md");
        fs::write(&foreign, "keep").unwrap();
        assert!(original.cleanup(&parent, "stack", None).is_err());
        assert_eq!(fs::read_to_string(foreign).unwrap(), "keep");
        assert_eq!(
            fs::read_to_string(root.path().join("saved/SKILL.md")).unwrap(),
            "original"
        );
    }

    #[test]
    fn edit_through_open_descriptor_preserves_displaced_skill() {
        let root = tempfile::tempdir().unwrap();
        let parent = File::open(root.path()).unwrap();
        fs::create_dir(root.path().join("stack")).unwrap();
        let mut package = Package::open(&parent, "stack").unwrap();
        package.write(MARKER, &snapshot(CONTENT)).unwrap();
        package.write(DOCUMENT, CONTENT).unwrap();
        let mut editor = File::options()
            .write(true)
            .open(root.path().join("stack/SKILL.md"))
            .unwrap();
        fs::rename(root.path().join("stack"), root.path().join("displaced")).unwrap();
        editor.set_len(0).unwrap();
        editor.write_all(b"edited").unwrap();
        assert!(
            package
                .cleanup(&parent, "displaced", Some(CONTENT))
                .is_err()
        );
        assert_eq!(
            fs::read_to_string(root.path().join("displaced/SKILL.md")).unwrap(),
            "edited"
        );
        assert!(root.path().join("displaced").join(MARKER).exists());
    }
}
