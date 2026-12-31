// One timer per input watches the writer and the next decoder. It can
// report even when all Rayon workers are busy or blocked on I/O.
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const INTERVAL: Duration = Duration::from_secs(30);

struct Active {
    phase: &'static str,
    name: String,
    rows: Arc<AtomicU32>,
    start: Instant,
    deadline: Instant,
}

pub(super) struct Progress<'a> {
    pub file: &'a Path,
    sender: mpsc::Sender<Active>,
}

impl<'a> Progress<'a> {
    pub fn monitor<T>(file: &'a Path, run: impl FnOnce(Self) -> T) -> T {
        let (sender, receiver) = mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(move || watch(file, receiver));
            run(Self { file, sender })
        })
    }

    pub fn start(&self, phase: &'static str, name: &[u8], elapsed: Duration) -> Arc<AtomicU32> {
        // Count active time only. A decoded table can wait for the previous write.
        let now = Instant::now();
        let start = now - elapsed;
        let mut deadline = start + INTERVAL;
        while deadline <= now {
            deadline += INTERVAL;
        }
        let rows = Arc::new(AtomicU32::new(0));
        self.sender
            .send(Active {
                phase,
                name: String::from_utf8_lossy(name).into_owned(),
                rows: rows.clone(),
                start,
                deadline,
            })
            .unwrap();
        rows
    }
}

fn watch(file: &Path, receiver: mpsc::Receiver<Active>) {
    let mut tasks = Vec::<Active>::new();
    loop {
        let now = Instant::now();
        let mut wait = INTERVAL;
        tasks.retain_mut(|t| {
            // Check under the stderr lock when a heartbeat is due, so it
            // cannot appear after the completion line.
            let _lock = (now >= t.deadline).then(|| std::io::stderr().lock());
            // The worker drops its counter when this step ends.
            if Arc::strong_count(&t.rows) == 1 {
                return false;
            }
            if now >= t.deadline {
                eprintln!(
                    "{}: {} {}: {} rows in {:.3}s",
                    file.display(),
                    t.phase,
                    t.name,
                    t.rows.load(Ordering::Relaxed),
                    t.start.elapsed().as_secs_f64()
                );
                t.deadline += INTERVAL;
            }
            wait = wait.min(t.deadline.saturating_duration_since(now));
            true
        });
        match receiver.recv_timeout(wait) {
            Ok(task) => tasks.push(task),
            Err(mpsc::RecvTimeoutError::Timeout) => (),
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}
