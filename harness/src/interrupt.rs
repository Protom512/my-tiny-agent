use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

thread_local! { static FLAG: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) }; }

pub(crate) fn reset() {
    FLAG.with(|flag| { *flag.borrow_mut() = Some(Arc::new(AtomicBool::new(false))); });
}

pub(crate) fn closed() -> bool {
    FLAG.with(|flag| flag.borrow().as_ref().is_some_and(|flag| flag.load(Ordering::SeqCst)))
}

pub(crate) struct Watch {
    cancel: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Watch {
    pub(crate) fn spawn(events: PathBuf, generation: String) -> Watch {
        reset();
        let flag = FLAG.with(|slot| slot.borrow().as_ref().map(Arc::clone));
        let cancel = Arc::new(AtomicBool::new(false));
        let thread_cancel = Arc::clone(&cancel);
        let thread = std::thread::spawn(move || {
            while !thread_cancel.load(Ordering::SeqCst) {
                if closed_on_disk(&events, &generation) {
                    if let Some(flag) = &flag { flag.store(true, Ordering::SeqCst); }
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
