//! A simulated disk for crash testing.
//!
//! Every file has the contents a reader sees (`visible`, the page cache) and the
//! contents that would survive losing power now (`durable`), with the unsynced
//! writes and truncates in between. The directory is modelled the same way, so a
//! created or renamed file can come back under its old name if the directory was
//! never synced.
//!
//! On a power loss, unsynced file changes survive in one of two ways:
//!  * in order, as a prefix whose last write may be torn or garbled;
//!  * out of order, where each sector of each write is kept or lost on its own
//!    and the file length is decided separately. Sectors that fell inside the
//!    length but were lost read as zeros or as older data.
//!
//! Unsynced directory changes survive as a prefix or as any subset. A failed
//! `sync` keeps a random part of the data and forgets the rest, and a later
//! `sync` succeeds without writing it, which is what Linux does after a writeback
//! error. The page cache still shows the lost bytes, see [`SimDisk::cache_is_stale`].
//!
//! Not modelled: damage to data that was synced, misdirected or stale sectors,
//! and drives that acknowledge a flush without doing it.

use crate::storage::{LogFile, Storage};
use std::cell::RefCell;
use std::io;
use std::rc::Rc;

/// xorshift64*; enough for test scheduling and keeps the crate dependency free.
#[derive(Clone)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    /// Uniform in `0..n` (n > 0).
    pub fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }
    pub fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
}

/// How often the simulated disk did something interesting. A soak that reports
/// no failures means little if these are zero.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub power_losses: u64,
    pub process_restarts: u64,
    /// Power losses where bytes survived behind an unsynced write that did not.
    pub reordered: u64,
    /// Creations, renames and removals undone by a power loss.
    pub dir_changes_lost: u64,
    /// Failed calls that dropped unsynced data while the disk stayed up.
    pub failed_syncs: u64,
}

impl std::ops::AddAssign for Stats {
    fn add_assign(&mut self, o: Stats) {
        self.power_losses += o.power_losses;
        self.process_restarts += o.process_restarts;
        self.reordered += o.reordered;
        self.dir_changes_lost += o.dir_changes_lost;
        self.failed_syncs += o.failed_syncs;
    }
}

enum FileOp {
    Write { at: usize, data: Vec<u8> },
    Truncate(usize),
}

#[derive(Default)]
struct Inode {
    visible: Vec<u8>,
    durable: Vec<u8>,
    /// Changes in `visible` that no sync has covered, oldest first.
    pending: Vec<FileOp>,
}

fn write_at(buf: &mut Vec<u8>, at: usize, data: &[u8]) {
    if buf.len() < at + data.len() {
        buf.resize(at + data.len(), 0);
    }
    buf[at..at + data.len()].copy_from_slice(data);
}

impl Inode {
    fn append(&mut self, data: &[u8]) {
        let at = self.visible.len();
        self.visible.extend_from_slice(data);
        self.pending.push(FileOp::Write {
            at,
            data: data.to_vec(),
        });
    }

    fn truncate(&mut self, len: usize) {
        self.visible.resize(len, 0);
        self.pending.push(FileOp::Truncate(len));
    }

    fn sync(&mut self) {
        for op in self.pending.drain(..) {
            match op {
                FileOp::Write { at, data } => write_at(&mut self.durable, at, &data),
                FileOp::Truncate(len) => self.durable.resize(len, 0),
            }
        }
        // An earlier failed sync may have left `durable` short.
        self.durable.resize(self.visible.len(), 0);
    }

