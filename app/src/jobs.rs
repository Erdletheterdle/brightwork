//! Heavy work (filters, resizing, opening and saving) runs on a worker thread so the window never freezes.
//! A panic inside a job becomes an error message instead of a crash.

use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::time::Instant;

pub struct Job<T> {
    pub label: String,
    pub started: Instant,
    rx: Receiver<Result<T, String>>,
}

pub enum Poll<T> {
    Running,
    Done(Result<T, String>),
}

pub fn spawn<T: Send + 'static>(label: impl Into<String>, ctx: &eframe::egui::Context, work: impl FnOnce() -> Result<T, String> + Send + 'static) -> Job<T> {
    let (tx, rx) = channel();
    let ctx = ctx.clone();
    std::thread::Builder::new()
        .name("brightwork-job".into())
        .spawn(move || {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
                .unwrap_or_else(|p| Err(format!("Something went wrong inside Brightwork: {}", panic_text(&p))));
            let _ = tx.send(r);
            ctx.request_repaint();
        })
        .expect("can start a thread");
    Job { label: label.into(), started: Instant::now(), rx }
}

pub fn panic_text(p: &Box<dyn std::any::Any + Send>) -> String {
    p.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_else(|| "unknown error".into())
}

impl<T> Job<T> {
    pub fn poll(&self) -> Poll<T> {
        match self.rx.try_recv() {
            Ok(r) => Poll::Done(r),
            Err(TryRecvError::Empty) => Poll::Running,
            Err(TryRecvError::Disconnected) => Poll::Done(Err("The background task stopped unexpectedly.".into())),
        }
    }
}
