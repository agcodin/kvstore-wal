//! Tests that need real processes: the lock between them, and what survives a
//! `kill -9` of the server.

use kvstore_wal::{FileStorage, Store};
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};

fn kvd(dir: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_kvd"));
    c.arg("--dir").arg(dir).args(["--addr", "127.0.0.1:0"]);
    c.stderr(Stdio::piped());
    c
}

struct Server {
    child: Child,
    conn: TcpStream,
    replies: BufReader<TcpStream>,
}

impl Server {
    fn start(dir: &Path) -> Server {
        Server::spawn(kvd(dir))
    }

    fn spawn(mut cmd: Command) -> Server {
        let mut child = cmd.spawn().unwrap();
        let mut log = Vec::new();
        for line in BufReader::new(child.stderr.take().unwrap()).lines() {
            let line = line.unwrap();
            if let Some(addr) = line.strip_prefix("listening on ") {
                let conn = TcpStream::connect(addr).unwrap();
                let replies = BufReader::new(conn.try_clone().unwrap());
                return Server {
                    child,
                    conn,
                    replies,
                };
            }
            log.push(line);
        }
        child.wait().unwrap();
        panic!("kvd exited before listening: {log:?}");
    }

    fn ask(&mut self, cmd: &str) -> String {
        writeln!(self.conn, "{cmd}").unwrap();
        let mut s = String::new();
        self.replies.read_line(&mut s).unwrap();
        s.trim_end().to_string()
    }
}

impl Drop for Server {
    /// SIGKILL on Unix, so the server gets no chance to clean up.
    fn drop(&mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }
}

#[test]
fn second_open_in_one_process_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wal.log");
    let mut s = Store::open(&path).unwrap();
    s.put(b"a", b"1").unwrap();

    // Stands for the temp file of a compaction the first store is running.
    let tmp = dir.path().join("wal.log.compact.tmp");
    std::fs::write(&tmp, b"in progress").unwrap();
    let e = FileStorage::open(&path).err().expect("second open refused");
    assert_eq!(e.kind(), ErrorKind::ResourceBusy);
    assert!(tmp.exists(), "a refused open must not touch any file");

    // Compaction swaps the log file, and the lock has to outlive that.
    s.compact().unwrap();
    assert!(FileStorage::open(&path).is_err());
    drop(s);
    assert_eq!(Store::open(&path).unwrap().get(b"a"), Some(&b"1"[..]));
}

#[test]
fn second_server_is_refused_until_the_first_is_killed() {
    let dir = tempfile::tempdir().unwrap();
    let mut first = Server::start(dir.path());
    assert_eq!(first.ask("PUT k v"), "OK");

    let out = kvd(dir.path()).output().unwrap();
    assert!(!out.status.success());
    let msg = String::from_utf8_lossy(&out.stderr);
    assert!(msg.contains("already open in another store"), "{msg}");

    assert_eq!(first.ask("GET k"), "VALUE v");
    drop(first);
    assert_eq!(Server::start(dir.path()).ask("GET k"), "VALUE v");
}

/// Kill the server while a client is writing. Every write it answered `OK`
/// must be there after a restart, and at most the one in flight may be extra.
#[test]
fn acknowledged_writes_survive_kill_9() {
    let dir = tempfile::tempdir().unwrap();
    let mut acked = 0u32;
    for round in 1..=5u64 {
        let mut s = Server::start(dir.path());
        for i in 0..acked {
            assert_eq!(s.ask(&format!("GET k{i}")), format!("VALUE {i}"));
        }
        // The previous round's unanswered write may have landed. Drop it.
        s.ask(&format!("DEL k{acked}"));
        assert_eq!(s.ask(&format!("GET k{}", acked + 1)), "NOT_FOUND");

        let pid = s.child.id().to_string();
        let killer = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(20 * round));
            Command::new("kill").args(["-9", &pid]).status().unwrap();
        });
        loop {
            let mut line = String::new();
            let sent = writeln!(s.conn, "PUT k{acked} {acked}").is_ok();
            if !sent || s.replies.read_line(&mut line).is_err() || line != "OK\n" {
                break;
            }
            acked += 1;
        }
        killer.join().unwrap();
    }
    assert!(acked > 0, "the kills came too early to test anything");
}

#[test]
fn server_refuses_a_corrupt_log_unless_told_to_discard() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Server::start(dir.path());
    for i in 0..10 {
        assert_eq!(s.ask(&format!("PUT k{i} value")), "OK");
    }
    drop(s);
    let log = dir.path().join("wal.log");
    let mut bytes = std::fs::read(&log).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 1;
    std::fs::write(&log, &bytes).unwrap();

    let out = kvd(dir.path()).output().unwrap();
    assert!(!out.status.success());
    let msg = String::from_utf8_lossy(&out.stderr);
    assert!(msg.contains("log is corrupt at byte 100 of 200"), "{msg}");
    assert_eq!(std::fs::read(&log).unwrap(), bytes);

    let mut discard = kvd(dir.path());
    discard.arg("--discard-after-corruption");
    let mut s = Server::spawn(discard);
    assert_eq!(s.ask("GET k4"), "VALUE value");
    assert_eq!(s.ask("GET k5"), "NOT_FOUND");
}