    /// Settle which unsynced changes reached the platter. Returns whether some
    /// bytes survived behind bytes that did not.
    fn settle(&mut self, rng: &mut Rng, sector: usize) -> bool {
        let ops = std::mem::take(&mut self.pending);
        if ops.is_empty() {
            return false;
        }
        if rng.chance(40) {
            let keep = rng.below(ops.len() + 1);
            for (i, op) in ops.iter().enumerate().take(keep + 1) {
                match op {
                    FileOp::Write { at, data } if i < keep => {
                        write_at(&mut self.durable, *at, data)
                    }
                    FileOp::Write { at, data } => {
                        let mut torn = data[..rng.below(data.len() + 1)].to_vec();
                        if !torn.is_empty() && rng.chance(30) {
                            let bad = 1 + rng.below(torn.len().min(8));
                            let from = torn.len() - bad;
                            torn[from..].fill_with(|| rng.next_u64() as u8);
                        }
                        write_at(&mut self.durable, *at, &torn);
                    }
                    FileOp::Truncate(len) if i < keep => self.durable.resize(*len, 0),
                    FileOp::Truncate(_) => {}
                }
            }
            return false;
        }

        // Length changes go through the journal in order. Data does not.
        let sized = rng.below(ops.len() + 1);
        let mut len = self.durable.len();
        let (mut lost, mut reordered) = (false, false);
        for (i, op) in ops.iter().enumerate() {
            match op {
                FileOp::Write { at, data } => {
                    if i < sized {
                        len = len.max(at + data.len());
                    }
                    let mut from = 0;
                    while from < data.len() {
                        let to = data.len().min(((at + from) / sector + 1) * sector - at);
                        if rng.chance(50) {
                            write_at(&mut self.durable, at + from, &data[from..to]);
                            reordered |= lost && at + from < len;
                        } else {
                            lost = true;
                        }
                        from = to;
                    }
                }
                FileOp::Truncate(n) if i < sized => {
                    self.durable.truncate(*n);
                    len = *n;
                }
                FileOp::Truncate(_) => {}
            }
        }
        self.durable.resize(len, 0);
        reordered
    }
}

/// Which file each name points to.
#[derive(Clone, Copy, Default)]
struct Names {
    log: Option<usize>,
    temp: Option<usize>,
}

#[derive(Clone, Copy)]
enum DirOp {
    CreateLog(usize),
    CreateTemp(usize),
    /// The temp file, whose inode is given, takes over the log's name.
    Rename(usize),
    RemoveTemp,
}

impl Names {
    fn apply(&mut self, op: DirOp) {
        match op {
            DirOp::CreateLog(i) => self.log = Some(i),
            DirOp::CreateTemp(i) => self.temp = Some(i),
            DirOp::Rename(i) => {
                self.log = Some(i);
                self.temp = None;
            }
            DirOp::RemoveTemp => self.temp = None,
        }
    }
}

struct Inner {
    files: Vec<Inode>,
    names: Names,
    durable_names: Names,
    pending_dir: Vec<DirOp>,
    sector: usize,
    dead: bool,
    /// Calls remaining before the machine or process dies in the middle of one.
    crash_in: Option<usize>,
    /// Calls remaining before calls start to fail, and how many then fail.
    fail_in: Option<(usize, usize)>,
    rng: Rng,
    stats: Stats,
}

enum Fault {
    None,
    Crash,
    Fail,
}

fn err(what: &str) -> io::Error {
    io::Error::other(what.to_string())
}

impl Inner {
    fn alive(&self) -> io::Result<()> {
        if self.dead {
            return Err(err("disk is dead"));
        }
        Ok(())
    }

    /// Count one call that changes the disk, and say whether it goes wrong.
    fn tick(&mut self) -> io::Result<Fault> {
        self.alive()?;
        match &mut self.crash_in {
            Some(0) => {
                self.crash_in = None;
                self.dead = true;
                return Ok(Fault::Crash);
            }
            Some(n) => *n -= 1,
            None => {}
        }
        match &mut self.fail_in {
            Some((0, left)) => {
                *left -= 1;
                if *left == 0 {
                    self.fail_in = None;
                }
                return Ok(Fault::Fail);
            }
            Some((n, _)) => *n -= 1,
            None => {}
        }
        Ok(Fault::None)
    }

