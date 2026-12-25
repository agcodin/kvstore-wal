use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// The minimal file operations the store needs. Keeping this small lets the
/// soak test swap in a simulated disk that can crash and fail on demand.
pub trait Storage {
    /// Everything currently in the log, including bytes not yet synced.
    fn read_all(&mut self) -> io::Result<Vec<u8>>;
    /// Append at the end of the log. May write a prefix of `data` and then fail.
    fn append(&mut self, data: &[u8]) -> io::Result<()>;
    /// Make everything appended so far durable.
    fn sync(&mut self) -> io::Result<()>;
    /// Cut the log to `len` bytes.
    fn truncate(&mut self, len: u64) -> io::Result<()>;
    /// Atomically and durably replace the whole log with `data`. On failure the
    /// old contents must still be intact.
    fn replace(&mut self, data: &[u8]) -> io::Result<()>;
}

pub struct FileStorage {
    path: PathBuf,
    file: File,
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
        // Before touching anything else. The temp file below may belong to a
        // compaction that the lock holder is running right now.
        let lock = lock(&path)?;
        // A compaction that crashed before its rename leaves this behind.
        let _ = fs::remove_file(tmp_path(&path));
        let file = open_log(&path)?;
        Ok(Self {
            path,
            file,
            _lock: lock,
        })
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

fn open_log(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .open(path)
}

impl Storage for FileStorage {
    fn read_all(&mut self) -> io::Result<Vec<u8>> {
        self.file.seek(SeekFrom::Start(0))?;
        let mut v = Vec::new();
        self.file.read_to_end(&mut v)?;
        Ok(v)
    }

    fn append(&mut self, data: &[u8]) -> io::Result<()> {
        self.file.write_all(data)
    }

    fn sync(&mut self) -> io::Result<()> {
        self.file.sync_data()
    }

    fn truncate(&mut self, len: u64) -> io::Result<()> {
        self.file.set_len(len)
    }

    fn replace(&mut self, data: &[u8]) -> io::Result<()> {
        let tmp = tmp_path(&self.path);
        {
            let mut f = File::create(&tmp)?;
            f.write_all(data)?;
            f.sync_all()?;
        }
        fs::rename(&tmp, &self.path)?;
        if let Some(dir) = self.path.parent() {
            let dir = if dir.as_os_str().is_empty() {
                Path::new(".")
            } else {
                dir
            };
            File::open(dir)?.sync_all()?;
        }
        self.file = open_log(&self.path)?;
        Ok(())
    }
}
