//! What is written to a process, on a thread of its own: a process that doesn't read holds up nobody else.

use daepilot_protocol::{ErrorKind, Failure};
use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread;

/// How much may wait for a process that isn't reading. One write is always taken when nothing waits.
pub const WAITING_MAX: usize = 16 * 1024 * 1024;

pub struct Input {
    /// None: closed
    queue: Mutex<Option<Sender<Vec<u8>>>>,
    waiting: Arc<AtomicUsize>,
}

impl Input {
    pub fn new(mut to: Box<dyn Write + Send>) -> Input {
        let (queue, writes) = channel::<Vec<u8>>();
        let waiting = Arc::new(AtomicUsize::new(0));
        let left = waiting.clone();
        // ends, and closes `to`, once the queue is closed and written out, or the process is gone
        thread::spawn(move || {
            for data in writes {
                let ok = to.write_all(&data).and_then(|()| to.flush()).is_ok();
                left.fetch_sub(data.len(), Ordering::SeqCst);
                if !ok {
                    break;
                }
            }
        });
        Input {
            queue: Mutex::new(Some(queue)),
            waiting,
        }
    }

    /// In the order they come, whole or not at all.
    pub fn write(&self, data: Vec<u8>) -> Result<(), Failure> {
        let closed = || Failure::invalid("its input is closed");
        let queue = self.queue.lock().unwrap();
        let queue = queue.as_ref().ok_or_else(closed)?;
        let waiting = self.waiting.load(Ordering::SeqCst);
        if waiting > 0 && waiting + data.len() > WAITING_MAX {
            return Err(Failure::new(
                ErrorKind::Timeout,
                "the process isn't reading its input",
            ));
        }
        self.waiting.fetch_add(data.len(), Ordering::SeqCst);
        queue.send(data).map_err(|_| closed())
    }

    /// After what was written before.
    pub fn close(&self) {
        self.queue.lock().unwrap().take();
    }
}