    /// A directory change either happens or not. A crash may land on either
    /// side of it.
    fn dir_op(&mut self, op: DirOp) -> io::Result<()> {
        let fault = self.tick()?;
        if matches!(fault, Fault::None) || (matches!(fault, Fault::Crash) && self.rng.chance(50)) {
            self.names.apply(op);
            self.pending_dir.push(op);
        }
        fault.into_result()
    }

    fn new_file(&mut self) -> usize {
        self.files.push(Inode::default());
        self.files.len() - 1
    }

    fn disarm(&mut self) {
        self.dead = false;
        self.crash_in = None;
        self.fail_in = None;
    }
}

impl Fault {
    fn into_result(self) -> io::Result<()> {
        match self {
            Fault::None => Ok(()),
            Fault::Crash => Err(err("simulated crash")),
            Fault::Fail => Err(err("simulated i/o error")),
        }
    }
}

/// Clones share the same disk, so a test can keep one while a store owns another.
#[derive(Clone)]
pub struct SimDisk(Rc<RefCell<Inner>>);

/// An open file on a [`SimDisk`]. It follows the file, not the name.
pub struct SimFile {
    disk: Rc<RefCell<Inner>>,
    inode: usize,
}

impl SimDisk {
    pub fn new(seed: u64) -> Self {
        let mut rng = Rng::new(seed);
        SimDisk(Rc::new(RefCell::new(Inner {
            files: Vec::new(),
            names: Names::default(),
            durable_names: Names::default(),
            pending_dir: Vec::new(),
            // Small ones split the short records of a soak run across sectors.
            sector: [8, 32, 128, 512][rng.below(4)],
            dead: false,
            crash_in: None,
            fail_in: None,
            rng,
            stats: Stats::default(),
        })))
    }

    /// Die in the middle of a call, after `calls` more have gone through. Reads
    /// are not counted.
    pub fn crash_in(&self, calls: usize) {
        self.0.borrow_mut().crash_in = Some(calls);
    }

    /// Fail one call, after `calls` more have gone through, and stay up.
    pub fn fail_in(&self, calls: usize) {
        self.fail_burst(calls, 1);
    }

    /// Fail `count` calls in a row, after `calls` more have gone through.
    pub fn fail_burst(&self, calls: usize, count: usize) {
        assert!(count > 0);
        self.0.borrow_mut().fail_in = Some((calls, count));
    }

    pub fn is_dead(&self) -> bool {
        self.0.borrow().dead
    }

    pub fn stats(&self) -> Stats {
        self.0.borrow().stats
    }

    /// Whether the log's page cache holds bytes that a failed sync dropped, and
    /// that no later sync will write. A new process that reads the log now is
    /// misled, and only a power loss brings the truth back.
    pub fn cache_is_stale(&self) -> bool {
        let g = self.0.borrow();
        let Some(f) = g.names.log.map(|i| &g.files[i]) else {
            return false;
        };
        let mut synced = f.durable.clone();
        for op in &f.pending {
            match op {
                FileOp::Write { at, data } => write_at(&mut synced, *at, data),
                FileOp::Truncate(len) => synced.resize(*len, 0),
            }
        }
        synced != f.visible
    }

    /// Lose power and come back up with no armed faults.
    pub fn power_cycle(&self) {
        let mut guard = self.0.borrow_mut();
        let g = &mut *guard;
        g.disarm();
        g.stats.power_losses += 1;

        let ops = std::mem::take(&mut g.pending_dir);
        let in_order = g.rng.chance(50);
        let keep = g.rng.below(ops.len() + 1);
        for (i, op) in ops.into_iter().enumerate() {
            if if in_order { i < keep } else { g.rng.chance(50) } {
                g.durable_names.apply(op);
            } else {
                g.stats.dir_changes_lost += 1;
            }
        }
        g.names = g.durable_names;

        let mut reordered = false;
        for f in &mut g.files {
            reordered |= f.settle(&mut g.rng, g.sector);
            f.visible = f.durable.clone();
        }
        g.stats.reordered += reordered as u64;
    }

