use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::{
    Condvar, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::thread::{Builder, Scope, ScopedJoinHandle};
use std::time::Instant;

use super::{Pattern, SEED, Sample, Scheduling, Session, Workload, payload, verify_contents};

#[derive(Clone, Copy)]
pub struct Window {
    pub start: Instant,
    pub end: Instant,
}

#[derive(Default)]
struct Round {
    generation: usize,
    arrived: usize,
    committed: usize,
    cancelled: bool,
}

struct Gate {
    workers: usize,
    state: Mutex<Round>,
    changed: Condvar,
}

impl Gate {
    fn new(workers: usize) -> Self {
        Self {
            workers,
            state: Mutex::new(Round::default()),
            changed: Condvar::new(),
        }
    }

    fn wait(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.cancelled {
            return false;
        }
        let generation = state.generation;
        state.arrived += 1;
        if state.arrived == self.workers {
            state.arrived = 0;
            state.committed = 0;
            state.generation += 1;
            self.changed.notify_all();
            return true;
        }
        let state = self
            .changed
            .wait_while(state, |state| {
                !state.cancelled && state.generation == generation
            })
            .unwrap();
        !state.cancelled
    }

    fn cancel(&self) {
        self.state.lock().unwrap().cancelled = true;
        self.changed.notify_all();
    }

    fn written(&self, checkpoint: usize) {
        let mut state = self.state.lock().unwrap();
        state.committed += 1;
        if state.committed == checkpoint {
            self.changed.notify_all();
        }
    }

    fn wait_for_commits(&self, checkpoint: usize) -> bool {
        let state = self
            .changed
            .wait_while(self.state.lock().unwrap(), |state| {
                !state.cancelled && state.committed < checkpoint
            })
            .unwrap();
        !state.cancelled
    }
}

fn read_checkpoint(workload: Workload) -> usize {
    workload.writers.div_ceil(4)
}

fn spawn<'scope, 'env, T: Send + 'scope>(
    scope: &'scope Scope<'scope, 'env>,
    gate: &'scope Gate,
    name: String,
    job: impl FnOnce() -> T + Send + 'scope,
) -> ScopedJoinHandle<'scope, T> {
    Builder::new()
        .name(name)
        .stack_size(512 * 1024)
        .spawn_scoped(scope, move || match catch_unwind(AssertUnwindSafe(job)) {
            Ok(result) => result,
            Err(error) => {
                gate.cancel();
                resume_unwind(error);
            }
        })
        .unwrap_or_else(|error| {
            gate.cancel();
            panic!("could not start worker: {error}");
        })
}

fn first_key(workload: Workload, writer: usize, round: usize) -> i64 {
    let batch = if workload.pattern == Pattern::Free {
        writer * workload.batches + round
    } else {
        round * workload.writers + writer
    };
    SEED + 1 + (batch * workload.batch_size) as i64
}

#[derive(Default)]
struct WriterReport {
    samples: Vec<Window>,
    retries: u64,
    queue_waits: u64,
}

#[derive(Default)]
struct ReaderReport {
    samples: Vec<Window>,
    absent: usize,
    confirmed: usize,
    unconfirmed_visible: usize,
    current_visible: usize,
}

fn writer(
    session: &mut impl Session,
    workload: Workload,
    id: usize,
    gate: &Gate,
    commits: &AtomicUsize,
    admission: Option<&Mutex<()>>,
) -> WriterReport {
    let mut report = WriterReport {
        samples: Vec::with_capacity(workload.batches),
        ..WriterReport::default()
    };
    for round in 0..workload.batches {
        if (round == 0 || workload.pattern != Pattern::Free) && !gate.wait() {
            break;
        }
        let start = Instant::now();
        {
            let _guard = admission.map(|lock| lock.lock().unwrap());
            report.retries += session.write(first_key(workload, id, round), workload.batch_size);
        }
        let end = Instant::now();
        if workload.pattern != Pattern::Free {
            commits.store(round + 1, Ordering::Release);
            gate.written(read_checkpoint(workload));
        }
        report.samples.push(Window { start, end });
    }
    report.queue_waits = session.queue_waits();
    report
}

