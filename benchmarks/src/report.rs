use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::time::Duration;

use super::{Workload, mixed::Window};

#[derive(Default)]
pub struct Sample {
    elapsed: Duration,
    write_us: [f64; 3],
    read_us: [f64; 3],
    pub checkpoint: Duration,
    pub retries: u64,
    pub queue_waits: u64,
    pub overlap: usize,
    pub returned: usize,
    pub groups: usize,
    pub inside_sync: usize,
}

pub(crate) fn latencies(windows: &[Window]) -> [f64; 3] {
    if windows.is_empty() {
        return [0.0; 3];
    }
    let mut times: Vec<_> = windows.iter().map(|w| w.end - w.start).collect();
    times.sort_unstable();
    [50, 95, 99].map(|rank| times[(times.len() * rank).div_ceil(100) - 1].as_secs_f64() * 1e6)
}

impl Sample {
    pub fn measure(workload: Workload, writes: &[Window], reads: &[Window]) -> Self {
        assert_eq!(writes.len(), workload.writers * workload.batches);
        assert_eq!(
            reads.len(),
            workload.readers * workload.read_rounds() * workload.reads
        );
        let all = writes.iter().chain(reads);
        let start = all.clone().map(|window| window.start).min().unwrap();
        let end = all.map(|window| window.end).max().unwrap();
        assert!(
            end > start,
            "increase the workload to exceed timer resolution"
        );
        Self {
            elapsed: end - start,
            write_us: latencies(writes),
            read_us: latencies(reads),
            ..Self::default()
        }
    }

    fn metrics(&self, load: Workload) -> [f64; 5] {
        let seconds = self.elapsed.as_secs_f64();
        [
            (load.writers * load.batches * load.batch_size) as f64 / seconds,
            (load.readers * load.read_rounds() * load.reads) as f64 / seconds,
            self.write_us[2],
            self.read_us[2],
            self.checkpoint.as_secs_f64() * 1e3,
        ]
    }
}

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_unstable_by(f64::total_cmp);
    (values[(values.len() - 1) / 2] + values[values.len() / 2]) / 2.0
}

pub(crate) fn repetitions(name: &str, default: usize) -> usize {
    std::env::var(name).map_or(default, |value| {
        value.parse().expect("expected a nonnegative integer")
    })
}

pub fn compare(base: &Path, backend: &str, load: Workload) {
    type Driver = fn(&Path, Workload) -> Sample;
    let drivers: &[(&str, Driver)] = &[
        ("krylite", super::bench_krylite),
        ("sqlite", super::bench_sqlite),
        #[cfg(any(feature = "turso", feature = "turso-preview"))]
        ("turso", |path, load| {
            super::turso_bench::bench(path, load, false)
        }),
        #[cfg(any(feature = "turso", feature = "turso-preview"))]
        ("turso-mvcc", |path, load| {
            super::turso_bench::bench(path, load, true)
        }),
    ];
    let engines: Vec<_> = drivers
        .iter()
        .copied()
        .filter(|(name, _)| backend == "all" || *name == backend)
        .collect();
    assert!(
        !engines.is_empty(),
        "unknown or disabled backend (Turso requires --features turso or turso-preview)"
    );
    let trials = repetitions("KRYLITE_TRIALS", 1);
    let warmups = repetitions("KRYLITE_WARMUPS", 0);
    assert!(trials > 0);
    let mut results = vec![Vec::new(); engines.len()];
    let mut output = std::env::var_os("KRYLITE_RESULTS")
        .map(|path| File::create_new(path).expect("use a new CSV path"));
    if let Some(out) = &mut output {
        writeln!(out, "engine,pattern,scheduling,writers,readers,batches,batch_size,reads,trial,position,elapsed_ns,checkpoint_ns,write_p50_us,write_p95_us,write_p99_us,read_p50_us,read_p95_us,read_p99_us,returned_rows,overlap,retries,queue_waits,krylite_groups,krylite_inside_sync").unwrap();
    }
    let turso_build = if cfg!(feature = "turso") {
        "stable"
    } else if cfg!(feature = "turso-preview") {
        "prerelease"
    } else {
        "disabled"
    };
    println!(
        "Krylite benchmark {}, {:?} {:?}, SQLite {}, Turso {turso_build}, {warmups} warm-ups, {trials} measured trials",
        env!("CARGO_PKG_VERSION"),
        load.pattern,
        load.scheduling,
        crate::sqlite_baseline::version()
    );
    let mut expected_returned = None;
    for iteration in 0..warmups.checked_add(trials).unwrap() {
        let trial = (iteration + 1).saturating_sub(warmups);
        for position in 0..engines.len() {
            let index = (position + iteration) % engines.len();
            let (name, run) = engines[index];
            println!("{name}, trial {trial} (0 = warm-up)");
            let dir = crate::support::ScratchDir::under(base).unwrap();
            let sample = run(&dir.path().join(name), load);
            if load.pattern != super::Pattern::Mixed {
                assert_eq!(
                    *expected_returned.get_or_insert(sample.returned),
                    sample.returned
                );
            }
            let [rows, queries, write, read, checkpoint] = sample.metrics(load);
            println!(
                "  {rows:.0} rows/s, {queries:.0} queries/s, write/read p99 {write:.1}/{read:.1} us, checkpoint {checkpoint:.3} ms, {} returned rows",
                sample.returned
            );
            if name == "krylite" {
                println!("  {} reads inside Krylite WAL sync", sample.inside_sync);
            }
            if trial == 0 {
                continue;
            }
            results[index].push(sample.metrics(load));
            if let Some(out) = &mut output {
                let [w50, w95, w99] = sample.write_us;
                let [r50, r95, r99] = sample.read_us;
                writeln!(out, "{name},{:?},{:?},{},{},{},{},{},{trial},{},{},{},{w50:.3},{w95:.3},{w99:.3},{r50:.3},{r95:.3},{r99:.3},{},{},{},{},{},{}",
                    load.pattern, load.scheduling, load.writers, load.readers, load.batches, load.batch_size, load.reads, position + 1,
                    sample.elapsed.as_nanos(), sample.checkpoint.as_nanos(), sample.returned, sample.overlap, sample.retries, sample.queue_waits, sample.groups, sample.inside_sync).unwrap();
            }
        }
    }
    for ((name, _), samples) in engines.iter().zip(results) {
        let [rows, queries, write, read, checkpoint] =
            core::array::from_fn(|i| median(samples.iter().map(|sample| sample[i]).collect()));
        println!(
            "{name} median ({trials}) | {rows:.0} rows/s | {queries:.0} queries/s | write/read p99 {write:.1}/{read:.1} us | checkpoint {checkpoint:.3} ms"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Pattern, Scheduling};
    use std::time::Instant;

    #[test]
    fn throughput_includes_waits_between_requests_and_the_slower_role() {
        let load = Workload {
            writers: 1,
            readers: 1,
            batches: 1,
            batch_size: 8,
            reads: 2,
            pattern: Pattern::Fixed,
            scheduling: Scheduling::Serial,
        };
        let origin = Instant::now();
        let window = |start, end| Window {
            start: origin + Duration::from_millis(start),
            end: origin + Duration::from_millis(end),
        };
        let sample = Sample::measure(
            load,
            &[window(15, 1015)],
            &[window(5, 6), window(1900, 2005)],
        );
        assert_eq!(
            sample.metrics(load),
            [4.0, 1.0, 1_000_000.0, 105_000.0, 0.0]
        );
        assert_eq!(median(vec![7.0, 1.0, 3.0, 99.0]), 5.0);
    }
}
