//! Persistent background thread that runs searches and streams results to
//! Neovim via [`crate::bridge`].
//!
//! A single long-lived thread owns the tantivy executor. Each request carries
//! its own cancel flag; submitting a new one cancels the one before it, and
//! every superseded generation still gets a terminal Done so the Lua coroutine
//! waiting on it can unwind.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use parking_lot::Mutex;
use tantivy::schema::Schema;
use tantivy::IndexReader;

use crate::bridge::{notify_main_thread, search_result_queue, SearchResultMessage};
use crate::search;
use crate::state::{global_state, search_executor};

/// A search request sent to the persistent worker thread.
struct SearchRequest {
    query: String,
    generation: u64,
    reader: IndexReader,
    schema: Schema,
    project_root: PathBuf,
    limit: usize,
    cancel: Arc<AtomicBool>,
}

/// The persistent search worker state.
struct SearchWorker {
    sender: std::sync::mpsc::Sender<SearchRequest>,
    /// Cancel flag of the newest request, running or still queued. One flag
    /// per request, so a cancel that arrives before the worker picks the
    /// request up is not lost.
    cancel_flag: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<()>,
}

static SEARCH_WORKER: OnceLock<Mutex<Option<SearchWorker>>> = OnceLock::new();

fn search_worker_state() -> &'static Mutex<Option<SearchWorker>> {
    SEARCH_WORKER.get_or_init(|| Mutex::new(None))
}

/// Idempotent.
fn ensure_worker() {
    let mut guard = search_worker_state().lock();
    if guard.is_some() {
        return;
    }

    let (tx, rx) = std::sync::mpsc::channel::<SearchRequest>();

    let thread = std::thread::Builder::new()
        .name("sakuin-search-worker".into())
        .spawn(move || worker_loop(rx))
        .expect("Failed to spawn search worker thread");

    *guard = Some(SearchWorker {
        sender: tx,
        cancel_flag: Arc::new(AtomicBool::new(false)),
        thread,
    });
}

/// The main loop of the persistent search worker thread.
fn worker_loop(rx: std::sync::mpsc::Receiver<SearchRequest>) {
    let executor = search_executor();

    loop {
        let request = match rx.recv() {
            Ok(req) => req,
            Err(_) => break,
        };

        // Drain the channel: only execute the latest request, but record every
        // skipped generation so we can emit a terminal Done for each. Without
        // this, the Lua coroutine waiting on a skipped generation would stay
        // suspended forever (its callback would never observe `done`), leaking
        // its captured `pending_items` buffer and frame.
        let mut latest = request;
        let mut skipped_gens: Vec<u64> = Vec::new();
        while let Ok(newer) = rx.try_recv() {
            skipped_gens.push(latest.generation);
            latest = newer;
        }
        if !skipped_gens.is_empty() {
            let mut q = search_result_queue().lock();
            for gen in skipped_gens {
                q.push_back(SearchResultMessage::Done { generation: gen });
            }
            drop(q);
            notify_main_thread();
        }

        let generation = latest.generation;
        let limit = latest.limit;

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let params = search::SearchParams {
                reader: &latest.reader,
                schema: &latest.schema,
                project_root: &latest.project_root,
                query_str: &latest.query,
                cancelled: &latest.cancel,
                executor: &executor,
            };
            search::search_streaming(&params, limit, |batch| {
                search_result_queue()
                    .lock()
                    .push_back(SearchResultMessage::Batch {
                        generation,
                        results: batch,
                    });
                notify_main_thread();
            })
        }));

        // Always emit a terminal event — even on cancellation — so the Lua
        // coroutine for this generation unwinds and is collected. Any stale
        // batches still in the queue will be filtered by the per-generation
        // dispatcher on the Lua side.
        let terminal = if latest.cancel.load(Ordering::SeqCst) {
            SearchResultMessage::Done { generation }
        } else {
            match result {
                Ok(Ok(())) => SearchResultMessage::Done { generation },
                Ok(Err(e)) => SearchResultMessage::Error {
                    generation,
                    error: e,
                },
                Err(_) => SearchResultMessage::Error {
                    generation,
                    error: "Panic during search".into(),
                },
            }
        };
        search_result_queue().lock().push_back(terminal);
        notify_main_thread();
    }
}

/// Submit a search request to the persistent worker.
/// The worker will push result batches + a terminal message to the queue
/// and notify via uv_async_send for each.
/// Any in-flight search is automatically cancelled.
pub fn search_submit(query: &str, generation: u64, limit: usize) -> Result<(), String> {
    ensure_worker();

    let guard = global_state().lock();
    let state = guard.as_ref().ok_or("sakuin not initialized")?;

    let reader = state.reader.clone();
    let schema = state.schema.clone();
    let project_root = state.project_root.clone();
    drop(guard);

    let mut worker_guard = search_worker_state().lock();
    let worker = worker_guard.as_mut().ok_or("search worker not running")?;

    worker.cancel_flag.store(true, Ordering::SeqCst);
    worker.cancel_flag = Arc::new(AtomicBool::new(false));

    let request = SearchRequest {
        query: query.to_string(),
        generation,
        reader,
        schema,
        project_root,
        limit,
        cancel: Arc::clone(&worker.cancel_flag),
    };

    worker
        .sender
        .send(request)
        .map_err(|_| "search worker channel disconnected".to_string())?;

    Ok(())
}

pub fn search_cancel() {
    let guard = search_worker_state().lock();
    if let Some(worker) = guard.as_ref() {
        worker.cancel_flag.store(true, Ordering::SeqCst);
    }
}

pub(crate) fn shutdown() {
    let worker = search_worker_state().lock().take();
    if let Some(worker) = worker {
        worker.cancel_flag.store(true, Ordering::SeqCst);
        // Disconnecting the channel makes worker_loop exit on Err(_).
        drop(worker.sender);
        let _ = worker.thread.join();
    }
}
