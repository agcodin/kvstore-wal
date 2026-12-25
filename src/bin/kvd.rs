use kvstore_wal::{server, storage, Error, FileStorage, OnCorruption, Options, Store};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

fn main() {
    let mut dir = PathBuf::from("data");
    let mut addr = "127.0.0.1:7878".to_string();
    let mut opts = Options::default();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        if a == "--discard-after-corruption" {
            opts.on_corruption = OnCorruption::DiscardTail;
            continue;
        }
        match (a.as_str(), args.next()) {
            ("--dir", Some(v)) => dir = v.into(),
            ("--addr", Some(v)) => addr = v,
            _ => {
                eprintln!("usage: kvd [--dir DIR] [--addr HOST:PORT] [--discard-after-corruption]");
                std::process::exit(2);
            }
        }
    }
    storage::create_dir_all(&dir).expect("create data dir");
    let path = dir.join("wal.log");
    let store = FileStorage::open(&path).map_err(Error::from);
    let store = store.and_then(|s| Store::open_with(s, opts));
    let store = store.unwrap_or_else(|e| {
        eprintln!("kvd: cannot open store: {e}");
        if let Error::Corrupt(c) = e {
            eprintln!(
                "kvd: the log has not been changed. Copy {} somewhere safe first. After that, \
                 --discard-after-corruption opens it with the {} bytes before the damage and \
                 deletes the rest.",
                path.display(),
                c.offset
            );
        }
        std::process::exit(1);
    });
    let r = store.recovery();
    eprintln!(
        "recovered {} records ({} bytes), discarded {} bytes",
        r.records, r.valid_bytes, r.discarded_bytes
    );
    if let Some(c) = &r.corruption {
        eprintln!("warning: {c}. Those records are gone");
    }
    let listener = TcpListener::bind(&addr).expect("bind");
    // The bound address, so `--addr 127.0.0.1:0` tells you which port it got.
    eprintln!(
        "listening on {}",
        listener.local_addr().expect("local addr")
    );
    server::serve(listener, Arc::new(Mutex::new(store))).expect("serve");
}
