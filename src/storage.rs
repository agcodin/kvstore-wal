use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// The directory operations the store needs. They sit at the level of system
/// calls, so the order of write, fsync, rename and directory fsync is decided
/// in `store.rs` and the simulated disk in `sim.rs` can break any one of them.
pub trait Storage {
    type File: LogFile;
    /// Open the log for reading and appending, creating it if it is missing.
    fn open_log(&mut self) -> io::Result<Self::File>;
    /// Open an empty temp file next to the log.
    fn create_temp(&mut self) -> io::Result<Self::File>;
    /// Delete the temp file. It is not an error if there is none.
    fn remove_temp(&mut self) -> io::Result<()>;
    /// Atomically rename the temp file over the log. The new name is durable
    /// only after [`Storage::sync_dir`].
    fn rename_temp(&mut self) -> io::Result<()>;
    /// Make file creations and renames durable.
    fn sync_dir(&mut self) -> io::Result<()>;
}

/// One open file.
pub trait LogFile {
    /// Current length, including bytes not yet synced.
    fn size(&self) -> io::Result<u64>;
    /// Fill `buf` from `offset`. Fails if the file ends first.
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()>;
    /// Append at the end. May write a prefix of `data` and then fail.
    fn append(&mut self, data: &[u8]) -> io::Result<()>;
    /// Make everything written so far durable.
    fn sync(&mut self) -> io::Result<()>;
    /// Cut the file to `len` bytes.
    fn truncate(&mut self, len: u64) -> io::Result<()>;
}

pub struct FileStorage {
    path: PathBuf,
    /// Held for as long as this value lives. The kernel drops the lock when the
    /// process exits for any reason, so a crash never leaves a stale lock.
    _lock: File,
}

impl FileStorage {
    /// Open the log at `path`, creating it if needed. Fails with
    /// [`io::ErrorKind::ResourceBusy`] while another `FileStorage`, in this
    /// process or any other, has the same log open.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        let lock = lock(&path)?;
        Ok(Self { path, _lock: lock })
    }
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

fn tmp_path(path: &Path) -> PathBuf {
    with_suffix(path, ".compact.tmp")
}

/// Take the exclusive lock that guards the log at `path`.
///
/// The lock is on a separate file because compaction renames a new file over
/// the log, and a lock on the old one would then guard nothing. The lock file
/// is never deleted. Deleting it would let a process that has it open lock the
/// removed file while another creates and locks a new one.
fn lock(path: &Path) -> io::Result<File> {
    let lock_path = with_suffix(path, ".lock");
    let f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)?;
    match f.try_lock() {
        Ok(()) => Ok(f),
        Err(TryLockError::WouldBlock) => Err(io::Error::new(
            io::ErrorKind::ResourceBusy,
            format!(
                "{} is already open in another store (lock held on {})",
                path.display(),
                lock_path.display()
            ),
        )),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

fn open_append(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .open(path)
}

impl Storage for FileStorage {
    type File = File;

    fn open_log(&mut self) -> io::Result<File> {
        open_append(&self.path)
    }

    fn create_temp(&mut self) -> io::Result<File> {
        let f = open_append(&tmp_path(&self.path))?;
        f.set_len(0)?;
        Ok(f)
    }

    fn remove_temp(&mut self) -> io::Result<()> {
        match fs::remove_file(tmp_path(&self.path)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    fn rename_temp(&mut self) -> io::Result<()> {
        fs::rename(tmp_path(&self.path), &self.path)
    }

    fn sync_dir(&mut self) -> io::Result<()> {
        sync_parent(&self.path)
    }
}

/// Like [`fs::create_dir_all`], and makes each new directory's name durable.
pub fn create_dir_all(dir: &Path) -> io::Result<()> {
    if dir.as_os_str().is_empty() || dir.is_dir() {
        return Ok(());
    }
    if let Some(parent) = dir.parent() {
        create_dir_all(parent)?;
    }
    match fs::create_dir(dir) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => Err(e),
        _ => sync_parent(dir),
    }
}

/// fsync the directory that holds `path`.
fn sync_parent(path: &Path) -> io::Result<()> {
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    };
    File::open(dir)?.sync_all()
}

impl LogFile for File {
    fn size(&self) -> io::Result<u64> {
        Ok(self.metadata()?.len())
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        // Moving the cursor is harmless, since append mode ignores it.
        self.seek(SeekFrom::Start(offset))?;
        self.read_exact(buf)
    }

    fn append(&mut self, data: &[u8]) -> io::Result<()> {
        self.write_all(data)
    }

    fn sync(&mut self) -> io::Result<()> {
        self.sync_data()
    }

    fn truncate(&mut self, len: u64) -> io::Result<()> {
        self.set_len(len)
    }
}
