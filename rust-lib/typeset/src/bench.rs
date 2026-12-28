//! Work that may never end is done on a bench: a thread of its own, waited for only so long. A
//! thread cannot be stopped, so one that is given up on goes on by itself until it is done, or
//! until the process ends (`serve`).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

/// How many are at work, those given up on too.
static WORKING: AtomicUsize = AtomicUsize::new(0);
/// Typst goes as deep as a document nests.
const STACK: usize = 64 << 20;

type Job = Box<dyn FnOnce() + Send>;

#[derive(Default)]
pub(crate) struct Bench(Option<Sender<Job>>);

/// Something being done.
pub(crate) struct Work<T> {
    done: Receiver<T>,
    pub since: Instant,
}

pub(crate) enum Wait<T> {
    Done(T),
    NotYet,
    /// It broke down, and will not be.
    Never,
}

pub(crate) fn working() -> usize {
    WORKING.load(Ordering::Relaxed)
}

impl Bench {
    pub fn start<T: Send + 'static>(&mut self, work: impl FnOnce() -> T + Send + 'static) -> Work<T> {
        struct AtWork;
        impl Drop for AtWork {
            fn drop(&mut self) {
                WORKING.fetch_sub(1, Ordering::Relaxed);
            }
        }
        WORKING.fetch_add(1, Ordering::Relaxed);
        let at_work = AtWork;
        let (say, done) = channel();
        let mut job: Job = Box::new(move || {
            let made = work();
            drop(at_work);
            say.send(made).ok();
        });
        // A thread that broke down hands the job back.
        for _ in 0..2 {
            match self.0.get_or_insert_with(thread).send(job) {
                Ok(()) => break,
                Err(back) => (self.0, job) = (None, back.0),
            }
        }
        Work { done, since: Instant::now() }
    }

    /// What it is at is no longer wanted.
    pub fn leave(&mut self) {
        self.0 = None;
    }
}

impl<T> Work<T> {
    pub fn wait(&self, until: Instant) -> Wait<T> {
        match self.done.recv_timeout(until.saturating_duration_since(Instant::now())) {
            Ok(made) => Wait::Done(made),
            Err(RecvTimeoutError::Timeout) => Wait::NotYet,
            Err(RecvTimeoutError::Disconnected) => Wait::Never,
        }
    }

    pub fn took(&self) -> Duration {
        self.since.elapsed()
    }
}

fn thread() -> Sender<Job> {
    let (jobs, todo) = channel::<Job>();
    // Without a thread its jobs are dropped, and `wait` says so.
    std::thread::Builder::new().name("typst".into()).stack_size(STACK).spawn(move || todo.into_iter().for_each(|job| job())).ok();
    jobs
}
