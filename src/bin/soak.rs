use kvstore_wal::sim::Stats;
use kvstore_wal::{soak, SyncPolicy};
use std::time::Instant;

fn main() {
    let mut iterations = 10_000u64;
    let mut start = 0u64;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match (a.as_str(), args.next().and_then(|v| v.parse::<u64>().ok())) {
            ("--iterations", Some(v)) => iterations = v,
            ("--start-seed", Some(v)) => start = v,
            ("--seed", Some(v)) => {
                // Replay a single seed.
                match soak::run_one(v) {
                    Ok(_) => println!("seed {v}: ok"),
                    Err(e) => {
                        println!("seed {v}: FAIL {e}");
                        std::process::exit(1);
                    }
                }
                return;
            }
            _ => {
                eprintln!("usage: soak [--iterations N] [--start-seed S] | --seed S");
                std::process::exit(2);
            }
        }
    }
    let t = Instant::now();
    let mut failures: Vec<String> = Vec::new();
    let mut stats = Stats::default();
    let mut bad = [0u64; 2];
    for seed in start..start + iterations {
        for (i, sync) in [SyncPolicy::Always, SyncPolicy::Manual]
            .into_iter()
            .enumerate()
        {
            match soak::run(seed, sync) {
                Ok(s) => stats += s,
                Err(e) => {
                    bad[i] += 1;
                    if failures.len() < 5 {
                        failures.push(format!("seed {seed} {sync:?}: {e}"));
                    }
                }
            }
        }
    }
    println!(
        "{iterations} seeds, failures: {} with SyncPolicy::Always, {} with Manual ({:.1}s)",
        bad[0],
        bad[1],
        t.elapsed().as_secs_f64()
    );
    println!("clean runs went through {stats:?}");
    for f in &failures {
        println!("  {f}");
    }
    if !failures.is_empty() {
        std::process::exit(1);
    }
}
