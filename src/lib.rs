//! A small durable key-value store: an in-memory ordered index over an
//! append-only, checksummed write-ahead log.

mod reader;
pub mod record;
pub mod server;
pub mod sim;
pub mod soak;
pub mod storage;
pub mod store;

pub use storage::{FileStorage, LogFile, Storage};
pub use store::{Corruption, Error, OnCorruption, Options, Recovery, Result, Store, SyncPolicy};