    /// The process died but the machine stayed up, so the page cache is intact
    /// and unsynced changes are still unsynced.
    pub fn restart_process(&self) {
        let mut g = self.0.borrow_mut();
        g.disarm();
        g.stats.process_restarts += 1;
    }
}

impl Storage for SimDisk {
    type File = SimFile;

    fn open_log(&mut self) -> io::Result<SimFile> {
        let mut g = self.0.borrow_mut();
        g.alive()?;
        let inode = match g.names.log {
            Some(i) => i,
            None => {
                let i = g.new_file();
                g.dir_op(DirOp::CreateLog(i))?;
                i
            }
        };
        Ok(SimFile {
            disk: Rc::clone(&self.0),
            inode,
        })
    }

    fn create_temp(&mut self) -> io::Result<SimFile> {
        let mut g = self.0.borrow_mut();
        g.alive()?;
        let inode = match g.names.temp {
            Some(i) => {
                g.files[i].truncate(0);
                i
            }
            None => {
                let i = g.new_file();
                g.dir_op(DirOp::CreateTemp(i))?;
                i
            }
        };
        Ok(SimFile {
            disk: Rc::clone(&self.0),
            inode,
        })
    }

    fn remove_temp(&mut self) -> io::Result<()> {
        let mut g = self.0.borrow_mut();
        g.alive()?;
        match g.names.temp {
            Some(_) => g.dir_op(DirOp::RemoveTemp),
            None => Ok(()),
        }
    }

    fn rename_temp(&mut self) -> io::Result<()> {
        let mut g = self.0.borrow_mut();
        g.alive()?;
        let i = g.names.temp.ok_or(io::ErrorKind::NotFound)?;
        g.dir_op(DirOp::Rename(i))
    }

    fn sync_dir(&mut self) -> io::Result<()> {
        let mut g = self.0.borrow_mut();
        // On failure the changes stay pending and may or may not survive.
        g.tick()?.into_result()?;
        for op in std::mem::take(&mut g.pending_dir) {
            g.durable_names.apply(op);
        }
        Ok(())
    }
}

impl LogFile for SimFile {
    fn size(&self) -> io::Result<u64> {
        let g = self.disk.borrow();
        g.alive()?;
        Ok(g.files[self.inode].visible.len() as u64)
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let g = self.disk.borrow();
        g.alive()?;
        let at = offset as usize;
        let src = g.files[self.inode]
            .visible
            .get(at..at + buf.len())
            .ok_or(io::ErrorKind::UnexpectedEof)?;
        buf.copy_from_slice(src);
        Ok(())
    }

    fn append(&mut self, data: &[u8]) -> io::Result<()> {
        let mut g = self.disk.borrow_mut();
        let fault = g.tick()?;
        let n = match fault {
            Fault::None => data.len(),
            _ => g.rng.below(data.len() + 1),
        };
        g.files[self.inode].append(&data[..n]);
        fault.into_result()
    }

    fn sync(&mut self) -> io::Result<()> {
        let mut guard = self.disk.borrow_mut();
        let g = &mut *guard;
        let fault = g.tick()?;
        let f = &mut g.files[self.inode];
        match fault {
            Fault::None => f.sync(),
            Fault::Crash => {}
            Fault::Fail => {
                f.settle(&mut g.rng, g.sector);
                g.stats.failed_syncs += 1;
            }
        }
        fault.into_result()
    }

    fn truncate(&mut self, len: u64) -> io::Result<()> {
        let mut g = self.disk.borrow_mut();
        let fault = g.tick()?;
        if matches!(fault, Fault::None) || (matches!(fault, Fault::Crash) && g.rng.chance(50)) {
            g.files[self.inode].truncate(len as usize);
        }
        fault.into_result()
    }
}
