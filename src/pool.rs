//! A small worker pool with a *replaceable* priority queue.
//!
//! The UI calls [`Pool::set_jobs`] whenever the set of things it wants changes
//! (e.g. the user scrolled). Pending jobs that are no longer wanted are simply
//! dropped, so flinging through a million-entry grid only ever decodes what
//! ends up on screen. Jobs are identified by a `u64` key; a key that is
//! already being processed is not queued again.

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;

use crossbeam_channel::{Receiver, Sender};
use parking_lot::{Condvar, Mutex};

pub type Job<R> = Box<dyn FnOnce() -> R + Send>;

struct Inner<R> {
    jobs: VecDeque<(u64, Job<R>)>,
    inflight: HashSet<u64>,
    shutdown: bool,
}

struct Shared<R> {
    q: Mutex<Inner<R>>,
    cv: Condvar,
}

pub struct Pool<R: Send + 'static> {
    shared: Arc<Shared<R>>,
    pub rx: Receiver<(u64, R)>,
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
    /// are currently in flight are skipped.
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

    pub fn pending(&self) -> usize {
        let q = self.shared.q.lock();
        q.jobs.len() + q.inflight.len()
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
        let r = job();
        // Send before clearing in-flight so the UI never sees a gap where the
        // key is neither in flight nor delivered.
        let _ = tx.send((key, r));
        shared.q.lock().inflight.remove(&key);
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
