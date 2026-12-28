//! Lifecycle of a running setup.sh installation, under setup.lock.
use super::{Error, same_file};
use rusqlite::{Connection, OpenFlags};
use rustix::process::{self, Pid, Signal};
use std::{
    env,
    fs::{self, File, Metadata},
    io::{Read, Write},
    net::SocketAddrV4,
    os::{
        fd::OwnedFd,
        unix::{
            fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
            net::UnixStream,
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

const TIMEOUT: Duration = Duration::from_secs(10);
const HANDSHAKE: &str = "STACKQ_UPDATE_STARTUP";

/// Keep startup SQL uncommitted until the updater has checked the bound
/// server and published its PID. EOF or timeout rolls back on connection close.
pub(crate) struct Startup(UnixStream);

fn expect(stream: &mut UnixStream, expected: u8) -> Result<(), Error> {
    let mut byte = [0];
    stream.read_exact(&mut byte)?;
    if byte[0] != expected {
        return Err("invalid startup handshake".into());
    }
    Ok(())
}

pub(crate) fn startup(db: &Connection) -> Result<Option<Startup>, Error> {
    if env::var_os(HANDSHAKE).is_none() {
        return Ok(None);
    }
    db.prepare("SELECT * FROM queue_tasks LIMIT 1")?
        .exists([])?;
    let mut socket = UnixStream::from(rustix::io::dup(std::io::stdin())?);
    socket.set_read_timeout(Some(TIMEOUT))?;
    socket.write_all(b"R")?;
    expect(&mut socket, b'C')?;
    Ok(Some(Startup(socket)))
}

impl Startup {
    pub(crate) fn committed(mut self) -> Result<(), Error> {
        self.0.write_all(b"K")?;
        Ok(())
    }
}

fn checked(path: &Path) -> Result<Option<Metadata>, Error> {
    match path.symlink_metadata() {
        Ok(m)
            if m.is_file()
                && m.nlink() == 1
                && m.uid() == process::geteuid().as_raw()
                && m.mode() & 0o022 == 0 =>
        {
            Ok(Some(m))
        }
        Ok(_) => Err(format!("unsafe server path: {}", path.display()).into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn required(path: &Path) -> Result<Metadata, Error> {
    checked(path)?.ok_or_else(|| format!("missing {}", path.display()).into())
}

fn alive(pid: Pid) -> Result<bool, Error> {
    match process::test_kill_process(pid) {
        Ok(()) => Ok(true),
        Err(rustix::io::Errno::SRCH) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

pub(super) struct Server {
    dir: PathBuf,
    addr: SocketAddrV4,
    pid: Pid,
    pidfile: Metadata,
    database: Metadata,
    log: Metadata,
    stopped: bool,
    backup: Option<PathBuf>,
}

impl Server {
    pub(super) fn find(dir: &Path, addr: SocketAddrV4) -> Result<Option<Self>, Error> {
        let marker = dir.join(".stackq-v1");
        required(&marker)?;
        if fs::read(&marker)? != b"stackq\n" {
            return Err("invalid setup marker".into());
        }
        let path = dir.join("server.pid");
        let Some(pidfile) = checked(&path)? else {
            return Ok(None);
        };
        let raw = fs::read_to_string(path)?;
        let pid = raw
            .trim_end()
            .parse::<i32>()
            .ok()
            .filter(|n| *n > 1)
            .and_then(Pid::from_raw)
            .ok_or("invalid server PID")?;
        if !alive(pid)? {
            return Ok(None);
        }
        // Preserve setup.sh's argv spelling even when HOME itself is an alias.
        let home = PathBuf::from(env::var_os("HOME").ok_or("missing HOME")?);
        let data = home.join(".local/share/stackq");
        if data.canonicalize()? != dir
            || fs::read_link(home.join(".local/bin/stackq"))? != data.join("stackq")
        {
            return Err("changed setup installation".into());
        }
        let server = Self {
            dir: data,
            addr,
            pid,
            pidfile,
            stopped: false,
            backup: None,
            database: required(&dir.join("stack.db"))?,
            log: required(&dir.join("server.log"))?,
        };
        server.check()?;
        server.identify()?;
        Ok(Some(server))
    }

    fn check(&self) -> Result<(), Error> {
        let dir = &self.dir;
        let marker = dir.join(".stackq-v1");
        required(&marker)?;
        let same = |name: &str, old: &Metadata| -> Result<bool, Error> {
            let new = required(&dir.join(name))?;
            Ok(new.dev() == old.dev() && new.ino() == old.ino())
        };
        if fs::read(marker)? != b"stackq\n"
            || !same_file(&dir.join("server.pid"), &self.pidfile)
            || !same("stack.db", &self.database)?
            || !same("server.log", &self.log)?
        {
            return Err("managed server files changed".into());
        }
        for suffix in ["-wal", "-shm", "-journal"] {
            checked(&dir.join(format!("stack.db{suffix}")))?;
        }
        Ok(())
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(self.dir.join("stackq"));
        if self.addr.port() != 7878 {
            cmd.arg("--port").arg(self.addr.port().to_string());
        }
        cmd.args(["serve", "--db"]).arg(self.dir.join("stack.db"));
        cmd
    }

    fn identify(&self) -> Result<(), Error> {
        let cmd = self.command();
        let argv = std::iter::once(cmd.get_program())
            .chain(cmd.get_args())
            .collect::<Vec<_>>();
        let pid = self.pid.as_raw_pid().to_string();
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::ffi::OsStrExt;
            let root = PathBuf::from("/proc").join(&pid);
            let args = argv
                .iter()
                .flat_map(|s| s.as_bytes().iter().copied().chain([0]))
                .collect::<Vec<_>>();
            if fs::read(root.join("cmdline"))? != args
                || root.metadata()?.uid() != process::geteuid().as_raw()
            {
                return Err("unrelated server PID".into());
            }
            let fd = root.join("fd");
            let files = fs::read_dir(&fd)?
                .filter_map(|f| f.ok()?.path().read_link().ok())
                .collect::<Vec<_>>();
            let log = self.dir.join("server.log").canonicalize()?;
            let address = format!("0100007F:{:04X}", self.addr.port());
            let listening = fs::read_to_string(root.join("net/tcp"))?
                .lines()
                .any(|line| {
                    let fields = line.split_whitespace().collect::<Vec<_>>();
                    fields.len() > 9
                        && fields[1] == address
                        && fields[3] == "0A"
                        && files.contains(&PathBuf::from(format!("socket:[{}]", fields[9])))
                });
            if listening
                && files.contains(&self.dir.join("stack.db").canonicalize()?)
                && fd.join("1").read_link()? == log
                && fd.join("2").read_link()? == log
            {
                return Ok(());
            }
        }
        #[cfg(target_os = "macos")]
        {
            let info = Command::new("/usr/sbin/lsof")
                .args(["-nP", "-a", "-p", &pid, "-FfnT"])
                .env_clear()
                .output()?;
            let files = String::from_utf8(info.stdout)?;
            let dir = self.dir.canonicalize()?;
            let log = dir.join("server.log");
            let socket = format!("n{}\nTST=LISTEN\n", self.addr);
            let ps = Command::new("/bin/ps")
                .args(["-ww", "-p", &pid, "-o", "uid=,command="])
                .env_clear()
                .output()?;
            let expected = argv
                .iter()
                .map(|s| s.to_string_lossy())
                .collect::<Vec<_>>()
                .join(" ");
            let output = String::from_utf8(ps.stdout)?;
            let owner = process::geteuid().as_raw().to_string();
            if ps.status.success()
                && output.trim_start().strip_prefix(&owner).is_some_and(|s| {
                    s.starts_with(' ') && s.trim_start() == format!("{expected}\n")
                })
                && info.status.success()
                && files.contains(&socket)
                && files.contains(&format!("\nn{}/stack.db\n", dir.display()))
                && [1, 2]
                    .iter()
                    .all(|fd| files.contains(&format!("\nf{fd}\nn{}\n", log.display())))
            {
                return Ok(());
            }
        }
        Err("cannot confirm setup.sh server PID, database, log and listening port".into())
    }

    fn stop(&mut self) -> Result<(), Error> {
        #[cfg(target_os = "linux")]
        let handle = process::pidfd_open(self.pid, process::PidfdFlags::empty())?;
        self.check()?;
        self.identify()?;
        #[cfg(target_os = "linux")]
        {
            use rustix::event::{PollFd, PollFlags, poll};
            process::pidfd_send_signal(&handle, Signal::TERM)?;
            // PID 1 in containers may leave the exited process as a zombie.
            let mut fds = [PollFd::new(&handle, PollFlags::IN)];
            poll(&mut fds, Some(&TIMEOUT.try_into()?))?;
            if !fds[0].revents().contains(PollFlags::IN) {
                return Err("server did not stop".into());
            }
        }
        #[cfg(target_os = "macos")]
        {
            process::kill_process(self.pid, Signal::TERM)?;
            let start = std::time::Instant::now();
            while alive(self.pid)? {
                if start.elapsed() >= TIMEOUT {
                    return Err("server did not stop".into());
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        self.stopped = true;
        Ok(())
    }

    fn snapshot(&self) -> Result<PathBuf, Error> {
        self.check()?;
        let temp = tempfile::Builder::new()
            .prefix("backup-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(&self.dir)?;
        let path = temp.path().join("stack.db");
        let db = Connection::open_with_flags(
            self.dir.join("stack.db"),
            OpenFlags::SQLITE_OPEN_READ_WRITE,
        )?;
        db.execute(
            "VACUUM INTO ?1",
            [path.to_str().ok_or("invalid backup path")?],
        )?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        let copy = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        if copy.query_row("PRAGMA quick_check", [], |row| row.get::<_, String>(0))? != "ok" {
            return Err("backup verification failed".into());
        }
        File::open(&path)?.sync_all()?;
        File::open(temp.path())?.sync_all()?;
        let _ = temp.keep();
        File::open(&self.dir)?.sync_all()?;
        Ok(path)
    }

    fn start(&mut self, path: &Path, expected: &Metadata) -> Result<(), Error> {
        self.check()?;
        if !same_file(path, expected) {
            return Err("installation changed before startup".into());
        }
        let mut pidfile = tempfile::NamedTempFile::new_in(&self.dir)?;
        let log = File::options()
            .append(true)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(self.dir.join("server.log"))?;
        let (mut channel, child) = UnixStream::pair()?;
        channel.set_read_timeout(Some(TIMEOUT))?;
        let mut cmd = self.command();
        cmd.env_clear()
            .env(HANDSHAKE, "1")
            .current_dir(&self.dir)
            .stdin(OwnedFd::from(child))
            .stdout(log.try_clone()?)
            .stderr(log);
        // The caller can hold inheritable descriptors (e.g. a job-slot lock).
        let fds = fs::read_dir("/dev/fd")?
            .map(|entry| Ok(entry?.file_name().to_string_lossy().parse::<i32>()?))
            .collect::<Result<Vec<_>, Error>>()?;
        // SAFETY: only async-signal-safe syscalls run after fork. The directory
        // fd or a temporary descriptor may have closed since enumeration, so
        // use raw fcntl and tolerate EBADF. Keep the child's stdio intact.
        unsafe {
            cmd.pre_exec(move || {
                for &fd in &fds {
                    if fd > 2 && libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) == -1 {
                        let error = std::io::Error::last_os_error();
                        if error.raw_os_error() != Some(libc::EBADF) {
                            return Err(error);
                        }
                    }
                }
                process::umask(rustix::fs::Mode::from_raw_mode(0o077));
                process::setsid()?;
                Ok(())
            });
        }
        let mut child = cmd.spawn()?;
        drop(cmd);
        let result = (|| -> Result<(), Error> {
            expect(&mut channel, b'R')?;
            self.check()?;
            if !same_file(path, expected) {
                return Err("installation changed during startup".into());
            }
            writeln!(pidfile, "{}", child.id())?;
            pidfile.as_file().sync_all()?;
            self.pidfile = pidfile.persist(self.dir.join("server.pid"))?.metadata()?;
            channel.write_all(b"C")?;
            expect(&mut channel, b'K')?;
            Ok(())
        })();
        if let Err(e) = result {
            let _ = child.kill();
            child.wait()?;
            return Err(format!("server startup failed: {e}; check server.log").into());
        }
        self.stopped = false;
        Ok(())
    }

    pub(super) fn upgrade(&mut self, path: &Path, expected: &Metadata) -> Result<PathBuf, Error> {
        self.stop()?;
        let backup = self.snapshot()?;
        self.backup = Some(backup.clone());
        self.start(path, expected)?;
        Ok(backup)
    }

    pub(super) fn recover(&mut self, path: &Path, original: &Metadata, error: Error) -> Error {
        if !self.stopped {
            return error;
        }
        // The 0.2.0 updater may already have discarded the running binary.
        // Never start its replacement against an unprotected database.
        let Some(backup) = &self.backup else {
            return format!(
                "backup failed: {error}; server stopped, back up manually before restarting"
            )
            .into();
        };
        let backup = backup.display().to_string();
        let outcome = match self.start(path, original) {
            Ok(()) => "previous executable restarted".to_string(),
            Err(e) => format!("could not restart previous executable: {e}"),
        };
        format!("{error}; {outcome}; backup: {backup}").into()
    }
}
