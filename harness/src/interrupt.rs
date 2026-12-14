use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

static CLOSED: AtomicBool = AtomicBool::new(false);

pub(crate) fn reset() {
    CLOSED.store(false, Ordering::SeqCst);
}

pub(crate) fn closed() -> bool {
    CLOSED.load(Ordering::SeqCst)
}

pub(crate) struct Watch {
    cancel: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Watch {
    pub(crate) fn spawn(events: PathBuf, generation: String) -> Watch {
        reset();
        let cancel = Arc::new(AtomicBool::new(false));
        let thread_cancel = Arc::clone(&cancel);
        let thread = std::thread::spawn(move || {
            while !thread_cancel.load(Ordering::SeqCst) {
                if closed_on_disk(&events, &generation) {
                    CLOSED.store(true, Ordering::SeqCst);
                    return;
                }
                std::thread::sleep(Duration::from_millis(150));
            }
        });
        Watch { cancel, thread: Some(thread) }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn closed_on_disk(events: &PathBuf, generation: &str) -> bool {
    harness_core::log::load(events)
        .map(|record| {
            record.into_iter().rev().any(|event| {
                event.generation.as_deref() == Some(generation)
                    && matches!(event.body, harness_core::event::EventBody::GenerationClosed { .. })
            })
        })
        .unwrap_or(false)
}
