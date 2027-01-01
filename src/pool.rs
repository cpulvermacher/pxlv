//! A small worker pool with a *replaceable* priority queue.
//!
//! The UI calls [`Pool::set_jobs`] whenever the set of things it wants changes
//! (e.g. the user scrolled). Pending jobs that are no longer wanted are simply
//! dropped, so flinging through a million-entry grid only ever decodes what
//! ends up on screen. Jobs are identified by a `u64` key; a key that is being
//! processed, or whose result was not received yet, is not queued again.

use std::collections::{HashSet, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use crossbeam_channel::{Receiver, Sender};
use parking_lot::{Condvar, Mutex};

pub type Job<R> = Box<dyn FnOnce() -> R + Send>;

struct Inner<R> {
    jobs: VecDeque<(u64, Job<R>)>,
    /// Started, and the result not received yet.
    inflight: HashSet<u64>,
    shutdown: bool,
}

struct Shared<R> {
    q: Mutex<Inner<R>>,
    cv: Condvar,
}

pub struct Pool<R: Send + 'static> {
    shared: Arc<Shared<R>>,
    rx: Receiver<(u64, R)>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl<R: Send + 'static> Pool<R> {
    /// `nice`: niceness increment for the worker threads (Linux per-thread),
    /// so background work never competes with the UI thread.
    pub fn new(
        name: &str,
        threads: usize,
        nice: i32,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let shared = Arc::new(Shared {
            q: Mutex::new(Inner {
                jobs: VecDeque::new(),
                inflight: HashSet::new(),
                shutdown: false,
            }),
            cv: Condvar::new(),
        });
        let (tx, rx) = crossbeam_channel::unbounded();
        let notify = Arc::new(notify);
        let threads = (0..threads.max(1))
            .map(|i| {
                let shared = shared.clone();
                let tx: Sender<(u64, R)> = tx.clone();
                let notify = notify.clone();
                std::thread::Builder::new()
                    .name(format!("{name}-{i}"))
                    .spawn(move || {
                        if nice != 0 {
                            lower_priority(nice);
                        }
                        worker(&shared, &tx, &*notify)
                    })
                    .expect("spawn worker")
            })
            .collect();
        Pool {
            shared,
            rx,
            threads,
        }
    }

    /// Replace the pending queue. Jobs are run in the given order; keys that
    /// are in flight are skipped.
    pub fn set_jobs(&self, jobs: impl IntoIterator<Item = (u64, Job<R>)>) {
        let mut q = self.shared.q.lock();
        q.jobs.clear();
        for (k, j) in jobs {
            if !q.inflight.contains(&k) {
                q.jobs.push_back((k, j));
            }
        }
        let n = q.jobs.len();
        drop(q);
        if n > 0 {
            self.shared.cv.notify_all();
        }
    }

    /// The next result, if one is ready.
    pub fn try_recv(&self) -> Option<(u64, R)> {
        let (key, r) = self.rx.try_recv().ok()?;
        self.shared.q.lock().inflight.remove(&key);
        Some((key, r))
    }

    /// Results that were not received yet.
    pub fn ready(&self) -> usize {
        self.rx.len()
    }

    /// Jobs that are queued or running.
    pub fn pending(&self) -> usize {
        let q = self.shared.q.lock();
        (q.jobs.len() + q.inflight.len()).saturating_sub(self.rx.len())
    }
}

fn worker<R>(shared: &Shared<R>, tx: &Sender<(u64, R)>, notify: &(dyn Fn() + Send + Sync)) {
    loop {
        let (key, job) = {
            let mut q = shared.q.lock();
            loop {
                if q.shutdown {
                    return;
                }
                if let Some((k, j)) = q.jobs.pop_front() {
                    q.inflight.insert(k);
                    break (k, j);
                }
                shared.cv.wait(&mut q);
            }
        };
        match catch_unwind(AssertUnwindSafe(job)) {
            Ok(r) => {
                let _ = tx.send((key, r));
            }
            Err(_) => {
                shared.q.lock().inflight.remove(&key);
            }
        }
        notify();
    }
}

impl<R: Send + 'static> Drop for Pool<R> {
    fn drop(&mut self) {
        {
            let mut q = self.shared.q.lock();
            q.shutdown = true;
            q.jobs.clear();
        }
        self.shared.cv.notify_all();
        // Don't join: a worker may be in the middle of decoding a huge image,
        // and we don't want that to delay exit. Idle workers exit promptly.
        self.threads.clear();
    }
}

#[cfg(target_os = "linux")]
fn lower_priority(nice: i32) {
    // SAFETY: setpriority on the calling thread (tid).
    unsafe {
        let tid = libc::syscall(libc::SYS_gettid) as libc::id_t;
        libc::setpriority(libc::PRIO_PROCESS, tid, nice);
    }
}

/// No per-thread nice on macOS: the utility QoS class instead.
#[cfg(target_os = "macos")]
fn lower_priority(_nice: i32) {
    const QOS_CLASS_UTILITY: u32 = 0x11;
    unsafe extern "C" {
        fn pthread_set_qos_class_self_np(qos: u32, rel: i32) -> i32;
    }
    // SAFETY: applies to the calling thread only.
    unsafe { pthread_set_qos_class_self_np(QOS_CLASS_UTILITY, 0) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn results_not_received_yet_are_not_made_again() {
        let pool = Pool::new("test", 1, 0, || {});
        let job = |k: u64| (k, Box::new(move || k) as Job<u64>);
        let finish = || {
            let t = Instant::now();
            while pool.pending() > 0 {
                assert!(t.elapsed() < Duration::from_secs(20));
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        pool.set_jobs([job(1), job(2)]);
        finish();
        pool.set_jobs([job(1), job(2), job(3)]);
        finish();
        assert_eq!(pool.ready(), 3);
        assert_eq!(pool.try_recv(), Some((1, 1)));
        // Received, so it can be requested again.
        pool.set_jobs([job(1), job(2)]);
        finish();
        assert_eq!(pool.ready(), 3);
    }

    #[test]
    fn workers_survive_a_panic() {
        let pool = Pool::new("test", 1, 0, || {});
        pool.set_jobs([
            (1, Box::new(|| -> u64 { panic!("test") }) as Job<u64>),
            (2, Box::new(|| 2)),
        ]);
        let t = Instant::now();
        while pool.pending() > 0 {
            assert!(t.elapsed() < Duration::from_secs(20));
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(pool.try_recv(), Some((2, 2)));
    }
}