fn reader(
    session: &mut impl Session,
    workload: Workload,
    id: usize,
    gate: &Gate,
    commits: &[AtomicUsize],
) -> ReaderReport {
    let mut report = ReaderReport {
        samples: Vec::with_capacity(workload.reads * workload.read_rounds()),
        ..ReaderReport::default()
    };
    for round in 0..workload.read_rounds() {
        if !gate.wait() {
            break;
        }
        for probe in 0..workload.reads {
            // Probe before and after the first quarter of the writes are acknowledged.
            if workload.pattern != Pattern::Free
                && workload.reads > 1
                && probe == workload.reads / 2
                && !gate.wait_for_commits(read_checkpoint(workload))
            {
                return report;
            }
            if workload.pattern == Pattern::Free || probe % 4 == 0 {
                let key = 1 + ((id * 23 + round * 37 + probe * 109) % SEED as usize) as i64;
                let start = Instant::now();
                let value = session.read(key);
                let end = Instant::now();
                assert_eq!(value, payload(key));
                report.samples.push(Window { start, end });
            } else if workload.pattern == Pattern::Fixed {
                // All probes return exactly the same rows regardless of which writer won the race.
                let target = (id + probe * 17 + round * 31) % workload.writers;
                let first = if round == 0 {
                    1 + (target % (SEED as usize - workload.batch_size + 1)) as i64
                } else {
                    first_key(workload, target, round - 1)
                };
                let start = Instant::now();
                let visible = session.read_batch(first, workload.batch_size);
                let end = Instant::now();
                assert!(visible, "missing committed range at {first}");
                report.confirmed += 1;
                report.samples.push(Window { start, end });
            } else {
                let target = (id + probe * 17 + round * 31) % workload.writers;
                let published = commits[target].load(Ordering::Acquire);
                let target_round = if probe % 4 == 2 && published <= round {
                    round.saturating_sub(1)
                } else {
                    round
                };
                let confirmed = published > target_round;
                let first = first_key(workload, target, target_round);
                let start = Instant::now();
                let visible = session.read_batch(first, workload.batch_size);
                let end = Instant::now();
                if confirmed {
                    assert!(
                        visible,
                        "acknowledged rows from writer {target}, round {target_round} disappeared"
                    );
                    report.confirmed += 1;
                } else if visible {
                    report.unconfirmed_visible += 1;
                } else {
                    report.absent += 1;
                }
                report.current_visible += usize::from(visible && target_round == round);
                report.samples.push(Window { start, end });
            }
        }
    }
    report
}

fn merge_windows(writes: &[Window]) -> Vec<Window> {
    let mut sorted = writes.to_vec();
    sorted.sort_unstable_by_key(|window| window.start);
    let mut merged: Vec<Window> = Vec::new();
    for window in sorted {
        if let Some(last) = merged.last_mut().filter(|last| window.start <= last.end) {
            last.end = last.end.max(window.end);
        } else {
            merged.push(window);
        }
    }
    merged
}

fn overlaps(reads: &[Window], merged_writes: &[Window]) -> usize {
    reads
        .iter()
        .filter(|read| {
            let index = merged_writes.partition_point(|write| write.end <= read.start);
            merged_writes
                .get(index)
                .is_some_and(|write| write.start < read.end)
        })
        .count()
}

/// Sync windows are sequential and in call order. Only completed read requests count.
pub fn reads_inside_wal_sync(reads: &[Window], syncs: &[Window]) -> usize {
    reads
        .iter()
        .filter(|read| {
            let index = syncs.partition_point(|sync| sync.end <= read.start);
            syncs
                .get(index)
                .is_some_and(|sync| sync.start <= read.start && read.end <= sync.end)
        })
        .count()
}

fn mixed_peaks(writes: &[Window], reads: &[Window]) -> (usize, usize) {
    let mut events = Vec::with_capacity((writes.len() + reads.len()) * 2);
    for (role, windows) in [writes, reads].into_iter().enumerate() {
        for window in windows.iter().filter(|window| window.start < window.end) {
            events.push((window.start, true, role));
            events.push((window.end, false, role));
        }
    }
    events.sort_unstable();
    let mut current = [0; 2];
    let mut peak = [0; 2];
    for (_, started, role) in events {
        if started {
            current[role] += 1;
            if current[0] != 0 && current[1] != 0 {
                peak[0] = peak[0].max(current[0]);
                peak[1] = peak[1].max(current[1]);
            }
        } else {
            current[role] -= 1;
        }
    }
    (peak[0], peak[1])
}

