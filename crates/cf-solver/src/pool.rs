use crate::error::Error;
use crate::options::Options;
use crate::outcome::Outcome;
use std::sync::{Arc, Condvar, Mutex};

type Results = Arc<Mutex<Vec<Option<Result<Outcome, Error>>>>>;

pub fn solve_many(jobs: Vec<Options>, concurrency: usize) -> Vec<Result<Outcome, Error>> {
    let concurrency = concurrency.max(1);
    let total = jobs.len();
    let results: Results = Arc::new(Mutex::new((0..total).map(|_| None).collect()));
    let permits = Arc::new((Mutex::new(concurrency), Condvar::new()));
    let mut threads = Vec::with_capacity(total);
    for (index, options) in jobs.into_iter().enumerate() {
        acquire(&permits);
        let results = results.clone();
        let permits = permits.clone();
        let handle = std::thread::Builder::new()
            .name(format!("cf-solve-{index}"))
            .stack_size(16 * 1024 * 1024)
            .spawn(move || {
                let outcome = crate::solve(&options);
                results.lock().expect("results")[index] = Some(outcome);
                release(&permits);
            })
            .expect("solve thread");
        threads.push(handle);
    }
    for handle in threads {
        let _ = handle.join();
    }
    let mut taken = results.lock().expect("results");
    taken
        .iter_mut()
        .map(|slot| {
            slot.take().unwrap_or_else(|| {
                Err(Error::Unsolved {
                    elapsed: std::time::Duration::ZERO,
                    script_errors: vec!["solve thread panicked".into()],
                })
            })
        })
        .collect()
}

fn acquire(permits: &Arc<(Mutex<usize>, Condvar)>) {
    let (lock, signal) = &**permits;
    let mut free = lock.lock().expect("permits");
    while *free == 0 {
        free = signal.wait(free).expect("permits");
    }
    *free -= 1;
}

fn release(permits: &Arc<(Mutex<usize>, Condvar)>) {
    let (lock, signal) = &**permits;
    *lock.lock().expect("permits") += 1;
    signal.notify_one();
}