pub fn run<S: Session>(
    workload: Workload,
    single_writer: bool,
    new_session: impl Fn() -> S,
) -> (Sample, Vec<Window>) {
    let mut verify = new_session();
    let mut writers: Vec<_> = (0..workload.writers).map(|_| new_session()).collect();
    let mut readers: Vec<_> = (0..workload.readers).map(|_| new_session()).collect();
    let serial = workload.scheduling == Scheduling::Serial
        || (workload.scheduling == Scheduling::Adaptive && single_writer);
    let admission = serial.then(|| Mutex::new(()));
    let commits: Vec<_> = (0..workload.writers).map(|_| AtomicUsize::new(0)).collect();
    let gate = Gate::new(workload.writers + workload.readers);
    let (writers, readers) = std::thread::scope(|scope| {
        let mut write_threads = Vec::new();
        let mut read_threads = Vec::new();
        for (id, (session, commit)) in writers.iter_mut().zip(&commits).enumerate() {
            let gate = &gate;
            let admission = admission.as_ref();
            write_threads.push(spawn(scope, gate, format!("writer-{id}"), move || {
                writer(session, workload, id, gate, commit, admission)
            }));
        }
        for (id, session) in readers.iter_mut().enumerate() {
            let gate = &gate;
            let commits = &commits;
            read_threads.push(spawn(scope, gate, format!("reader-{id}"), move || {
                reader(session, workload, id, gate, commits)
            }));
        }
        let writers: Vec<_> = write_threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect();
        let readers: Vec<_> = read_threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect();
        (writers, readers)
    });

    let mut write = WriterReport::default();
    for writer in writers {
        assert_eq!(writer.samples.len(), workload.batches);
        write.samples.extend(writer.samples);
        write.retries += writer.retries;
        write.queue_waits += writer.queue_waits;
    }
    let mut read = ReaderReport::default();
    for reader in readers {
        assert_eq!(
            reader.samples.len(),
            workload.read_rounds() * workload.reads
        );
        read.samples.extend(reader.samples);
        read.absent += reader.absent;
        read.confirmed += reader.confirmed;
        read.unconfirmed_visible += reader.unconfirmed_visible;
        read.current_visible += reader.current_visible;
    }

    let overlap = overlaps(&read.samples, &merge_windows(&write.samples));
    let (peak_writes, peak_reads) = mixed_peaks(&write.samples, &read.samples);
    if workload.pattern == Pattern::Mixed && workload.batches > 1 && workload.reads >= 3 {
        assert!(
            read.confirmed != 0,
            "mixed workload did not verify any acknowledged writes"
        );
    }
    verify_contents(&mut verify, workload);
    let mut sample = Sample::measure(workload, &write.samples, &read.samples);
    sample.overlap = overlap;
    sample.retries = write.retries;
    sample.queue_waits = write.queue_waits;
    sample.returned = read.samples.len() - read.absent - read.confirmed - read.unconfirmed_visible
        + (read.confirmed + read.unconfirmed_visible) * workload.batch_size;
    println!(
        "  overlap {overlap}/{} reads, peaks {peak_writes} writes and {peak_reads} reads while the other role was active | retries {}, queue waits {}",
        read.samples.len(),
        write.retries,
        write.queue_waits,
    );
    println!(
        "  batch checks: {} acknowledged, {} complete before acknowledgement was observed, {} absent; {} visible from the current round; final row count {} verified",
        read.confirmed,
        read.unconfirmed_visible,
        read.absent,
        read.current_visible,
        workload.expected_rows(),
    );
    (sample, read.samples)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn overlap_separates_write_requests_from_wal_syncs() {
        let origin = Instant::now();
        let sample = |start, end| Window {
            start: origin + Duration::from_micros(start),
            end: origin + Duration::from_micros(end),
        };
        let writes = [sample(10, 50), sample(25, 55), sample(64, 90)];
        let reads = [
            sample(1, 10),
            sample(18, 26),
            sample(22, 31),
            sample(51, 68),
            sample(90, 99),
        ];
        let syncs = [sample(17, 27), sample(70, 80)];
        assert_eq!(overlaps(&reads, &merge_windows(&writes)), 3);
        assert_eq!(reads_inside_wal_sync(&reads, &syncs), 1);
        assert_eq!(mixed_peaks(&writes, &reads), (2, 2));
    }
}
